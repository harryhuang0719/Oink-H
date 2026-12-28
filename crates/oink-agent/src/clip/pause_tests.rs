//! Clipboard pause decisions and ordering of competing copies on resume.
use super::*;
use crate::api::AgentApi;
use crate::device_controls::{requests::wire_device, transactions::Requester};
use crate::node::{Node, lock};
use crate::snapshot_tests::{Displays, common, start_with_clip};
use oink_clipboard::{
    CapturedClipboard, ChangeHandler, ClipData, ClipSnapshot, ClipboardError, NativeSpec, Sensitivity,
};
use oink_test_support::clipboard::FakeClipboard;

/// An emergency pauses the clipboard at once (`emit_emergency_notice`); its
/// publication follows only after the native safety fence. A group-state
/// change in between (another member's layout edit, a membership change)
/// re-read the still-unpaused publication and resumed clipboard sharing until
/// the publication landed.
#[test]
fn a_state_change_before_the_publication_keeps_an_emergency_clipboard_pause() {
    crate::test_watchdog::run(
        module_path!(),
        "a_state_change_before_the_publication_keeps_an_emergency_clipboard_pause",
        Some(4),
        async {
            let root = tempfile::tempdir().unwrap();
            let node = start_with_clip(
                &oink_test_support::network_config(root.path().join("a"), "a", 0),
                &Displays::new("a"),
                Some(Arc::new(FakeClipboard::new())),
            )
            .await;
            let clip = node.clipboard().unwrap().clone();
            assert!(!clip.shared.paused.load(Ordering::Acquire));
            // The owner's emergency decision and its direct clipboard pause, in
            // the order `originate_emergency` makes them. The publication is
            // written later, by the safety worker; here it is not written.
            let origin = Requester {
                device: node.id().into(),
                nonce: node.inner.boot.nonce,
            };
            lock(&node.inner.controls)
                .pause
                .emergency(origin, wire_device(origin.device), 1)
                .unwrap();
            clip.set_paused(true);
            assert!(
                !node.link_config().unwrap().applied().paused,
                "the emergency is not published yet"
            );
            // A group-state change handled before the publication.
            clip.config_state_changed(&node);
            assert!(
                clip.shared.paused.load(Ordering::Acquire),
                "a group-state change resumed the clipboard before the emergency was published"
            );
            node.shutdown().await;
        },
    );
}

type CaptureGate = (oneshot::Sender<()>, std::sync::mpsc::Receiver<()>);

/// Stop after reading the local clipboard, before handing the capture back
/// to the actor. Both devices can be held independently.
#[derive(Default)]
struct HeldCapture {
    clipboard: FakeClipboard,
    watch_paused: AtomicBool,
    gate: Mutex<Option<CaptureGate>>,
}

impl HeldCapture {
    fn written_clip(&self) -> Option<ClipId> {
        let marker = self.clipboard.marker()?;
        oink_clipboard::dedupe::parse_marker(&marker).map(|id| id.clip)
    }

    fn arm(&self) -> (oneshot::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered, capturing) = oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        assert!(self.gate.lock().unwrap().replace((entered, gate)).is_none());
        (capturing, release)
    }
}

impl ClipboardBackend for HeldCapture {
    fn change_count(&self) -> u64 {
        self.clipboard.change_count()
    }

    fn read(&self) -> Result<ClipSnapshot, ClipboardError> {
        self.clipboard.read()
    }

    fn capture(&self, data: &std::path::Path) -> Result<CapturedClipboard, ClipboardError> {
        let captured = self.clipboard.capture(data)?;
        let gate = self.gate.lock().unwrap().take();
        if let Some((entered, release)) = gate {
            let _ = entered.send(());
            let _ = release.recv();
        }
        Ok(captured)
    }

    fn write(&self, items: &[ClipData], sensitivity: Sensitivity) -> Result<u64, ClipboardError> {
        self.clipboard.write(items, sensitivity)
    }

    fn write_native_guarded(&self, spec: NativeSpec, guard: content::ReaderGuard) -> Result<u64, ClipboardError> {
        self.clipboard.write_native_guarded(spec, guard)
    }

    fn set_watch_paused(&self, paused: bool) -> Result<(), ClipboardError> {
        self.watch_paused.store(paused, Ordering::Release);
        Ok(())
    }

    fn watch(&self, handler: ChangeHandler) -> Result<(), ClipboardError> {
        self.clipboard.watch(handler)
    }
}

fn text(value: &str) -> Vec<ClipData> {
    vec![ClipData::Text(value.into())]
}

async fn pair_by_id(root: &std::path::Path) -> [(Node, Arc<HeldCapture>); 2] {
    let start = |name: &'static str| async move {
        let backend = Arc::new(HeldCapture::default());
        let node = start_with_clip(
            &oink_test_support::network_config(root.join(name), name, 0),
            &Displays::new(name),
            Some(backend.clone()),
        )
        .await;
        (node, backend)
    };
    let mut pair = [start("one").await, start("two").await];
    common::pair(&pair[0].0, &pair[1].0).await;
    pair.sort_by_key(|(node, _)| node.id());
    pair
}

async fn pause_b(a: &Node, alpha: &HeldCapture, b: &Node, beta: &HeldCapture) {
    // Both clocks start the pause at 1. B has observed its native count:
    // observing a new count on receipt would reopen the quiet window.
    beta.clipboard.copy(text("B keeps"), Sensitivity::Normal);
    common::until("A recorded B's first offer", || {
        alpha.clipboard.items() == text("B keeps") && !a.clipboard().unwrap().activity().is_empty()
    })
    .await;
    b.set_local_paused(crate::device_controls::runtime::fresh_request_id(), true)
        .unwrap();
    // The owner can report a settled input pause while still saving settings,
    // before it queues the clipboard pause. A barrier then only drains earlier
    // commands. Wait for the actor to pause its watch before either side copies.
    common::until("B paused input and clipboard", || {
        let status = b.pause_status();
        status.paused && !status.settling && beta.watch_paused.load(Ordering::Acquire)
    })
    .await;
    b.clipboard().unwrap().settle().await;
}

async fn received(handle: &ClipHandle, id: ClipId) {
    // FileLinks admits the offer when decoded. The actor barrier then covers
    // this entire poll, including any write it started.
    common::until("offer received", || handle.shared.links.offer_current(id.origin, id)).await;
    handle.settle().await;
}

fn mode(handle: &ClipHandle, work_mode: WorkMode) {
    handle.set_settings(ClipboardSettings {
        work_mode,
        ..handle.settings()
    });
}

#[test]
fn manual_startup_and_resume_keep_the_existing_slot_local_until_a_new_standard_copy() {
    crate::test_watchdog::run(
        module_path!(),
        "manual_startup_and_resume_keep_the_existing_slot_local_until_a_new_standard_copy",
        Some(4),
        async {
            let root = tempfile::tempdir().unwrap();
            let source = root.path().join("source");
            std::fs::create_dir_all(&source).unwrap();
            let mut config = crate::config::AgentConfig::load_from_with_device_name(&source, "source".into()).unwrap();
            config
                .update(|settings| {
                    settings.clipboard = Some(ClipboardSettings {
                        work_mode: WorkMode::Manual,
                        ..default_settings()
                    });
                })
                .unwrap();
            let alpha = Arc::new(FakeClipboard::new());
            alpha.copy(text("before startup"), Sensitivity::Normal);
            let a = start_with_clip(
                &oink_test_support::network_config(source, "source", 0),
                &Displays::new("source"),
                Some(alpha.clone()),
            )
            .await;
            let beta = Arc::new(FakeClipboard::new());
            let b = start_with_clip(
                &oink_test_support::network_config(root.path().join("target"), "target", 0),
                &Displays::new("target"),
                Some(beta.clone()),
            )
            .await;
            common::pair(&a, &b).await;
            let handle = a.clipboard().unwrap();
            assert_eq!(handle.settings().work_mode, WorkMode::Manual);
            assert!(handle.activity().is_empty());
            handle.set_paused(true);
            handle.settle().await;
            alpha.copy(text("before resume"), Sensitivity::Normal);
            handle.set_paused(false);
            handle.settle().await;
            // A successful inbound copy proves the actor has resumed and
            // completed any competing startup/resume capture.
            beta.copy(text("remote"), Sensitivity::Normal);
            common::until("only the remote copy was applied", || {
                alpha.items() == text("remote") && !handle.activity().is_empty()
            })
            .await;
            assert_eq!(handle.activity().len(), 1);
            alpha.copy(text("still manual"), Sensitivity::Normal);
            mode(handle, WorkMode::Standard);
            handle.settle().await;
            alpha.copy(text("new Standard copy"), Sensitivity::Normal);
            common::until("fresh automatic copy", || beta.items() == text("new Standard copy")).await;
            let offer = oink_clipboard::dedupe::parse_marker(&beta.marker().unwrap()).unwrap();
            assert_eq!(offer.clip, ClipId { origin: a.id(), seq: 2 });
            a.shutdown().await;
            b.shutdown().await;
        },
    );
}

#[test]
fn manual_capture_rejects_replacement_busy_and_revoked_requests_without_retry() {
    crate::test_watchdog::run(
        module_path!(),
        "manual_capture_rejects_replacement_busy_and_revoked_requests_without_retry",
        Some(4),
        async {
            let root = tempfile::tempdir().unwrap();
            let [(a, alpha), (b, beta)] = pair_by_id(root.path()).await;
            let handle = a.clipboard().unwrap();
            let peer = b.id();
            mode(handle, WorkMode::Manual);
            common::until("manual target ready", || {
                handle.shared.links.clipboard_link(peer).is_some()
            })
            .await;
            let start = || {
                let handle = handle.clone();
                tokio::spawn(async move { handle.send_once(peer).await })
            };

            alpha.clipboard.copy(text("selected"), Sensitivity::Normal);
            let (capturing, release) = alpha.arm();
            let first = start();
            capturing.await.unwrap();
            assert_eq!(handle.send_once(peer).await, Err(unavailable("clipboard_busy")));
            alpha.clipboard.copy(text("not selected"), Sensitivity::Normal);
            release.send(()).unwrap();
            assert_eq!(first.await.unwrap(), Err(unavailable("clipboard_changed")));

            let (capturing, release) = alpha.arm();
            let second = start();
            capturing.await.unwrap();
            mode(handle, WorkMode::Private);
            handle.settle().await;
            assert!(alpha.watch_paused.load(Ordering::Acquire));
            assert!(!handle.shared.receive_policy.enabled());
            assert!(!handle.shared.policy.enabled());
            mode(handle, WorkMode::Manual);
            release.send(()).unwrap();
            assert_eq!(second.await.unwrap(), Err(unavailable("clipboard_send_disabled")));
            assert!(beta.clipboard.items().is_empty());
            assert!(handle.activity().is_empty());

            // Only a new request may submit this slot. Receiving is still
            // enabled in Manual, and a received clip is not a local source.
            handle.send_once(peer).await.unwrap();
            common::until("selected slot published", || {
                beta.clipboard.items() == text("not selected")
            })
            .await;
            assert_eq!(beta.written_clip(), Some(ClipId { origin: a.id(), seq: 1 }));
            beta.clipboard.copy(text("incoming"), Sensitivity::Normal);
            common::until("Manual receives", || {
                alpha.clipboard.items() == text("incoming") && handle.activity().len() == 2
            })
            .await;
            handle.settle().await;
            assert_eq!(handle.send_once(peer).await, Err(unavailable("clipboard_protected")));
            a.shutdown().await;
            b.shutdown().await;
        },
    );
}

#[test]
fn explicit_send_refuses_protected_and_empty_slots_and_respects_overrides() {
    crate::test_watchdog::run(
        module_path!(),
        "explicit_send_refuses_protected_and_empty_slots_and_respects_overrides",
        Some(4),
        async {
            let root = tempfile::tempdir().unwrap();
            let [(a, alpha), (b, beta)] = pair_by_id(root.path()).await;
            let handle = a.clipboard().unwrap();
            let peer = b.id();
            assert_eq!(
                handle.send_once(peer).await,
                Err(unavailable("clipboard_manual_required"))
            );
            mode(handle, WorkMode::Manual);
            common::until("manual target ready", || {
                handle.shared.links.clipboard_link(peer).is_some()
            })
            .await;
            assert_eq!(
                handle.send_once(a.id()).await,
                Err(unavailable("clipboard_peer_unavailable"))
            );
            for sensitivity in [Sensitivity::Concealed, Sensitivity::Transient] {
                alpha.clipboard.copy(text("private"), sensitivity);
                assert_eq!(handle.send_once(peer).await, Err(unavailable("clipboard_protected")));
            }
            alpha.clipboard.copy_with_marker(
                text("from another board"),
                oink_clipboard::dedupe::marker(OfferId {
                    clip: ClipId { origin: peer, seq: 23 },
                    generation: 23,
                }),
                Sensitivity::Normal,
            );
            assert_eq!(handle.send_once(peer).await, Err(unavailable("clipboard_protected")));
            #[cfg(target_os = "macos")]
            {
                let mut items = text("other Apple device");
                items.push(ClipData::Custom {
                    platform: oink_foundation::clipboard::ClipPlatform::Mac,
                    name: oink_clipboard::dedupe::UNIVERSAL_CLIPBOARD.into(),
                    bytes: vec![],
                });
                alpha.clipboard.copy(items, Sensitivity::Normal);
                assert_eq!(handle.send_once(peer).await, Err(unavailable("clipboard_protected")));
            }
            alpha.clipboard.copy(vec![], Sensitivity::Normal);
            assert_eq!(handle.send_once(peer).await, Err(unavailable("clipboard_empty")));
            alpha.clipboard.copy(text("local only"), Sensitivity::Normal);
            handle.set_paused(true);
            assert_eq!(
                handle.send_once(peer).await,
                Err(unavailable("clipboard_send_disabled"))
            );
            handle.set_paused(false);
            handle.set_enabled(false);
            assert_eq!(
                handle.send_once(peer).await,
                Err(unavailable("clipboard_send_disabled"))
            );
            handle.set_enabled(true);
            handle.set_settings(ClipboardSettings {
                send: false,
                ..handle.settings()
            });
            assert_eq!(
                handle.send_once(peer).await,
                Err(unavailable("clipboard_send_disabled"))
            );
            mode(handle, WorkMode::Private);
            handle.settle().await;
            assert_eq!(
                handle.send_once(peer).await,
                Err(unavailable("clipboard_manual_required"))
            );
            alpha.clipboard.copy(text("private slot"), Sensitivity::Normal);
            mode(handle, WorkMode::Standard);
            handle.settle().await;
            assert!(
                !handle.shared.policy.enabled(),
                "mode changes must not override send-off"
            );
            handle.set_settings(ClipboardSettings {
                send: true,
                ..handle.settings()
            });
            handle.settle().await;
            handle.set_paused(true);
            handle.settle().await;
            handle.set_paused(false);
            handle.settle().await;

            // A subsequent real copy is the first publication on this device.
            // Any reconfiguration capture of the private slot consumes seq 1.
            assert!(handle.activity().is_empty());
            alpha.clipboard.copy(text("share now"), Sensitivity::Normal);
            common::until("new Standard copy reaches peer", || {
                beta.clipboard.items() == text("share now")
            })
            .await;
            assert_eq!(beta.written_clip(), Some(ClipId { origin: a.id(), seq: 1 }));
            a.shutdown().await;
            b.shutdown().await;
        },
    );
}

async fn can_begin_delivery(node: &Node, offer: OfferId) -> bool {
    use oink_clipboard::model::ContentMsg;
    use oink_foundation::{content::DeliveryId, transfer::LowOptions};
    use oink_protocol::frame::StreamKind;
    let links = node.links().unwrap();
    let link = links.links().by_peer(offer.clip.origin).unwrap().link;
    let options = LowOptions {
        send_max: 4096,
        receive_max: 4096,
        operation_max: 8192,
    };
    let mut stream = links.open_low(link, StreamKind::Clipboard, options).await.unwrap();
    let delivery = DeliveryId {
        offer,
        receiver: node.id(),
        sequence: 77,
    };
    let request = ContentMsg::BeginDelivery {
        delivery,
        demand: Demand::Clipboard,
    };
    stream
        .send(&oink_clipboard::wire::content(&request).unwrap())
        .await
        .unwrap();
    let accepted = stream
        .recv()
        .await
        .ok()
        .flatten()
        .and_then(|reply| oink_clipboard::wire::local_content(reply).ok());
    stream.finish();
    accepted == Some(ContentMsg::DeliveryReady { offer, delivery })
}

#[test]
fn manual_offer_and_low_reads_are_single_peer_and_not_replayed_on_reconnect() {
    crate::test_watchdog::run(
        module_path!(),
        "manual_offer_and_low_reads_are_single_peer_and_not_replayed_on_reconnect",
        Some(4),
        async {
            let root = tempfile::tempdir().unwrap();
            let [(a, alpha), (b, beta)] = pair_by_id(root.path()).await;
            let handle = a.clipboard().unwrap();
            mode(handle, WorkMode::Manual);
            let config = oink_test_support::network_config(root.path().join("third"), "third", 0);
            let target = Arc::new(FakeClipboard::new());
            let c = start_with_clip(&config, &Displays::new("third"), Some(target.clone())).await;
            common::pair(&a, &c).await;
            common::active(&[&a, &b, &c]).await;
            let peer = c.id();
            common::until("selected peer ready", || {
                handle.shared.links.clipboard_link(peer).is_some()
            })
            .await;
            alpha.clipboard.copy(text("for third"), Sensitivity::Normal);
            handle.send_once(peer).await.unwrap();
            common::until("third received", || target.items() == text("for third")).await;
            let offer = oink_clipboard::dedupe::parse_marker(&target.marker().unwrap()).unwrap();
            assert!(can_begin_delivery(&c, offer).await);
            assert!(
                !can_begin_delivery(&b, offer).await,
                "a guessed offer ID must not grant access"
            );
            assert!(!b.clipboard().unwrap().shared.links.offer_current(a.id(), offer.clip));
            assert!(beta.clipboard.items().is_empty());

            // Lose the original connection while a second explicit capture is
            // running. Neither it nor the previously submitted offer may be
            // replayed on the replacement connection.
            let (capturing, release) = alpha.arm();
            let sending = handle.clone();
            let attempt = tokio::spawn(async move { sending.send_once(peer).await });
            capturing.await.unwrap();
            c.shutdown().await;
            common::until("selected peer offline", || {
                handle.shared.links.clipboard_link(peer).is_none()
            })
            .await;
            assert_eq!(
                handle.send_once(peer).await,
                Err(unavailable("clipboard_peer_unavailable"))
            );
            let after = Arc::new(FakeClipboard::new());
            let c = start_with_clip(&config, &Displays::new("third"), Some(after.clone())).await;
            common::active(&[&a, &b, &c]).await;
            common::until("selected peer reconnected", || {
                handle.shared.links.clipboard_link(peer).is_some()
            })
            .await;
            release.send(()).unwrap();
            assert_eq!(attempt.await.unwrap(), Err(unavailable("clipboard_peer_unavailable")));
            mode(handle, WorkMode::Private);
            handle.settle().await;
            assert!(!can_begin_delivery(&c, offer).await);
            assert!(after.items().is_empty());

            // The same sender and route work between the two Standard peers,
            // but the private peer must not apply or bind the new offer.
            beta.clipboard.copy(text("other peers only"), Sensitivity::Normal);
            common::until("Standard peers still sync", || {
                after.items() == text("other peers only")
            })
            .await;
            let blocked = oink_clipboard::dedupe::parse_marker(&after.marker().unwrap()).unwrap();
            handle.settle().await;
            assert_eq!(alpha.clipboard.items(), text("for third"));
            assert!(!handle.shared.links.offer_current(b.id(), blocked.clip));
            assert_eq!(handle.activity().len(), 1);
            a.shutdown().await;
            b.shutdown().await;
            c.shutdown().await;
        },
    );
}

#[test]
fn resume_capture_preserves_the_source_for_the_first_copy() {
    crate::test_watchdog::run(
        module_path!(),
        "resume_capture_preserves_the_source_for_the_first_copy",
        Some(4),
        async {
            let root = tempfile::tempdir().unwrap();
            // B wins a tie. Deliver A2 strictly inside B's resume capture.
            let [(a, alpha), (b, beta)] = pair_by_id(root.path()).await;
            pause_b(&a, &alpha, &b, &beta).await;
            let (copying, send_copy) = alpha.arm();
            alpha.clipboard.copy(text("A while paused"), Sensitivity::Normal);
            copying.await.unwrap();
            let (resuming, finish_resume) = beta.arm();
            b.set_local_paused(crate::device_controls::runtime::fresh_request_id(), false)
                .unwrap();
            resuming.await.unwrap();
            send_copy.send(()).unwrap();
            let handle = b.clipboard().unwrap();
            received(handle, ClipId { origin: a.id(), seq: 2 }).await;
            assert!(
                handle.shared.native_target.lock().unwrap().is_none(),
                "B started writing A's copy while still capturing its own"
            );
            finish_resume.send(()).unwrap();
            common::until("A read B's winning resume offer", || {
                alpha.clipboard.items() == text("B keeps") && beta.clipboard.items() == text("B keeps")
            })
            .await;
            alpha.clipboard.copy(text("A after resume"), Sensitivity::Normal);
            common::until("first copy after resume reaches B", || {
                beta.clipboard.items() == text("A after resume")
            })
            .await;
            assert_eq!(beta.written_clip(), Some(ClipId { origin: a.id(), seq: 3 }));
            a.shutdown().await;
            b.shutdown().await;
        },
    );
}

#[test]
fn resume_rebinds_the_winning_offer_received_while_paused() {
    crate::test_watchdog::run(
        module_path!(),
        "resume_rebinds_the_winning_offer_received_while_paused",
        Some(4),
        async {
            let root = tempfile::tempdir().unwrap();
            // A wins the tie this time. B receives A2 before resume cancels
            // all bindings, and cannot count on another stream opening.
            let [(b, beta), (a, alpha)] = pair_by_id(root.path()).await;
            pause_b(&a, &alpha, &b, &beta).await;
            beta.clipboard.copy(text("B while paused"), Sensitivity::Normal);
            alpha.clipboard.copy(text("A while paused"), Sensitivity::Normal);
            let handle = b.clipboard().unwrap();
            let a2 = ClipId { origin: a.id(), seq: 2 };
            received(handle, a2).await;
            let (resuming, finish_resume) = beta.arm();
            b.set_local_paused(crate::device_controls::runtime::fresh_request_id(), false)
                .unwrap();
            resuming.await.unwrap();
            assert_eq!(beta.clipboard.items(), text("B while paused"));
            assert_eq!(handle.activity().len(), 1, "only B1 was recorded before resume");
            assert!(
                !handle.shared.links.offer_current(a.id(), a2),
                "resume must revoke the old binding"
            );
            finish_resume.send(()).unwrap();
            // B2 must be the next record. The barrier following that record
            // covers delivery of the retained A2 in the same actor turn.
            common::until("B recorded its resume capture", || handle.activity().len() >= 2).await;
            handle.settle().await;
            assert!(
                handle.shared.links.offer_current(a.id(), a2),
                "A2 won with a cancelled binding"
            );
            common::until("B reads A's retained offer", || {
                beta.clipboard.items() == text("A while paused")
            })
            .await;
            assert_eq!(beta.written_clip(), Some(a2));
            assert_eq!(alpha.clipboard.items(), beta.clipboard.items());
            a.shutdown().await;
            b.shutdown().await;
        },
    );
}
