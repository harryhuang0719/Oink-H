use super::*;
use crate::{
    node::Node,
    snapshot_tests::{Displays, common, start_with_clip},
};
use oink_clipboard::{
    CapturedClipboard, ChangeHandler, ClipSnapshot, ClipboardError, FileEntry, NativeSpec,
    content::namespace::Local,
    model::{NodeId, NodeKind},
};
use oink_test_support::clipboard::FakeClipboard;
use std::{fs, io::Read, path::Path};

fn text(s: &str) -> ClipData {
    ClipData::Text(s.to_owned())
}
fn png() -> ClipData {
    // Same asymmetric 3x2 fixture as oink-clipboard's DnD preview tests.
    ClipData::Png(vec![
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 3, 0, 0, 0, 2, 8, 6, 0, 0, 0, 157, 116,
        102, 26, 0, 0, 0, 26, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 208, 192, 240, 159, 225, 63, 8, 48, 48, 128,
        105, 6, 16, 131, 1, 0, 174, 118, 12, 117, 8, 218, 200, 75, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ])
}
fn files(paths: &[PathBuf]) -> ClipData {
    ClipData::Files(
        paths
            .iter()
            .map(|path| FileEntry {
                path: path.file_name().unwrap().to_str().unwrap().to_owned(),
                size: 0,
                is_dir: path.is_dir(),
                modified_ms: None,
                local_path: Some(path.clone()),
            })
            .collect(),
    )
}

// FakeClipboard normally models one-shot files. This fixture models real OS
// selections through the same retained Local::clipboard namespace as Finder.
#[derive(Default)]
struct Board {
    clipboard: FakeClipboard,
    before_write: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}
impl ClipboardBackend for Board {
    fn read(&self) -> Result<ClipSnapshot, ClipboardError> {
        self.clipboard.read()
    }
    fn change_count(&self) -> u64 {
        self.clipboard.change_count()
    }
    fn watch(&self, handler: ChangeHandler) -> Result<(), ClipboardError> {
        self.clipboard.watch(handler)
    }
    fn capture(&self, path: &Path) -> Result<CapturedClipboard, ClipboardError> {
        let mut captured = self.clipboard.capture(path)?;
        if let [ClipData::Files(entries)] = self.clipboard.items().as_slice()
            && entries.iter().all(|entry| entry.local_path.is_some())
        {
            let roots = entries
                .iter()
                .enumerate()
                .map(|(i, entry)| (NodeId(i as u64 + 1), entry.local_path.clone().unwrap()))
                .collect();
            let namespace = Local::clipboard(roots).map_err(|_| ClipboardError::Unsupported)?;
            captured.content = Some(content::with_files(captured.content.take().unwrap(), namespace));
        }
        Ok(captured)
    }
    fn write(&self, items: &[ClipData], sensitivity: Sensitivity) -> Result<u64, ClipboardError> {
        self.clipboard.write(items, sensitivity)
    }
    fn write_history(&self, item: &ClipData, guard: content::ReaderGuard) -> Result<u64, ClipboardError> {
        if let Some(before) = self.before_write.lock().unwrap().take() {
            before();
        }
        self.clipboard.write_history(item, guard)
    }
    fn write_native_guarded(&self, spec: NativeSpec, guard: content::ReaderGuard) -> Result<u64, ClipboardError> {
        self.clipboard.write_native_guarded(spec, guard)
    }
}
async fn pair(root: &Path) -> [(Node, Arc<Board>); 2] {
    async fn start(root: &Path, name: &str) -> (Node, Arc<Board>) {
        let board = Arc::new(Board::default());
        board.clipboard.set_virtual_files(true);
        let node = start_with_clip(
            &oink_test_support::network_config(root.join(name), name, 0),
            &Displays::new(name),
            Some(board.clone()),
        )
        .await;
        (node, board)
    }
    let source = start(root, "a").await;
    let receiver = start(root, "b").await;
    common::pair(&source.0, &receiver.0).await;
    common::active(&[&source.0, &receiver.0]).await;
    [source, receiver]
}
fn clip(node: &Node) -> &ClipHandle {
    node.inner.clip.get().unwrap()
}
fn list(node: &Node) -> Vec<HistoryEntry> {
    clip(node).history(HistoryAction::List {}).unwrap().entries
}
async fn restore(node: &Node, id: &str) -> ApiResult<HistoryState> {
    let handle = clip(node).clone();
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || handle.history(HistoryAction::Restore { id }))
        .await
        .unwrap()
}
async fn copy(source: &Board, receiver: &Board, node: &Node, item: ClipData, sensitivity: Sensitivity) {
    let count = clip(node).activity().len();
    source.clipboard.copy(vec![item.clone()], sensitivity);
    common::until("native publication and successful apply", || {
        receiver.clipboard.items() == std::slice::from_ref(&item) && clip(node).activity().len() > count
    })
    .await;
}

#[test]
fn multiple_copies_restore_original_bytes_and_preserve_remote_ownership() {
    crate::test_watchdog::run(module_path!(), "clipboard history bytes", Some(6), async {
        let dir = tempfile::tempdir().unwrap();
        let [(a, source), (b, target)] = pair(dir.path()).await;
        let original = text(&format!("hidden-in-debug\n{}", "代".repeat(300)));
        copy(&source, &target, &b, original.clone(), Sensitivity::Normal).await;
        copy(&source, &target, &b, png(), Sensitivity::Normal).await;
        copy(&source, &target, &b, text("replace"), Sensitivity::Normal).await;
        let a_entries = list(&a);
        let b_entries = list(&b);
        for entries in [&a_entries, &b_entries] {
            assert_eq!(
                entries.iter().map(|e| e.kind).collect::<Vec<_>>(),
                [HistoryKind::Text, HistoryKind::Image, HistoryKind::Text]
            );
            assert!(entries.iter().all(|e| e.available));
            assert_eq!(entries[2].preview.chars().count(), PREVIEW);
            assert!(!entries[2].preview.contains('\n'));
            assert!(!format!("{entries:?}").contains("hidden-in-debug"));
        }
        restore(&b, &b_entries[2].id).await.unwrap();
        assert_eq!(target.clipboard.items(), std::slice::from_ref(&original));
        restore(&b, &b_entries[1].id).await.unwrap();
        assert_eq!(target.clipboard.items(), [png()]);
        assert_eq!(source.clipboard.items(), [text("replace")]);
        restore(&a, &a_entries[2].id).await.unwrap();
        assert_eq!(source.clipboard.items(), std::slice::from_ref(&original));
        common::until("local recopy announced normally", || {
            target.clipboard.items() == std::slice::from_ref(&original)
        })
        .await;
        restore(&a, &a_entries[1].id).await.unwrap();
        assert_eq!(source.clipboard.items(), [png()]);
        common::until("image recopy reaches receiver", || {
            target.clipboard.items() == [png()] && clip(&b).activity().len() >= 5
        })
        .await;
        assert_eq!(
            clip(&b).activity().len(),
            5,
            "restoring received copies must not re-announce them"
        );
        let id = a_entries[2].id.clone();
        clip(&a).history(HistoryAction::Remove { id: id.clone() }).unwrap();
        assert_eq!(restore(&a, &id).await.unwrap_err().message(), EXPIRED);
        assert_eq!(source.clipboard.items(), [png()]);
        let source_at_guard = source.clone();
        *source.before_write.lock().unwrap() = Some(Box::new(move || {
            source_at_guard
                .clipboard
                .copy(vec![text("concurrent")], Sensitivity::Normal);
        }));
        assert_eq!(restore(&a, &a_entries[0].id).await.unwrap_err().message(), BUSY);
        assert_eq!(source.clipboard.items(), [text("concurrent")]);
        common::until("the new user copy wins over restore", || {
            target.clipboard.items() == [text("concurrent")]
        })
        .await;
        assert!(!list(&b).is_empty());
        clip(&b).set_enabled(false);
        assert!(list(&b).is_empty());
        assert!(!list(&a).is_empty());
        a.link_config().unwrap().remove_member(b.id()).unwrap();
        common::until("a new roster cannot inherit previous copies", || list(&a).is_empty()).await;
        a.shutdown().await;
        b.shutdown().await;
    });
}

#[test]
fn file_and_folder_history_uses_only_live_original_and_received_selections() {
    crate::test_watchdog::run(module_path!(), "clipboard history files", Some(8), async {
        let dir = tempfile::tempdir().unwrap();
        let [(a, source), (b, target)] = pair(dir.path()).await;
        let source_root = dir.path().join("private-source");
        let destination = dir.path().join("private-receiver");
        fs::create_dir_all(source_root.join("folder")).unwrap();
        fs::create_dir(&destination).unwrap();
        fs::write(source_root.join("file.txt"), b"first").unwrap();
        fs::write(source_root.join("folder/child.txt"), b"second").unwrap();
        let paths = [
            source_root.join("file.txt").canonicalize().unwrap(),
            source_root.join("folder").canonicalize().unwrap(),
        ];
        source.clipboard.copy(vec![files(&paths)], Sensitivity::Normal);
        common::until("file selection applied", || {
            target.clipboard.contents().is_some() && !list(&b).is_empty()
        })
        .await;
        let local = list(&a).remove(0);
        let incoming = list(&b).remove(0);
        assert!(local.available);
        assert_eq!(incoming.kind, HistoryKind::Files);
        assert!(!incoming.available, "listing cannot acquire or hydrate a file grant");
        assert!(!serde_json::to_string(&local).unwrap().contains("private-source"));
        let namespace = target.clipboard.contents().unwrap().namespace().unwrap();
        // Emulate an actual native consumer. Resolve the transferred roots via
        // the real peer's namespace, then bind only the verified received copy.
        let (received, authority) = tokio::task::spawn_blocking(move || {
            let mut received = Vec::new();
            for root in namespace.roots() {
                let path = destination.join(&root.name);
                let (file, node) = if root.kind == NodeKind::Directory {
                    fs::create_dir(&path).unwrap();
                    let child = namespace.list(root.id, None).unwrap().entries.remove(0);
                    (path.join(child.name), child.id)
                } else {
                    (path.clone(), root.id)
                };
                let selected = namespace.select(node).unwrap();
                let mut bytes = Vec::new();
                namespace
                    .open_selected(&selected)
                    .unwrap()
                    .read_to_end(&mut bytes)
                    .unwrap();
                fs::write(file, bytes).unwrap();
                received.push((root.id, path.canonicalize().unwrap()));
            }
            let authority = Local::clipboard(received.clone()).unwrap();
            let checked = authority.history_files().unwrap();
            namespace.history_files().unwrap().bind(move || checked.resolve());
            (
                received.into_iter().map(|(_, path)| path).collect::<Vec<_>>(),
                authority,
            )
        })
        .await
        .unwrap();
        copy(&source, &target, &b, text("replacement"), Sensitivity::Normal).await;
        restore(&b, &incoming.id).await.unwrap();
        assert_eq!(target.clipboard.items(), [files(&received)]);
        assert_eq!(fs::read(&received[0]).unwrap(), b"first");
        assert_eq!(fs::read(received[1].join("child.txt")).unwrap(), b"second");
        restore(&a, &local.id).await.unwrap();
        assert_eq!(source.clipboard.items(), [files(&paths)]);
        common::until("local selection recopy", || {
            target.clipboard.contents().is_some() && clip(&b).activity().len() >= 3
        })
        .await;
        copy(&source, &target, &b, text("safe"), Sensitivity::Normal).await;
        authority.cancel();
        fs::rename(&paths[0], source_root.join("old.txt")).unwrap();
        fs::write(&paths[0], b"foreign").unwrap();
        for (node, board, id) in [(&a, &source, &local.id), (&b, &target, &incoming.id)] {
            assert!(!list(node).iter().find(|e| e.id == *id).unwrap().available);
            assert_eq!(restore(node, id).await.unwrap_err().message(), UNAVAILABLE);
            assert_eq!(board.clipboard.items(), [text("safe")]);
        }
        a.shutdown().await;
        b.shutdown().await;
    });
}

#[test]
fn private_lazy_and_revoked_copies_do_not_reappear() {
    crate::test_watchdog::run(module_path!(), "clipboard history privacy", Some(6), async {
        let dir = tempfile::tempdir().unwrap();
        let [(a, source), (b, target)] = pair(dir.path()).await;
        let handle = clip(&a);
        handle.set_settings(ClipboardSettings {
            dedupe: false,
            ..handle.settings()
        });
        copy(&source, &target, &b, text("normal"), Sensitivity::Normal).await;
        for (label, level) in [
            ("secret", Sensitivity::Concealed),
            ("transient", Sensitivity::Transient),
            ("automatic", Sensitivity::AutoGenerated),
        ] {
            let count = clip(&b).activity().len();
            source.clipboard.copy(vec![text(label)], level);
            common::until("sensitive copy applied", || clip(&b).activity().len() > count).await;
        }
        for node in [&a, &b] {
            let entries = list(node);
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].preview, "normal");
        }
        target.clipboard.set_deferred_native(true);
        source.clipboard.set_unknown_representation_sizes(true);
        source.clipboard.copy(vec![text("lazy")], Sensitivity::Normal);
        common::until("deferred declaration applied", || list(&b).len() == 2).await;
        assert!(!list(&b)[0].available);
        let spec = target.clipboard.native_spec().unwrap();
        let rep = spec.inventory.items[0].representations[0].id;
        let id = list(&b)[0].id.clone();
        clip(&b).history(HistoryAction::Clear {}).unwrap();
        tokio::task::spawn_blocking(move || {
            let mut bytes = Vec::new();
            spec.contents.open(rep).unwrap().read_to_end(&mut bytes).unwrap();
            assert_eq!(bytes, b"lazy");
        })
        .await
        .unwrap();
        assert!(
            list(&b).is_empty(),
            "a late successful read cannot resurrect a cleared item"
        );
        assert_eq!(restore(&b, &id).await.unwrap_err().message(), EXPIRED);
        let id = list(&a)[0].id.clone();
        handle.set_paused(true);
        assert_eq!(
            handle.history(HistoryAction::List {}).unwrap(),
            HistoryState {
                entries: vec![],
                active: false
            }
        );
        handle.set_paused(false);
        handle.settle().await;
        assert_eq!(restore(&a, &id).await.unwrap_err().message(), EXPIRED);
        assert!(list(&a).is_empty());
        a.shutdown().await;
        b.shutdown().await;
    });
}

#[test]
fn bounds_expire_oldest_by_memory_and_count_and_reject_injected_payloads() {
    let mut journal = Journal {
        entries: VecDeque::new(),
        epoch: 0,
        roster: (GroupId([1; 16]), [0; 32]),
    };
    let mut item = Record {
        entry: HistoryEntry {
            id: String::new(),
            at_ms: 0,
            from_name: "private-name".into(),
            kind: HistoryKind::Text,
            preview: String::new(),
            bytes: 0,
            available: false,
        },
        remote: false,
        data: Data::Pending,
    };
    assert!(item.standard(text("secret-value")));
    for i in 0..ITEMS + 1 {
        let mut entry = item.entry.clone();
        entry.id = i.to_string();
        journal.entries.push_front(Record {
            entry,
            data: item.data.clone(),
            remote: false,
        });
        journal.trim(HISTORY_BYTES as u64);
    }
    assert!(journal.find("0").is_err());
    assert!(journal.find("1").is_ok());
    assert_eq!(journal.entries.front().unwrap().entry.id, ITEMS.to_string());
    journal.trim(item.entry.bytes);
    assert_eq!(journal.entries.len(), 1);
    let debug = format!("{:?}", item.entry);
    assert!(!debug.contains("private-name") && !debug.contains("secret-value"));
    for input in [
        r#"{"kind":"list","preview":"read me"}"#,
        r#"{"kind":"restore","id":"1","path":"/tmp/file"}"#,
    ] {
        assert!(serde_json::from_str::<HistoryAction>(input).is_err());
    }
}
