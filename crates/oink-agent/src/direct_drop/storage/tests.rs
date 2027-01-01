use super::*;
use std::{
    cell::Cell,
    fs,
    path::{Path, PathBuf},
};

fn file(path: &str, bytes: &[u8]) -> Item {
    Item {
        path: path.into(),
        dir: false,
        size: bytes.len() as u64,
        hash: blake3::hash(bytes).into(),
    }
}

fn dir(path: &str) -> Item {
    Item {
        path: path.into(),
        dir: true,
        size: 0,
        hash: [0; 32],
    }
}

fn stage_in(root: &Path) -> PathBuf {
    let mut entries = fs::read_dir(root).unwrap();
    let stage = entries.next().unwrap().unwrap().path();
    assert!(entries.next().is_none());
    assert!(stage.file_name().unwrap().to_str().unwrap().starts_with(".oink-drop-"));
    stage
}

fn assert_empty(root: &Path) {
    assert!(fs::read_dir(root).unwrap().next().is_none());
}

#[test]
fn rejects_nonportable_or_noncanonical_names_before_creating_anything() {
    let sandbox = tempfile::tempdir().unwrap();
    let destination = sandbox.path().join("received");
    for bad in [
        "",
        ".",
        "..",
        "../escape",
        "/etc",
        "a/",
        "a//b",
        "a/../b",
        "a/./b",
        "a\\b",
        "C:\\temp",
        "C:/temp",
        "\\\\host\\share",
        "NUL",
        "aux .txt",
        "Lpt².LOG",
        "CONOUT$",
        "report:stream",
        "a.",
        "b ",
        "x\0y",
        "x\ny",
        "x\u{202e}txt",
        "a/.oink-managed",
        "a/../x",
    ] {
        assert!(
            Incoming::new(&destination, vec![dir("a"), file(bad, b"x")]).is_err(),
            "{bad:?}"
        );
    }
    assert_empty(sandbox.path());
    for items in [
        vec![],
        vec![dir("missing/child")],
        vec![file("a", b""), file("a/b", b"x")],
        vec![dir("a"), file("A/file", b"x")],
        vec![dir("A"), dir("a")],
        vec![dir("A"), file("A", b"x")],
        vec![dir("a"), file("a/Straße", b""), file("a/STRASSE", b"x")],
        vec![Item { size: 1, ..dir("x") }],
        vec![Item {
            hash: [1; 32],
            ..dir("x")
        }],
        vec![Item {
            hash: [0; 32],
            ..file("x", b"")
        }],
        vec![dir(&"a".repeat(256))],
    ] {
        assert!(validate(&items).is_err(), "{items:?}");
    }
}

#[test]
fn bounds_roots_count_total_size_and_encoded_path_length() {
    let mut roots: Vec<_> = (0..MAX_ROOTS).map(|i| dir(&format!("root{i}"))).collect();
    assert_eq!(validate(&roots).unwrap(), 0);
    roots.push(dir("one-more"));
    assert!(validate(&roots).is_err());
    let mut items = vec![dir("root")];
    items.extend((1..MAX_ITEMS).map(|i| file(&format!("root/f{i}"), b"x")));
    assert_eq!(validate(&items).unwrap(), (MAX_ITEMS - 1) as u64);
    items.push(dir("extra"));
    assert!(validate(&items).is_err());
    let mut huge = file("huge", b"x");
    huge.size = MAX_BYTES;
    assert!(validate(&[huge, file("other", b"x")]).is_err());
    assert!(
        validate(&[Item {
            size: u64::MAX,
            ..file("overflow", b"x")
        }])
        .is_err()
    );
    let mut path = "a".to_string();
    let mut nested = vec![dir(&path)];
    for _ in 0..4 {
        path.push('/');
        path.push_str(&"文".repeat(85));
        nested.push(dir(&path));
    }
    assert!(validate(&nested).is_err());
}

#[test]
fn recursive_resume_crosses_files_and_preserves_empty_nodes() {
    let sandbox = tempfile::tempdir().unwrap();
    let source = sandbox.path().join("选择");
    let destination = sandbox.path().join("received");
    fs::create_dir_all(source.join("empty")).unwrap();
    fs::create_dir(source.join("sub")).unwrap();
    fs::write(source.join("a"), b"abc").unwrap();
    fs::write(source.join("b"), b"").unwrap();
    fs::write(source.join("sub/c"), b"defg").unwrap();
    fs::write(source.join("sub/.DS_Store"), b"metadata").unwrap();
    let mut sender = Source::prepare(std::slice::from_ref(&source), true, || false).unwrap();
    assert_eq!(validate(sender.items()).unwrap(), 7);
    assert!(sender.items().contains(&dir("选择/empty")));
    assert!(sender.items().contains(&file("选择/sub/c", b"defg")));
    let mut receiver = Incoming::new(&destination, sender.items().to_vec()).unwrap();
    assert!(sender.read_at(0, &mut []).is_err());
    let mut buf = [0; 8];
    assert_eq!(sender.read_at(0, &mut buf[..2]).unwrap(), 2);
    receiver.append(0, &buf[..2]).unwrap();
    let resume = receiver.offset();
    assert_eq!(resume, 2);
    assert!(receiver.append(1, b"old").is_err());
    assert!(receiver.append(3, b"gap").is_err());
    assert!(receiver.append(resume, b"too long").is_err());
    assert_eq!(sender.read_at(5, &mut buf).unwrap(), 2);
    assert_eq!(&buf[..2], b"fg");
    let n = sender.read_at(resume, &mut buf).unwrap();
    assert_eq!(&buf[..n], b"cdefg");
    receiver.append(resume, &buf[..n]).unwrap();
    assert_eq!(sender.read_at(7, &mut buf).unwrap(), 0);
    assert!(sender.read_at(8, &mut buf).is_err());
    let stage = stage_in(&destination);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [&stage, &stage.join("选择/a")] {
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o077, 0);
        }
    }
    let ready = receiver.finish(|| true).unwrap();
    assert!(!stage.exists());
    assert!(ready.file_name().unwrap().to_str().unwrap().starts_with("Oink Drop "));
    assert_empty(&ready.join("选择/empty"));
    assert_eq!(fs::read(ready.join("选择/a")).unwrap(), b"abc");
    assert_eq!(fs::read(ready.join("选择/b")).unwrap(), b"");
    assert_eq!(fs::read(ready.join("选择/sub/c")).unwrap(), b"defg");
    assert!(!ready.join("选择/sub/.DS_Store").exists());
    let unfiltered = Source::prepare(&[source], false, || false).unwrap();
    assert!(unfiltered.items().contains(&file("选择/sub/.DS_Store", b"metadata")));
}

#[test]
fn offset_reads_authenticate_unaligned_blocks_and_reject_changed_sources() {
    let sandbox = tempfile::tempdir().unwrap();
    let path = sandbox.path().join("file");
    let mut bytes = vec![1; (2 << 20) + 7];
    bytes[1 << 20..].fill(2);
    bytes[2 << 20..].fill(3);
    fs::write(&path, &bytes).unwrap();
    let mut source = Source::prepare(std::slice::from_ref(&path), false, || false).unwrap();
    let mut out = [0; 9];
    for offset in [(1 << 20) - 3, 2 << 20, (2 << 20) - 2, 0, 9] {
        let n = source.read_at(offset as u64, &mut out).unwrap();
        assert_eq!(&out[..n], &bytes[offset..offset + n]);
    }
    fs::write(&path, b"truncated").unwrap();
    assert!(source.read_at(18, &mut out).is_err());
    drop(source);
    let mut source = Source::prepare(std::slice::from_ref(&path), false, || false).unwrap();
    fs::rename(&path, sandbox.path().join("old")).unwrap();
    fs::write(&path, b"different").unwrap();
    assert!(source.read_at(1, &mut out).is_err());
}

#[test]
fn cancelled_hash_partial_receive_and_revoked_publication_leave_nothing() {
    let sandbox = tempfile::tempdir().unwrap();
    let path = sandbox.path().join("file");
    fs::File::create(&path).unwrap().set_len(8 << 20).unwrap();
    let polls = Cell::new(0);
    let result = Source::prepare(&[path], false, || {
        polls.set(polls.get() + 1);
        polls.get() > 5
    });
    assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::Interrupted));
    let dest = tempfile::tempdir().unwrap();
    let mut partial = Incoming::new(dest.path(), vec![file("a", b"xyz")]).unwrap();
    partial.append(0, b"x").unwrap();
    drop(partial);
    assert_empty(dest.path());
    let incomplete = Incoming::new(dest.path(), vec![file("a", b"xyz")]).unwrap();
    assert!(incomplete.finish(|| true).is_err());
    assert_empty(dest.path());
    let empty = vec![dir("root"), dir("root/nested"), file("zero", b"")];
    let revoked = Incoming::new(dest.path(), empty.clone()).unwrap();
    let grant = Cell::new(true);
    assert!(revoked.finish(|| grant.replace(false)).is_err());
    assert_empty(dest.path());
    let ready = Incoming::new(dest.path(), empty).unwrap().finish(|| true).unwrap();
    assert_empty(&ready.join("root/nested"));
    assert_eq!(fs::metadata(ready.join("zero")).unwrap().len(), 0);
}

#[test]
fn damaged_prefix_wrong_payload_and_extra_files_never_publish() {
    let dest = tempfile::tempdir().unwrap();
    for corruption in 0..3 {
        let mut receiver = Incoming::new(dest.path(), vec![file("a", b"abc"), file("b", b"def")]).unwrap();
        receiver.append(0, b"abcd").unwrap();
        let stage = stage_in(dest.path());
        match corruption {
            0 => fs::write(stage.join("a"), b"xxx").unwrap(),
            1 => fs::write(stage.join("extra"), b"extra").unwrap(),
            _ => {}
        }
        receiver.append(4, if corruption == 2 { b"xy" } else { b"ef" }).unwrap();
        assert!(receiver.finish(|| true).is_err());
        assert_empty(dest.path());
    }
}

#[test]
fn exclusive_move_cannot_replace_even_an_empty_folder() {
    let sandbox = tempfile::tempdir().unwrap();
    let stage = sandbox.path().join("incoming");
    let existing = sandbox.path().join("existing");
    fs::create_dir(&stage).unwrap();
    fs::create_dir(&existing).unwrap();
    fs::write(stage.join("marker"), b"private").unwrap();
    assert!(disk::move_new(&stage, &existing).is_err());
    assert_empty(&existing);
    assert_eq!(fs::read(stage.join("marker")).unwrap(), b"private");
}

#[cfg(unix)]
#[test]
fn refuses_links_at_selection_destination_and_in_the_staged_tree() {
    use std::os::unix::fs::symlink;
    let sandbox = tempfile::tempdir().unwrap();
    let outer = sandbox.path().join("outer");
    let selected = sandbox.path().join("selected");
    fs::create_dir(&outer).unwrap();
    fs::create_dir(&selected).unwrap();
    fs::write(outer.join("secret"), b"private").unwrap();
    let link = selected.join("link");
    symlink(&outer, &link).unwrap();
    for path in [selected.clone(), link.clone(), link.join("secret")] {
        assert!(Source::prepare(&[path], false, || false).is_err());
    }
    assert!(Incoming::new(&link, vec![dir("root")]).is_err());
    fs::remove_file(&link).unwrap();
    fs::hard_link(outer.join("secret"), selected.join("hard")).unwrap();
    assert!(Source::prepare(&[selected], false, || false).is_err());
    let dest = tempfile::tempdir().unwrap();
    let mut receiver = Incoming::new(dest.path(), vec![dir("root"), file("root/new", b"x")]).unwrap();
    let folder = stage_in(dest.path()).join("root");
    fs::remove_dir(&folder).unwrap();
    symlink(&outer, &folder).unwrap();
    assert!(receiver.append(0, b"x").is_err());
    drop(receiver);
    assert_empty(dest.path());
    assert!(!outer.join("new").exists());
    assert_eq!(fs::read(outer.join("secret")).unwrap(), b"private");
}
