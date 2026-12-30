use super::*;
use crate::api::ApiError;
use oink_foundation::{
    storage::atomic_write,
    window_share::{MAX_WINDOW_SCENES, WindowSceneAction as Action},
};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
    sync::Mutex,
};

fn pair(dir: &Path, n: usize) -> Memory {
    Memory::for_session(dir, format!("{n:064x}"), true).unwrap()
}

fn owner(memory: Option<Memory>) -> Windows {
    Windows {
        display: 0,
        memory,
        state: Mutex::default(),
    }
}

fn error<T>(result: ApiResult<T>, prefix: &str) {
    match result {
        Err(ApiError::Unavailable { message }) => assert!(message.starts_with(prefix), "{message}"),
        _ => panic!("expected {prefix}"),
    }
}

fn write_scene(memory: &Memory) -> String {
    let mut store = Store::open(memory).unwrap();
    store
        .save("  Straße  ", || Ok(snapshot(&[sent(1), home(2), home(3)])))
        .unwrap();
    let scene = store.list().pop().unwrap();
    assert_eq!(scene.name, "Straße");
    assert_eq!((scene.windows, scene.screens), (3, 2));
    store.commit(|| true).unwrap();
    scene.id
}

#[test]
fn names_ids_and_updates_are_scoped_and_the_cache_is_not_the_scene_file() {
    let dir = tempfile::tempdir().unwrap();
    let a = pair(dir.path(), 1);
    let b = pair(dir.path(), 2);
    let id = write_scene(&a);
    assert!(!a.path.exists());
    let path = dir.path().join("window-scenes-v1.json");
    assert_eq!(path.metadata().unwrap().mode() & 0o077, 0);
    let mut other = Store::open(&b).unwrap();
    assert!(other.list().is_empty());
    error(other.placements(&id), "window_scene_missing:");
    error(other.update(&id, || panic!("cross-pair scan")), "window_scene_missing:");
    error(other.delete(&id), "window_scene_missing:");
    let other_id = write_scene(&b);
    let mut store = Store::open(&a).unwrap();
    error(
        store.save("STRASSE", || panic!("duplicate scan")),
        "window_scene_exists:",
    );
    for name in ["    ", "bad\nname", "hi\u{202e}x", &"x".repeat(33)] {
        error(store.rename(&id, name), "window_scene_name:");
    }
    let old = store.placements(&id).unwrap().len();
    error(
        store.update(&id, || {
            capture(&layout(), std::iter::empty(), || true, |_| Ok(None)).map(|r| r.0)
        }),
        "window_scene_empty:",
    );
    assert_eq!(store.placements(&id).unwrap().len(), old);
    store.update(&id, || Ok(snapshot(&[home(4)]))).unwrap();
    store.commit(|| true).unwrap();
    let owner = owner(Some(a));
    let run = |action| owner.scenes(desktop().extension.bounds, (1, 1), action, || true);
    let updated = run(Action::List).unwrap();
    assert!(updated.available);
    assert_eq!(updated.scenes[0].id, id);
    assert_eq!(updated.scenes[0].name, "Straße");
    assert_eq!(updated.scenes[0].windows, 1);
    let renamed = run(Action::Rename {
        id: id.clone(),
        name: "  办公  ".into(),
    })
    .unwrap();
    assert_eq!(renamed.scenes[0].name, "办公");
    assert_eq!(renamed.scenes[0].id, id);
    error(run(Action::Undo), "window_scene_undo:");
    assert!(run(Action::Delete { id }).unwrap().scenes.is_empty());
    assert!(run(Action::List).unwrap().scenes.is_empty());
    assert_eq!(Store::open(&b).unwrap().list()[0].id, other_id);
}

#[test]
fn legacy_scene_keys_remain_exact_until_an_explicit_update_saves_the_application() {
    // An actual v1 row, not a round trip through the current serializer.
    let dir = tempfile::tempdir().unwrap();
    let memory = pair(dir.path(), 1);
    let path = dir.path().join("window-scenes-v1.json");
    let id = "a".repeat(32);
    let legacy = serde_json::json!([{"scope": memory.scope,"scenes":[{
        "id":id, "name":"Desk", "windows":[{
            "key":{"number":1,"pid":42,"launched":12345}, "on":"extension",
            "visible":{"x":-1600,"y":-176,"width":1600,"height":976},
            "frame":{"x":-1600,"y":-176,"width":800,"height":976}
        }]
    }]}]);
    atomic_write(&path, &serde_json::to_vec(&legacy).unwrap()).unwrap();
    let mut store = Store::open(&memory).unwrap();
    let entries = store.placements(&id).unwrap();
    let report = replay(
        &mut State::default(),
        &layout(),
        Plan::ByApp(entries, &|_| panic!("no identity in v1")),
        [home(1)].into_iter(),
        || true,
        |window, target| {
            assert_eq!((window, target), (home(1), sent(1).frame));
            Ok(target)
        },
    )
    .unwrap();
    assert_eq!((report.applied, report.matched_by_app), (1, Some(0)));
    assert!(
        restarted(entries, 0, &[], &|_| panic!("legacy fallback"))
            .unwrap()
            .is_none()
    );

    store
        .update(&id, || {
            capture(
                &layout(),
                [home(9)].into_iter(),
                || true,
                |_| Ok(Some("org.example.Editor".into())),
            )
            .map(|r| r.0)
        })
        .unwrap();
    store.commit(|| true).unwrap();
    let updated = Store::open(&memory).unwrap();
    let entry = &updated.placements(&id).unwrap()[0];
    assert_eq!(entry.key, home(9).key);
    assert_eq!(entry.app.as_deref(), Some("org.example.Editor"));
    for bad in [
        "",
        "editor",
        "org..editor",
        "org.editor/path",
        "org.editor\n",
        &"a.".repeat(128),
    ] {
        let mut corrupt = legacy.clone();
        corrupt[0]["scenes"][0]["windows"][0]["app"] = bad.into();
        atomic_write(&path, &serde_json::to_vec(&corrupt).unwrap()).unwrap();
        error(Store::open(&memory), "window_scene_storage:");
    }
}

#[test]
fn rejected_arrangement_consumes_the_snapshot_without_touching_native_windows() {
    let dir = tempfile::tempdir().unwrap();
    let windows = owner(Some(pair(dir.path(), 1)));
    let (selection, options) = Selection::capture(
        layout(),
        (1, 1),
        (1..=2).map(home),
        || true,
        |_, _| Ok(Some("Editor".into())),
    )
    .unwrap();
    lock(&windows.state).selection = Some(selection);
    let action = Action::Arrange {
        layout: oink_foundation::window_share::WindowSceneLayout::Halves,
        tokens: options.into_iter().map(|choice| choice.token).collect(),
    };
    for generation in [(2, 1), (1, 1)] {
        error(
            windows.scenes(desktop().extension.bounds, generation, action.clone(), || true),
            "window_scene_selection:",
        );
    }
}

#[test]
fn neither_pair_nor_scene_limit_evicts_existing_work() {
    let dir = tempfile::tempdir().unwrap();
    let first = pair(dir.path(), 0);
    let id = write_scene(&first);
    let mut store = Store::open(&first).unwrap();
    for i in 1..MAX_WINDOW_SCENES {
        store.save(&format!("Scene {i}"), || Ok(snapshot(&[sent(1)]))).unwrap();
    }
    error(
        store.save("excess", || panic!("full catalog scan")),
        "window_scene_limit:",
    );
    error(store.rename(&id, "SCENE 1"), "window_scene_exists:");
    store.commit(|| true).unwrap();
    for n in 1..MAX_PEERS {
        write_scene(&pair(dir.path(), n));
    }
    let new = pair(dir.path(), MAX_PEERS);
    error(
        Store::open(&new).unwrap().save("new", || panic!("full store scan")),
        "window_scene_limit:",
    );
    let first = Store::open(&first).unwrap();
    assert_eq!(first.list().len(), MAX_WINDOW_SCENES);
    assert_eq!(first.placements(&id).unwrap().len(), 3);
}

#[test]
fn revoked_leases_viewer_starts_and_stale_writes_cannot_change_the_catalog() {
    let dir = tempfile::tempdir().unwrap();
    let a = pair(dir.path(), 1);
    let id = write_scene(&a);
    let mut pending = Store::open(&a).unwrap();
    pending.delete(&id).unwrap();
    assert!(pending.commit(|| false).is_err());
    assert_eq!(Store::open(&a).unwrap().list()[0].id, id);
    let mut pending = Store::open(&a).unwrap();
    pending.rename(&id, "stale").unwrap();
    let b = pair(dir.path(), 2);
    let other_id = write_scene(&b);
    error(pending.commit(|| true), "window_scene_storage:");
    assert_eq!(Store::open(&b).unwrap().list()[0].id, other_id);
    assert_eq!(Store::open(&a).unwrap().list()[0].name, "Straße");

    let rect = desktop().extension.bounds;
    let viewer = owner(Memory::for_session(dir.path(), a.scope.clone(), false));
    assert!(!viewer.scenes(rect, (1, 1), Action::List, || true).unwrap().available);
    for action in [
        Action::Delete { id: id.clone() },
        Action::ApplyByApp { id: id.clone() },
        Action::Candidates {},
        Action::Arrange {
            layout: oink_foundation::window_share::WindowSceneLayout::Halves,
            tokens: vec!["0".repeat(32), "1".repeat(32)],
        },
    ] {
        error(viewer.scenes(rect, (1, 1), action, || true), "window_scene_local_only:");
    }
    let retired = owner(Some(a));
    lock(&retired.state).finished = true;
    assert!(
        retired
            .scenes(rect, (1, 1), Action::Apply { id }, || panic!("retired lease"))
            .is_err()
    );
    assert_eq!(Store::open(retired.memory.as_ref().unwrap()).unwrap().list().len(), 1);
}

#[test]
fn refuses_links_exposed_files_oversize_and_corruption_without_replacing_them() {
    let dir = tempfile::tempdir().unwrap();
    let a = pair(dir.path(), 1);
    write_scene(&a);
    let path = dir.path().join("window-scenes-v1.json");
    let other = dir.path().join("other");
    fs::rename(&path, &other).unwrap();
    symlink(&other, &path).unwrap();
    error(Store::open(&a), "window_scene_storage:");
    fs::remove_file(&path).unwrap();
    fs::hard_link(&other, &path).unwrap();
    error(Store::open(&a), "window_scene_storage:");
    fs::remove_file(&other).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    error(Store::open(&a), "window_scene_storage:");
    let valid = fs::read(&path).unwrap();
    let json: serde_json::Value = serde_json::from_slice(&valid).unwrap();
    let mut malformed = vec![b"bad".to_vec(), vec![b' '; 1024 * 1024 + 1]];
    for pointer in [
        "/0/scope",
        "/0/scenes/0/id",
        "/0/scenes/0/name",
        "/0/scenes/0/windows/1/on/mac",
    ] {
        let mut bad = json.clone();
        *bad.pointer_mut(pointer).unwrap() = "".into();
        malformed.push(serde_json::to_vec(&bad).unwrap());
    }
    for pointer in [
        "/0/scenes/0/windows/0/key/launched",
        "/0/scenes/0/windows/0/visible/width",
    ] {
        let mut bad = json.clone();
        *bad.pointer_mut(pointer).unwrap() = 0.into();
        malformed.push(serde_json::to_vec(&bad).unwrap());
    }
    for pointer in ["", "/0/scenes", "/0/scenes/0/windows"] {
        let mut bad = json.clone();
        let items = bad.pointer_mut(pointer).unwrap().as_array_mut().unwrap();
        items.push(items[0].clone());
        malformed.push(serde_json::to_vec(&bad).unwrap());
    }
    let mut unknown = json;
    unknown[0]["scenes"][0]["windows"][0]["title"] = "invalid".into();
    malformed.push(serde_json::to_vec(&unknown).unwrap());
    let windows = owner(Some(a));
    for bytes in malformed {
        atomic_write(&path, &bytes).unwrap();
        let save = Action::Save { name: "never".into() };
        error(
            windows.scenes(desktop().extension.bounds, (1, 1), save, || true),
            "window_scene_storage:",
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }
}
