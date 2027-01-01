use super::*;
use crate::{ChangeHandler, arrangement::NativeDisplay};
use std::sync::Mutex;

fn screen(key: &str, x: i32, y: i32, width: u32, height: u32, rotation: u16) -> Screen {
    Screen {
        key: key.into(),
        hardware: format!("panel:{key}"),
        name: "Identical model".into(),
        primary: x == 0 && y == 0,
        x,
        y,
        width,
        height,
        pixel_width: width,
        pixel_height: height,
        rotation,
        refresh_millihz: 60_000,
        mode: format!("{width}:{height}"),
    }
}

fn panels() -> Vec<Screen> {
    vec![
        screen("main", 0, 0, 1728, 1117, 0),
        screen("right", 1728, 0, 1920, 1080, 0),
    ]
}

fn portrait() -> Vec<Screen> {
    vec![panels().remove(0), screen("right", 1728, -1150, 1080, 1920, 90)]
}

fn desktop(screens: Vec<Screen>) -> Desktop {
    let displays = screens
        .iter()
        .chain([&screen("virtual", -1920, 0, 1920, 1200, 0)])
        .map(|s| NativeDisplay {
            key: s.key.clone(),
            bounds: s.rect(),
            primary: s.primary,
            mirror_of: None,
            mode: s.mode.clone(),
        })
        .collect();
    Desktop {
        screens,
        native: NativeConfiguration { displays },
    }
}

#[test]
fn capture_never_looks_up_virtual_or_either_side_of_a_mirror() {
    let mut native = desktop(panels()).native;
    let mut visible = native
        .displays
        .iter()
        .map(|d| DisplayInfo {
            key: d.key.clone(),
            name: "Display".into(),
            bounds: d.bounds,
            pixel_width: d.bounds.w as u32,
            pixel_height: d.bounds.h as u32,
            reference_extent: None,
            rotation_deg: 0,
            is_primary: d.primary,
            is_builtin: false,
            is_virtual: d.key == "virtual",
        })
        .collect::<Vec<_>>();
    let mut follower = native.displays[1].clone();
    follower.mirror_of = Some("right".into());
    follower.key = "mirror".into();
    native.displays.push(follower);
    visible.reverse();
    let read = |d: &DisplayInfo| {
        assert_eq!(d.key, "main");
        Ok(("hw".into(), "mode".into(), 60_000))
    };
    let observed = Desktop::capture(native.clone(), &visible, read).unwrap();
    assert_eq!(observed.screens.len(), 1);
    assert!(observed.validate_target(&observed.screens).is_err());
    visible[2].key = "unmatched".into();
    assert!(Desktop::capture(native, &visible, read).is_err());
}

#[derive(Clone, Copy, PartialEq)]
enum Behavior {
    Normal,
    Partial,
    Replace,
    IncorrectMode,
    RefuseStale,
    FailRollback,
}

struct Monitor {
    desktop: Mutex<Desktop>,
    calls: Mutex<Vec<&'static str>>,
    behavior: Behavior,
    strategy: Strategy,
}

impl Monitor {
    fn new(behavior: Behavior) -> Self {
        Self {
            desktop: Mutex::new(desktop(panels())),
            calls: Mutex::default(),
            behavior,
            strategy: Strategy::RotateFirst,
        }
    }
}

impl DisplayBackend for Monitor {
    fn displays(&self) -> Result<Vec<DisplayInfo>, DisplayError> {
        unreachable!()
    }
    fn watch(&self, _: ChangeHandler) -> Result<(), DisplayError> {
        unreachable!()
    }
    fn physical_desktop(&self) -> Result<Desktop, DisplayError> {
        Ok(self.desktop.lock().unwrap().clone())
    }
    fn physical_strategy(&self, _: &Desktop, _: &[Screen]) -> Result<Strategy, DisplayError> {
        Ok(self.strategy)
    }
    fn apply_physical_step(
        &self,
        expected: &Desktop,
        step: Step<'_>,
        authorized: &dyn Fn() -> bool,
    ) -> Result<(), DisplayError> {
        assert!(authorized());
        let mut live = self.desktop.lock().unwrap();
        assert_eq!(*live, *expected);
        let mut calls = self.calls.lock().unwrap();
        if self.behavior == Behavior::RefuseStale {
            live.screens[1].y = 11;
            return Err(ArrangementError::Changed.into());
        }
        let mut rows = live.screens.clone();
        match step {
            Step::Rotate(s) => {
                assert_eq!(s.key, "right");
                calls.push(if s.rotation == 0 { "landscape" } else { "portrait" });
                if self.behavior == Behavior::FailRollback && s.rotation == 0 {
                    return Err(DisplayError::Platform("cannot reverse".into()));
                }
                let old_y = rows[1].y;
                rows[1] = s.clone();
                rows[1].y = old_y;
                if self.behavior == Behavior::Replace {
                    rows[1].hardware = "replacement".into();
                }
            }
            Step::Configure(s) => {
                calls.push("layout");
                rows.clone_from_slice(s);
                if self.behavior == Behavior::IncorrectMode && s[1].rotation == 90 {
                    rows[1].pixel_width *= 2;
                }
                if matches!(self.behavior, Behavior::Partial | Behavior::FailRollback) && s[1].rotation == 90 {
                    rows[1].y = -700;
                    *live = desktop(rows);
                    return Err(DisplayError::Platform("partial".into()));
                }
            }
        }
        *live = desktop(rows);
        Ok(())
    }
}

#[test]
fn rotation_then_exact_placement_keeps_virtual_and_untouched_monitor() {
    let backend = Monitor::new(Behavior::Normal);
    restore(&backend, &desktop(panels()), &portrait(), &|| true).unwrap();
    assert_eq!(*backend.calls.lock().unwrap(), ["portrait", "layout"]);
    assert_eq!(backend.physical_desktop().unwrap(), desktop(portrait()));
}

#[test]
fn primary_mode_and_rotation_can_be_committed_atomically() {
    let mut backend = Monitor::new(Behavior::Normal);
    backend.strategy = Strategy::Atomic;
    let mut desired = portrait();
    desired[0] = screen("main", -1728, 0, 1728, 1117, 0);
    desired[1] = screen("right", 0, 0, 1080, 1920, 90);
    // A virtual screen at the target origin blocks an otherwise valid edit.
    assert!(desktop(panels()).validate_target(&desired).is_err());
    // Keep the virtual panel in place and move the former main display above.
    desired[0] = screen("main", 0, -1117, 1728, 1117, 0);
    desired[1].pixel_width *= 2;
    desired[1].pixel_height *= 2;
    desired[1].refresh_millihz = 59_940;
    restore(&backend, &desktop(panels()), &desired, &|| true).unwrap();
    assert_eq!(*backend.calls.lock().unwrap(), ["layout"]);
    assert_eq!(backend.physical_desktop().unwrap(), desktop(desired));
}

#[test]
fn partial_layout_and_unverified_hidpi_restore_pre_action_desktop() {
    for behavior in [Behavior::Partial, Behavior::IncorrectMode] {
        let backend = Monitor::new(behavior);
        let original = desktop(panels());
        assert_eq!(
            restore(&backend, &original, &portrait(), &|| true),
            Err(Failure::Failed)
        );
        assert_eq!(
            *backend.calls.lock().unwrap(),
            ["portrait", "layout", "landscape", "layout"]
        );
        assert_eq!(backend.physical_desktop().unwrap(), original);
    }
}

#[test]
fn failed_compensation_and_midflight_replacement_do_not_claim_success() {
    for behavior in [Behavior::FailRollback, Behavior::Replace] {
        let backend = Monitor::new(behavior);
        assert_eq!(
            restore(&backend, &desktop(panels()), &portrait(), &|| true),
            Err(Failure::RollbackFailed)
        );
        if behavior == Behavior::Replace {
            assert_eq!(*backend.calls.lock().unwrap(), ["portrait"]);
        }
    }
}

#[test]
fn revoked_authority_stops_further_stages_including_rollback() {
    let backend = Monitor::new(Behavior::Normal);
    let permit = || backend.calls.lock().unwrap().is_empty();
    assert_eq!(
        restore(&backend, &desktop(panels()), &portrait(), &permit),
        Err(Failure::RollbackFailed)
    );
    assert_eq!(*backend.calls.lock().unwrap(), ["portrait"]);
}

#[test]
fn malformed_snapshots_hotplug_and_unapproved_edits_never_reach_a_writer() {
    let backend = Monitor::new(Behavior::Normal);
    let original = desktop(panels());
    for change in 0..8 {
        let mut bad = portrait();
        match change {
            0 => bad[1].rotation = 45,
            1 => bad[1].key = "main".into(),
            2 => bad[1].hardware = "replacement".into(),
            3 => bad[0].primary = false,
            4 => bad[1].x = i32::MAX,
            5 => bad[1].pixel_height = 0,
            6 => bad[1].x -= 12,
            _ => {
                bad.pop();
            }
        }
        assert!(restore(&backend, &original, &bad, &|| true).is_err());
    }
    assert_eq!(
        restore(&backend, &original, &portrait(), &|| false),
        Err(Failure::Stale)
    );
    backend.desktop.lock().unwrap().native.displays.pop();
    assert_eq!(restore(&backend, &original, &portrait(), &|| true), Err(Failure::Stale));
    assert!(backend.calls.lock().unwrap().is_empty());
    let backend = Monitor::new(Behavior::RefuseStale);
    assert_eq!(restore(&backend, &original, &portrait(), &|| true), Err(Failure::Stale));
    assert_eq!(backend.physical_desktop().unwrap().screens[1].y, 11);
}
