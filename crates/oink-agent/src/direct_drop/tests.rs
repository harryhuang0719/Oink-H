//! Local QUIC/TLS and TCP between full Node owners, with isolated storage
//! and fake displays, clipboard and input. No native services are started.
use super::*;
use crate::{
    snapshot_tests::{Displays, pair, start_with_clip},
    test_watchdog::{run, until},
};
use oink_clipboard::{ClipData, ClipboardBackend, Sensitivity};
use oink_network::link::{Disconnect, LowStream};
use oink_test_support::clipboard::FakeClipboard;
use std::fs;
use wire::{Code, Summary};

async fn device(root: &Path, name: &str) -> (Node, Arc<FakeClipboard>) {
    let clip = Arc::new(FakeClipboard::new());
    let node = start_with_clip(
        &oink_test_support::network_config(root.join("TempRootPrivate").join(name), name, 0),
        &Displays::new(name),
        Some(clip.clone()),
    )
    .await;
    (node, clip)
}
fn view(node: &Node) -> Snapshot {
    node.oink_drop(Action::List {}).unwrap()
}
fn staged(node: &Node, paths: Vec<PathBuf>) -> String {
    let cmd = Action::Stage { paths };
    let snapshot = node.oink_drop(cmd.clone()).unwrap();
    let id = &snapshot.selections[0].id;
    let serialized = serde_json::to_string(&snapshot).unwrap();
    assert!(
        snapshot.selections[0]
            .names
            .iter()
            .all(|name| !name.contains(['/', '\\']))
    );
    assert!(!serialized.contains("TempRootPrivate"));
    assert!(!format!("{cmd:?}{snapshot:?}").contains(&snapshot.selections[0].names[0]));
    id.clone()
}
async fn wait_row(node: &Node, id: &str, phase: Phase) {
    until("direct delivery phase", || {
        let snapshot = view(node);
        let Some(entry) = snapshot.entries.iter().find(|e| e.id == id) else {
            return false;
        };
        assert!(
            !entry.phase.terminal() || entry.phase == phase,
            "unexpected phase {:?}: {:?}",
            entry.phase,
            entry.problem
        );
        entry.phase == phase
    })
    .await;
}
async fn prompt(node: &Node) -> String {
    until("private incoming prompt", || {
        view(node)
            .entries
            .iter()
            .any(|j| j.phase == Phase::Waiting && j.direction == Direction::Incoming)
    })
    .await;
    view(node)
        .entries
        .into_iter()
        .find(|j| j.phase == Phase::Waiting && j.direction == Direction::Incoming)
        .unwrap()
        .id
}
fn published(node: &Node) -> Vec<PathBuf> {
    let root = destination(node).unwrap();
    if !root.exists() {
        return Vec::new();
    }
    fs::read_dir(root).unwrap().map(|e| e.unwrap().path()).collect()
}
fn send(node: &Node, peer: &Node, paths: Vec<PathBuf>) -> String {
    let action = Action::Send {
        selection: staged(node, paths),
        peer: peer.id().into(),
    };
    let id = node.oink_drop(action.clone()).unwrap().entries[0].id.clone();
    assert!(node.oink_drop(action).is_err(), "consumed ticket must not send twice");
    id
}

#[test]
fn prompted_file_tree_and_both_probe_directions_leave_clipboards_untouched() {
    run(module_path!(), "private transfers and checks", Some(4), async {
        let tmp = tempfile::tempdir().unwrap();
        let (a, ca) = device(tmp.path(), "alpha").await;
        let (b, cb) = device(tmp.path(), "beta").await;
        assert!(a.oink_drop(Action::Probe { peer: b.id().into() }).is_err());
        pair(&a, &b).await;
        // Concealed copies are excluded from history, not synchronization.
        // Start the counters only after the ordinary clipboard owner applied
        // this copy. Any later write, even restoring identical data, must fail.
        let baseline = [ClipData::Text("clipboard baseline".into())];
        ca.copy(baseline.to_vec(), Sensitivity::Concealed);
        until("initial clipboard copy and native privacy formats applied", || {
            cb.items().contains(&baseline[0]) && !b.clipboard().unwrap().activity().is_empty()
        })
        .await;
        let received = cb.items();
        assert_eq!(cb.sensitivity(), Some(Sensitivity::Concealed));
        let counts = (ca.change_count(), cb.change_count());
        let markers = (ca.marker(), cb.marker());
        let report = a
            .oink_doctor(crate::doctor::Action::Check {
                peer: Some(b.id().into()),
            })
            .unwrap();
        assert_eq!(report.direct_drop, Some(true));
        assert!(report.online && report.recent.is_none());
        assert!(view(&a).entries.is_empty());
        for (local, peer) in [(&a, &b), (&b, &a)] {
            let row = local
                .oink_drop(Action::Probe { peer: peer.id().into() })
                .unwrap()
                .entries
                .remove(0);
            assert!(row.probe);
            wait_row(local, &row.id, Phase::Ready).await;
            let check = view(local).entries.remove(0);
            assert_eq!(check.total, 2 * (65_537 + 200_003));
            assert_eq!(check.done, check.total);
            assert!(published(local).is_empty() && published(peer).is_empty());
            assert_eq!((ca.change_count(), cb.change_count()), counts);
            assert!(local.oink_drop(Action::Reveal { id: row.id }).is_err());
            local.oink_drop(Action::ClearFinished {}).unwrap();
        }
        let file = a.data_dir().join("报价.txt");
        let folder = a.data_dir().join("资料");
        fs::write(&file, b"approved").unwrap();
        fs::create_dir_all(folder.join("empty")).unwrap();
        let data = vec![0x5a; wire::BLOCK + 123];
        fs::write(folder.join("notes.bin"), &data).unwrap();
        let outgoing = send(&a, &b, vec![file.clone(), folder.clone()]);
        let id = prompt(&b).await;
        let before = view(&b).entries.remove(0);
        assert_eq!(before.names, ["报价.txt", "资料"]);
        assert_eq!((before.files, before.folders, before.done), (2, 2, 0));
        assert!(!destination(&b).unwrap().exists());
        assert!(a.oink_drop(Action::Accept { id: id.clone() }).is_err());
        b.oink_drop(Action::Accept { id: id.clone() }).unwrap();
        assert!(b.oink_drop(Action::Accept { id: id.clone() }).is_err());
        wait_row(&b, &id, Phase::Ready).await;
        wait_row(&a, &outgoing, Phase::Ready).await;
        assert!(b.oink_drop(Action::Cancel { id: id.clone() }).is_err());
        let batches = published(&b);
        assert_eq!(batches.len(), 1);
        assert!(batches[0].join("资料/empty").is_dir());
        assert_eq!(fs::read(batches[0].join("报价.txt")).unwrap(), b"approved");
        assert!(fs::read(batches[0].join("资料/notes.bin")).unwrap() == data);
        // Explicit reselection is a new offer. Declining it must not touch
        // the prior delivery or infer a grant from its matching file name.
        let next = send(&a, &b, vec![file]);
        let second = prompt(&b).await;
        assert_ne!(id, second);
        b.oink_drop(Action::Decline { id: second }).unwrap();
        wait_row(&a, &next, Phase::Declined).await;
        assert_eq!(published(&b), batches);
        let back = send(&b, &a, vec![batches[0].join("资料")]);
        let awaiting = prompt(&a).await;
        a.oink_drop(Action::Accept { id: awaiting }).unwrap();
        wait_row(&b, &back, Phase::Ready).await;
        assert!(fs::read(published(&a)[0].join("资料/notes.bin")).unwrap() == data);
        assert_eq!((ca.change_count(), cb.change_count()), counts);
        assert_eq!((ca.marker(), cb.marker()), markers);
        assert_eq!(ca.items(), baseline);
        assert_eq!(cb.items(), received);
        assert_eq!(cb.sensitivity(), Some(Sensitivity::Concealed));
        assert!(a.clipboard_transfer().unwrap().is_none() && b.clipboard_transfer().unwrap().is_none());
        a.shutdown().await;
        b.shutdown().await;
    });
}

#[test]
fn pause_and_direction_changes_expire_previous_selections_and_grants() {
    run(module_path!(), "Oink Drop owner epoch", Some(4), async {
        let tmp = tempfile::tempdir().unwrap();
        let (a, _) = device(tmp.path(), "alpha").await;
        let (b, _) = device(tmp.path(), "beta").await;
        pair(&a, &b).await;
        let file = a.data_dir().join("local.txt");
        fs::write(&file, b"never sent").unwrap();
        let old = staged(&a, vec![file.clone()]);
        let tx = a.clipboard().unwrap();
        tx.set_paused(true);
        assert!(!view(&a).active);
        tx.set_paused(false);
        assert!(
            a.oink_drop(Action::Send {
                selection: old,
                peer: b.id().into()
            })
            .is_err()
        );
        let rx = b.clipboard().unwrap();
        rx.set_settings(oink_clipboard::policy::Settings {
            send: false,
            ..rx.settings()
        });
        let state = view(&b);
        assert!(state.active && state.can_receive && !state.can_send);
        assert!(b.oink_drop(Action::Probe { peer: a.id().into() }).is_err());
        assert!(
            b.oink_drop(Action::Stage {
                paths: vec![file.clone()]
            })
            .is_err()
        );
        let outgoing = send(&a, &b, vec![file.clone()]);
        let first = prompt(&b).await;
        a.oink_drop(Action::Cancel { id: outgoing }).unwrap();
        wait_row(&b, &first, Phase::Cancelled).await;
        assert!(b.oink_drop(Action::Accept { id: first }).is_err());
        let outgoing = send(&a, &b, vec![file]);
        let next = prompt(&b).await;
        rx.set_enabled(false);
        rx.set_enabled(true);
        assert!(b.oink_drop(Action::Accept { id: next.clone() }).is_err());
        wait_row(&b, &next, Phase::Failed).await;
        a.oink_drop(Action::Cancel { id: outgoing }).unwrap();
        assert!(published(&b).is_empty());
        a.shutdown().await;
        b.shutdown().await;
    });
}

async fn offer(node: &Node, grant: Grant, id: Id, summary: &Summary, data: bool) -> (LowStream, Code, u64) {
    let mut stream = wire::open(node, grant, data.then_some(summary.total)).await.unwrap();
    wire::send(&mut stream, summary.offer(id, data).unwrap()).await.unwrap();
    if !data {
        stream.finish();
    }
    let reply = wire::receive(&mut stream).await.unwrap();
    let (code, offset) = wire::decision(reply, id, summary.total).unwrap();
    if !data || code != Code::Proceed {
        if data {
            stream.finish();
        }
        wire::eof(&mut stream).await.unwrap();
    }
    (stream, code, offset)
}

#[test]
fn interrupted_real_low_stream_resumes_at_the_saved_cursor_and_lost_receipt_is_idempotent() {
    run(module_path!(), "Oink Drop interrupted block", Some(4), async {
        let tmp = tempfile::tempdir().unwrap();
        let (a, _) = device(tmp.path(), "alpha").await;
        let (b, _) = device(tmp.path(), "beta").await;
        pair(&a, &b).await;
        let data = vec![0x42; wire::BLOCK + 19];
        let items = [storage::Item {
            path: "approved.bin".into(),
            dir: false,
            size: data.len() as u64,
            hash: blake3::hash(&data).into(),
        }];
        let summary = Summary::of(&items);
        let (grant, original) = Grant::new(&a, b.id(), Direction::Outgoing, false).unwrap();
        let id = [7; 16];
        assert_eq!(offer(&a, grant, id, &summary, true).await.1, Code::Failed);
        assert!(view(&b).entries.is_empty() && !destination(&b).unwrap().exists());
        for _ in 0..2 {
            assert_eq!(offer(&a, grant, id, &summary, false).await.1, Code::Waiting);
        }
        assert_eq!(view(&b).entries.len(), 1);
        let ticket = prompt(&b).await;
        assert_eq!(offer(&a, grant, id, &summary, true).await.1, Code::Waiting);
        b.oink_drop(Action::Accept { id: ticket.clone() }).unwrap();
        let (mut socket, code, offset) = offer(&a, grant, id, &summary, true).await;
        assert_eq!((code, offset), (Code::Proceed, 0));
        wire::send(&mut socket, wire::manifest(&items).unwrap()).await.unwrap();
        wire::send_chunk(&mut socket, 0, data[..wire::BLOCK].to_vec())
            .await
            .unwrap();
        until("saved first chunk", || view(&b).entries[0].done == wire::BLOCK as u64).await;
        a.links().unwrap().disconnect(original, Disconnect::ControlStreamFailed);
        until("retired exact link", || grant.current(&a) != Ok(original)).await;
        drop(socket);
        wait_row(&b, &ticket, Phase::Reconnecting).await;
        until("fresh ready link with same process grant", || {
            grant.current(&a).is_ok_and(|id| id != original)
        })
        .await;
        let (mut socket, code, offset) = offer(&a, grant, id, &summary, true).await;
        assert_eq!((code, offset), (Code::Proceed, wire::BLOCK as u64));
        wire::send_chunk(&mut socket, offset, data[wire::BLOCK..].to_vec())
            .await
            .unwrap();
        socket.finish();
        wait_row(&b, &ticket, Phase::Ready).await;
        // Discard the final response, then retry after the user clears history.
        drop(socket);
        b.oink_drop(Action::ClearFinished {}).unwrap();
        let (_, code, offset) = offer(&a, grant, id, &summary, true).await;
        assert_eq!((code, offset), (Code::Stored, data.len() as u64));
        assert!(view(&b).entries.is_empty());
        let batches = published(&b);
        assert_eq!(batches.len(), 1);
        assert!(fs::read(batches[0].join("approved.bin")).unwrap() == data);
        a.shutdown().await;
        b.shutdown().await;
    });
}

#[test]
fn rejects_ambiguous_selection_and_replayed_chunks() {
    assert_eq!(validate_paths(&[]), Err(SOURCE));
    assert_eq!(validate_paths(&["../file".into()]), Err(SOURCE));
    assert_eq!(validate_paths(&vec![std::env::temp_dir().join("x"); 65]), Err(SOURCE));
    assert_eq!(
        wire::take_chunk(wire::chunk(0, vec![1; 4]).unwrap(), 4, 8),
        Err(INTEGRITY)
    );
    assert_eq!(
        wire::take_chunk(wire::chunk(4, vec![1; 5]).unwrap(), 4, 8),
        Err(INTEGRITY)
    );
    assert_eq!(wire::take_chunk(wire::chunk(4, vec![]).unwrap(), 4, 8), Err(INTEGRITY));
    assert!(wire::decision(wire::reply([1; 16], Code::Stored, 8).unwrap(), [2; 16], 8).is_err());
    assert!(wire::decision(wire::reply([1; 16], Code::Stored, 7).unwrap(), [1; 16], 8).is_err());
}
