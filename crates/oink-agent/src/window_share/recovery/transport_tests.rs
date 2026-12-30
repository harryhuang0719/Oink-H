//! Crossing W0 readiness used to strand a locally enqueued Rejoin until
//! timeout. Use the real two-peer QUIC and signed C0 fixture: no user app,
//! desktop, or system input is involved.
use super::*;
use crate::streams::{diagnostics::DiagnosticsStreams, lifecycle_tests::Fixture};
use oink_network::link::{InboundStream, StreamClosed};
use oink_protocol::frame::{StreamCode, StreamKind};

async fn opening(port: &mut ModulePort) -> InboundStream {
    loop {
        if let Some(ModuleEvent::Inbound(stream)) = port.next().await {
            assert_eq!(stream.tag.kind, StreamKind::WindowShare);
            return stream;
        }
    }
}

async fn message(streams: &mut WindowStreams, from: DeviceId) -> Action {
    let wake = streams.wake();
    loop {
        let mut records = streams.poll();
        if let Some((peer, record)) = records.pop() {
            assert!(records.is_empty());
            assert_eq!(peer, from);
            return record;
        }
        wake.notified().await;
    }
}

#[test]
fn a_locally_queued_challenge_rejected_before_viewer_readiness_rejoins_on_a_new_lane() {
    crate::test_watchdog::run(module_path!(), "display_rejoin_early_w0", Some(4), async {
        let mut pair = Fixture::<DiagnosticsStreams>::start().await;
        let (mac, mac_config) = pair.context(0);
        let (pc, pc_config) = pair.context(1);
        let (source, viewer) = (mac.id(), pc.id());
        // The general stream fixture admits an online member before its
        // workspace facts necessarily belong to this link. Subscribe before
        // reading so publication cannot slip between the check and the wait.
        // Do not process the viewer's W0 LinkReady until after the rejection.
        let (a, b) = tokio::time::timeout(Duration::from_secs(10), async {
            let mut mac_changes = mac_config.subscribe();
            let mut pc_changes = pc_config.subscribe();
            loop {
                let a = mac_config.display_workspace_link(pc.boot());
                let b = pc_config.display_workspace_link(mac.boot());
                match (a, b) {
                    (Ok(a), Ok(b)) => break (a, b),
                    (Err(DockStatus::Waiting), Ok(_) | Err(DockStatus::Waiting))
                    | (Ok(_), Err(DockStatus::Waiting)) => {}
                    other => panic!("workspace authority rejected: {other:?}"),
                }
                tokio::select! {
                    next = mac_changes.next() => next.expect("Mac configuration stopped"),
                    next = pc_changes.next() => next.expect("PC configuration stopped"),
                };
            }
        })
        .await
        .expect("both workspace proofs must match the fixture's direct links");
        let mut outgoing = WindowStreams::new(mac, mac_config);
        let mut incoming = WindowStreams::new(pc, pc_config);
        outgoing.link_ready(a, viewer);
        let start = Deadline::now();
        let mut sender = Hold::new(start + GRACE, WindowDirection::Source, outgoing.rejoin_ack(viewer));
        let id = &crate::window_share::tests::fixture().0.id;
        sender.exchange(a, start, id, 2, |record| outgoing.send(viewer, record).is_ok());
        // The viewer's business owner hasn't seen LinkReady yet. Queued
        // locally is not the same as accepted on the other machine.
        let early = opening(pair.port(1)).await;
        let old = early.tag.ordinal;
        incoming.inbound(early);
        loop {
            if let Some(ModuleEvent::StreamClosed { stream, reason }) = pair.port(0).next().await
                && stream.tag.kind == StreamKind::WindowShare
            {
                assert_eq!(reason, StreamClosed::Peer(StreamCode::NotReady));
                outgoing.stream_closed(stream, reason);
                break;
            }
        }
        assert_eq!(outgoing.take_loss(Some(viewer)), Some(LaneLoss::Interrupted));
        assert!(!sender.agreed(a, Deadline::now()));
        let due = sender.wake();
        sender.join.reset_lane();
        sender.exchange(a, start, id, 2, |_| panic!("close event bypassed the retry delay"));
        incoming.link_ready(b, source);
        let mut receiver = Hold::new(start + GRACE, WindowDirection::Viewer, incoming.rejoin_ack(source));
        sender.exchange(a, due, id, 2, |record| outgoing.send(viewer, record).is_ok());
        let replacement = opening(pair.port(1)).await;
        assert!(replacement.tag.ordinal > old);
        incoming.inbound(replacement);
        assert_eq!(
            message(&mut incoming, source).await,
            Action::Rejoin {
                id: id.clone(),
                epoch: 2
            }
        );
        receiver.join.receive(b, Signal::Rejoin);
        receiver.exchange(b, due, id, 2, |record| incoming.send(source, record).is_ok());
        outgoing.inbound(opening(pair.port(0)).await);
        assert_eq!(
            message(&mut outgoing, viewer).await,
            Action::RejoinAck {
                id: id.clone(),
                epoch: 2
            }
        );
        sender.join.receive(a, Signal::Ack);
        assert!(sender.agreed(a, due) && receiver.agreed(b, due));
        sender.begin_negotiation(a, Progress::Capture);
        #[cfg(target_os = "macos")]
        tokio::time::timeout_at(
            sender.expires,
            fresh_video(&mut outgoing, &mut incoming, source, viewer, id),
        )
        .await
        .expect("no fresh video before the original hold expired");
        assert!(Deadline::now() < sender.expires);
        drop((incoming, outgoing));
        pair.stop().await;
    });
}

/// The receipt is not success. Send real SDP over the repaired lanes, then
/// match the first decodable WebRTC access unit to the new source anchor.
#[cfg(target_os = "macos")]
async fn fresh_video(
    outgoing: &mut WindowStreams,
    incoming: &mut WindowStreams,
    source: DeviceId,
    viewer: DeviceId,
    id: &str,
) {
    use oink_video::{Sender, capture::EncodedFrame, receiver::Receiver};
    let geometry = WindowGeometry {
        revision: 3,
        rtp_timestamp: None,
        width: 640,
        height: 360,
        rect: WindowRect {
            x: -640.,
            y: 0.,
            width: 640.,
            height: 360.,
        },
    };
    let (anchor, mut anchors) = mpsc::unbounded_channel();
    let (problem, mut errors) = mpsc::unbounded_channel();
    let send_error = problem.clone();
    let (encoder, feed) = Sender::from_encoded(
        60,
        Arc::new(move |g| {
            let _ = anchor.send(g);
        }),
        Arc::new(move |e| {
            let _ = send_error.send(e);
        }),
    )
    .await
    .unwrap();
    let offer = encoder.offer().await.unwrap();
    outgoing
        .send(
            viewer,
            &Action::Reoffer {
                id: id.into(),
                epoch: 2,
                geometry,
                sdp: offer,
            },
        )
        .unwrap();
    let Action::Reoffer {
        geometry: current,
        epoch: 2,
        sdp,
        ..
    } = message(incoming, source).await
    else {
        panic!("new offer lost")
    };
    assert_eq!(geometry, current);
    let (decoded, mut pictures) = mpsc::unbounded_channel();
    let (receiver, sdp) = Receiver::answer(
        &sdp,
        Arc::new(move |f| {
            let _ = decoded.send(f);
        }),
        Arc::new(move |e| {
            let _ = problem.send(e.to_string());
        }),
    )
    .await
    .unwrap();
    incoming
        .send(
            source,
            &Action::Reanswer {
                id: id.into(),
                epoch: 2,
                sdp,
            },
        )
        .unwrap();
    let Action::Reanswer { epoch: 2, sdp, .. } = message(outgoing, viewer).await else {
        panic!("answer lost")
    };
    encoder.answer(sdp).await.unwrap();
    let fixture = include_bytes!("../../../../oink-video/tests/fixtures/extended-display-640x360.h264");
    let end = fixture
        .windows(5)
        .enumerate()
        .find(|(i, nal)| *i > 0 && nal[..4] == [0, 0, 0, 1] && nal[4] & 31 == 9)
        .unwrap()
        .0;
    let duration = Duration::from_millis(40);
    let mut tick = tokio::time::interval(duration);
    let first = loop {
        tokio::select! {
            _=tick.tick()=>feed.push(EncodedFrame{data:fixture[..end].to_owned(),geometry,duration,timestamp:Instant::now(),captured_us:Some(crate::display_clock_us())}).unwrap(),
            Some(problem)=errors.recv()=>panic!("new transport failed: {problem}"),
            Some(picture)=pictures.recv()=>break picture,
        }
    };
    assert!(first.keyframe);
    assert_eq!((first.width, first.height), (geometry.width, geometry.height));
    let anchored = anchors.recv().await.unwrap();
    assert_eq!(anchored.revision, current.revision);
    assert_eq!(anchored.rtp_timestamp, Some(first.rtp_timestamp));
    receiver.close().await;
    encoder.close().await;
}

#[test]
fn a_replacement_cannot_downgrade_authority_or_substitute_a_new_boot_or_relay() {
    crate::test_watchdog::run(module_path!(), "display_rejoin_authority", Some(4), async {
        for omitted in [REJOIN_ACK_CAPABILITY, DISPLAY_REQUEST_CAPABILITY] {
            let pair = Fixture::<DiagnosticsStreams>::start_profile(2, Some(omitted)).await;
            let (source, config) = pair.context(0);
            let (viewer, _) = pair.context(1);
            let mut entry = source.links().by_peer(viewer.id()).unwrap().clone();
            let state = config.applied();
            let mut binding = Binding {
                identity: Identity {
                    group: state.group,
                    roster: state.roster_digest,
                    boot: viewer.boot(),
                },
                link: LinkId(0),
                explicit_ack: true,
            };
            assert_eq!(binding.check_replacement(&entry, true), Err(request::UNSUPPORTED));
            // Without an original grant requirement or receipt extension
            // this very same link is valid for the older symmetric join.
            binding.explicit_ack = false;
            assert_eq!(binding.check_replacement(&entry, false), Ok(()));
            entry.peer_boot.nonce[0] ^= 1;
            assert_eq!(binding.check_replacement(&entry, false), Err(request::INTERRUPTED));
            entry.peer_boot = viewer.boot();
            entry.path = LinkPath::Relayed { via: source.id() };
            assert_eq!(binding.check_replacement(&entry, false), Err(request::INTERRUPTED));
            pair.stop().await;
        }
    });
}

#[test]
fn only_a_transport_reset_is_eligible_for_rejoin() {
    for code in [
        StreamCode::Invalid,
        StreamCode::AuthenticationFailed,
        StreamCode::Unsupported,
        StreamCode::UnnegotiatedCapability,
    ] {
        assert_eq!(LaneLoss::from(StreamClosed::Peer(code)), LaneLoss::Rejected);
    }
    assert_eq!(LaneLoss::from(StreamClosed::Local), LaneLoss::Rejected);
    assert_eq!(LaneLoss::from(StreamClosed::LinkLost), LaneLoss::Interrupted);
    assert_eq!(
        LaneLoss::from(StreamClosed::Peer(StreamCode::Cancelled)),
        LaneLoss::Interrupted
    );
}
