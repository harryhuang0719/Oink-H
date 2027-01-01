use super::*;
use oink_display::{
    ChangeHandler, DisplayInfo,
    arrangement::{NativeConfiguration, NativeDisplay},
    physical::{Step, Strategy},
};
use oink_foundation::Rect;
use std::{cell::Cell, fs, sync::atomic::AtomicUsize};

fn monitor() -> Screen {
    Screen {
        key: "private-device-path".into(),
        hardware: "manufacturer-serial".into(),
        name: "Main".into(),
        primary: true,
        x: 0,
        y: 0,
        width: 1728,
        height: 1117,
        pixel_width: 3456,
        pixel_height: 2234,
        rotation: 0,
        refresh_millihz: 60_000,
        mode: "private-mode".into(),
    }
}

fn desktop(rows: Vec<Screen>) -> Desktop {
    let displays = rows
        .iter()
        .map(|d| NativeDisplay {
            key: d.key.clone(),
            mode: d.mode.clone(),
            mirror_of: None,
            primary: d.primary,
            bounds: Rect::new(d.x.into(), d.y.into(), d.width.into(), d.height.into()),
        })
        .collect();
    Desktop {
        screens: rows,
        native: NativeConfiguration { displays },
    }
}

struct Backend {
    current: Mutex<Desktop>,
    writes: AtomicUsize,
    supported: bool,
}

impl Backend {
    fn new() -> Self {
        Self {
            current: Mutex::new(desktop(vec![monitor()])),
            writes: AtomicUsize::default(),
            supported: true,
        }
    }
    fn change(&self, hz: u32) {
        lock(&self.current).screens[0].refresh_millihz = hz * 1000;
    }
    fn writes(&self) -> usize {
        self.writes.load(Ordering::Acquire)
    }
}

impl DisplayBackend for Backend {
    fn displays(&self) -> Result<Vec<DisplayInfo>, DisplayError> {
        unreachable!()
    }
    fn watch(&self, _: ChangeHandler) -> Result<(), DisplayError> {
        unreachable!()
    }
    fn physical_desktop(&self) -> Result<Desktop, DisplayError> {
        Ok(lock(&self.current).clone())
    }
    fn physical_strategy(&self, _: &Desktop, _: &[Screen]) -> Result<Strategy, DisplayError> {
        if self.supported {
            Ok(Strategy::Atomic)
        } else {
            Err(DisplayError::Unsupported)
        }
    }
    fn apply_physical_step(
        &self,
        expected: &Desktop,
        step: Step<'_>,
        authorized: &dyn Fn() -> bool,
    ) -> Result<(), DisplayError> {
        assert!(authorized());
        assert_eq!(*expected, *lock(&self.current));
        let Step::Configure(target) = step else {
            panic!("expected atomic restore")
        };
        self.writes.fetch_add(1, Ordering::Release);
        *lock(&self.current) = desktop(target.to_vec());
        Ok(())
    }
}

fn allowed() -> Result<Policy, Problem> {
    Ok(Policy {
        pause: 1,
        emergency: 0,
        arrangement: Some(3),
        allow_native: true,
        docked: false,
    })
}

fn guard<'a>(root: &'a Path, state: &'a State, backend: &'a Backend) -> Context<'a> {
    Context {
        state,
        backend,
        owner: [1; 32],
        boot: [2; 16],
        root,
        policy: &allowed,
    }
}

impl Context<'_> {
    fn list(&self) -> Snapshot {
        self.query(Action::List {}, &mut false).unwrap()
    }
    fn act(&self, action: Action) -> Snapshot {
        self.query(action, &mut false).unwrap()
    }
    fn save_baseline(&self) {
        let review = self.list();
        assert!(review.can_save);
        let saved = self.act(Action::Save {
            revision: review.revision,
        });
        assert_eq!(saved.source, Some(Source::Confirmed));
        assert_eq!(saved.saved, saved.current);
    }
}

#[test]
fn review_and_extension_capture_are_read_only_for_the_os_and_never_publish_secrets() {
    let root = tempfile::tempdir().unwrap();
    let state = State::default();
    let backend = Backend::new();
    let guard = guard(root.path(), &state, &backend);
    assert!(guard.list().can_save);
    assert!(fs::read_dir(root.path()).unwrap().next().is_none());
    guard.capture_before().unwrap();
    let first = guard.list();
    assert_eq!(first.source, Some(Source::BeforeExtension));
    assert!(first.can_save && !first.can_restore);
    let data = serde_json::to_string(&first).unwrap();
    for private in ["private-device-path", "manufacturer-serial", "private-mode"] {
        assert!(!data.contains(private));
    }
    backend.change(30);
    let review = guard.list();
    assert_eq!(review.drift, Drift::DuringExtension);
    assert!(review.can_restore && review.can_keep && !review.can_save);
    let rejected = guard.act(Action::Save {
        revision: review.revision,
    });
    assert_eq!(rejected.problem, Some(Problem::Stale));
    assert_eq!(rejected.saved, first.saved);
    assert_eq!(backend.writes(), 0);
    let restored = guard.act(Action::Restore {
        revision: rejected.revision,
    });
    assert_eq!(restored.drift, Drift::None);
    assert_eq!(restored.current, first.saved);
    assert_eq!(backend.writes(), 1);
}

#[test]
fn confirmed_baseline_survives_relaunch_and_a_preexisting_edit_is_not_attributed_to_extension() {
    let root = tempfile::tempdir().unwrap();
    let backend = Backend::new();
    let state = State::default();
    let first = guard(root.path(), &state, &backend);
    first.save_baseline();
    backend.change(50);
    first.capture_before().unwrap();
    assert_eq!(first.list().drift, Drift::Changed);
    let record = Record::load(root.path(), first.owner).unwrap().unwrap();
    assert_eq!(record.saved[0].refresh_millihz, 60_000);
    assert_eq!(record.before_extension.unwrap()[0].refresh_millihz, 50_000);
    backend.change(30);
    let anomaly = first.list();
    assert_eq!(anomaly.drift, Drift::DuringExtension);
    // The closing session observed the anomaly. Neither an immediate
    // reconnect nor a second active extension may replace the first evidence.
    lock(&state.0.evidence).extensions = 0;
    first.capture_before().unwrap();
    first.capture_before().unwrap();
    assert_eq!(first.list().drift, Drift::DuringExtension);
    let record = Record::load(root.path(), first.owner).unwrap().unwrap();
    assert_eq!(record.before_extension.unwrap()[0].refresh_millihz, 50_000);
    let restarted = State::default();
    let mut second = guard(root.path(), &restarted, &backend);
    second.boot = [9; 16];
    let review = second.list();
    assert_eq!(review.saved, anomaly.saved);
    assert_eq!(review.source, Some(Source::Confirmed));
    let stale = second.act(Action::Restore {
        revision: anomaly.revision,
    });
    assert_eq!(stale.problem, Some(Problem::Stale));
    let kept = second.act(Action::Keep {
        revision: stale.revision,
    });
    assert_eq!(kept.drift, Drift::None);
    assert_eq!(kept.saved, review.current);
    assert_eq!(first.list().saved, kept.saved);
    assert_eq!(backend.writes(), 0);
}

#[test]
fn authority_is_live_and_permission_is_not_inferred_from_an_extension() {
    let root = tempfile::tempdir().unwrap();
    let backend = Backend::new();
    let state = State::default();
    let access = Cell::new(Err(Problem::Paused));
    let policy = || access.get();
    let mut guard = guard(root.path(), &state, &backend);
    guard.policy = &policy;
    for p in [Problem::Paused, Problem::Unavailable] {
        access.set(Err(p));
        assert_eq!(guard.capture_before(), Err(p));
        assert_eq!(
            guard.query(
                Action::Save {
                    revision: String::new()
                },
                &mut false
            ),
            Err(p)
        );
        assert!(fs::read_dir(root.path()).unwrap().next().is_none());
    }
    access.set(allowed());
    guard.save_baseline();
    backend.change(48);
    let review = guard.list();
    access.set(Ok(Policy {
        allow_native: false,
        ..allowed().unwrap()
    }));
    let result = guard.act(Action::Restore {
        revision: review.revision,
    });
    assert_eq!(result.problem, Some(Problem::Stale));
    let disabled = guard.list();
    assert_eq!(disabled.problem, Some(Problem::Permission));
    assert!(!disabled.can_restore);
    let denied = guard.act(Action::Restore {
        revision: disabled.revision,
    });
    assert_eq!(denied.problem, Some(Problem::Permission));
    access.set(Ok(Policy {
        docked: true,
        ..allowed().unwrap()
    }));
    assert!(!guard.list().can_restore);
    assert_eq!(backend.writes(), 0);
}

#[test]
fn hardware_replacement_stale_preview_expiry_and_unplug_replug_cannot_replay() {
    let root = tempfile::tempdir().unwrap();
    let backend = Backend::new();
    let state = State::default();
    let guard = guard(root.path(), &state, &backend);
    guard.save_baseline();
    backend.change(30);
    let approved = guard.list();
    backend.change(50);
    let stale = guard.act(Action::Restore {
        revision: approved.revision,
    });
    assert_eq!(stale.problem, Some(Problem::Stale));
    state.invalidate();
    let aba = guard.act(Action::Restore {
        revision: stale.revision,
    });
    assert_eq!(aba.problem, Some(Problem::Stale));
    lock(&state.0.issued).as_mut().unwrap().1 -= Duration::from_secs(121);
    let expired = guard.act(Action::Restore { revision: aba.revision });
    assert_eq!(expired.problem, Some(Problem::Stale));
    lock(&backend.current).screens[0].hardware = "different-panel-same-port".into();
    let changed = guard.list();
    assert_eq!(changed.drift, Drift::Hardware);
    assert_ne!(changed.current[0].id, changed.saved[0].id);
    assert!(!changed.can_restore);
    let denied = guard.act(Action::Restore {
        revision: changed.revision,
    });
    assert_eq!(denied.problem, Some(Problem::Hardware));
    assert_eq!(backend.writes(), 0);
}

#[test]
fn unsupported_observation_is_not_an_implicit_partial_repair() {
    let root = tempfile::tempdir().unwrap();
    let backend = Backend {
        supported: false,
        ..Backend::new()
    };
    let state = State::default();
    let guard = guard(root.path(), &state, &backend);
    guard.save_baseline();
    backend.change(30);
    let review = guard.list();
    assert_eq!(review.problem, Some(Problem::Unsupported));
    assert!(!review.can_restore);
    assert_eq!(
        guard
            .act(Action::Restore {
                revision: review.revision
            })
            .problem,
        Some(Problem::Unsupported)
    );
    assert_eq!(backend.writes(), 0);
}

#[test]
fn malformed_snapshot_foreign_owner_and_unknown_commands_are_rejected_without_overwrite() {
    let root = tempfile::tempdir().unwrap();
    let backend = Backend::new();
    let state = State::default();
    let guard = guard(root.path(), &state, &backend);
    guard.save_baseline();
    assert_eq!(Record::load(root.path(), [9; 32]), Err(Problem::InvalidSnapshot));
    let file = fs::read_dir(root.path()).unwrap().next().unwrap().unwrap().path();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(file.metadata().unwrap().permissions().mode() & 0o077, 0);
    }
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    value["record"]["saved"][0]["rotation"] = 90.into();
    for bytes in [
        serde_json::to_vec(&value).unwrap(),
        b"{bad".to_vec(),
        vec![b' '; 513 * 1024],
    ] {
        oink_foundation::storage::atomic_write(&file, &bytes).unwrap();
        assert_eq!(guard.capture_before(), Err(Problem::InvalidSnapshot));
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }
    for data in [
        r#"{"kind":"restore"}"#,
        r#"{"kind":"restore","revision":"a","screens":[]}"#,
        r#"{"kind":"list","path":"file"}"#,
    ] {
        assert!(serde_json::from_str::<Action>(data).is_err());
    }
    assert_eq!(backend.writes(), 0);
}
