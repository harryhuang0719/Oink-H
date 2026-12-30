use super::*;
use crate::api::ApiError;
use oink_foundation::window_share::{WindowSceneLayout::*, valid_session_id};

const GENERATION: (u64, u64) = (4, 9);

fn odd_layout() -> Layout {
    let mut desktop = desktop();
    desktop.extension = screen(99, rect(-1649., -339., 1001., 725.));
    Layout::new(desktop, |id| Some(if id == 1 { PRIMARY } else { SIDE }.into()))
}

fn picker() -> (Selection, Vec<String>) {
    let (selection, choices) = Selection::capture(
        odd_layout(),
        GENERATION,
        (1..=4).map(home),
        || true,
        |_, _| Ok(Some("Editor".into())),
    )
    .unwrap();
    (selection, choices.into_iter().map(|choice| choice.token).collect())
}

fn expired<T>(result: ApiResult<T>) {
    assert!(matches!(result, Err(ApiError::Unavailable { message }) if message.starts_with("window_scene_selection:")));
}

#[test]
fn picker_returns_only_safe_labels_and_numbers_repeated_apps_in_scan_order() {
    let (_, choices) = Selection::capture(
        layout(),
        GENERATION,
        [sent(1), home(1)].into_iter().chain((2..=10).map(home)),
        || true,
        |_, w| match w.key.number {
            1 | 5 => Ok(Some("编辑器".into())),
            2 => Err(Error::Unsupported),
            3 => Ok(Some("Sketch".into())),
            4 => Ok(None),
            6 => Ok(Some("/private/name".into())),
            7 => Ok(Some("x\u{202e}y".into())),
            8 => Ok(Some("bad\nlabel".into())),
            9 => Ok(Some("a".repeat(33))),
            _ => Err(Error::Unavailable),
        },
    )
    .unwrap();
    assert_eq!(
        choices.iter().map(|c| (c.app.as_str(), c.ordinal)).collect::<Vec<_>>(),
        [("编辑器", 1), ("Sketch", 1), ("编辑器", 2)]
    );
    for choice in choices {
        assert!(valid_session_id(&choice.token));
        let value = serde_json::to_value(choice).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 3);
    }
    let (_, empty) = Selection::capture(
        layout(),
        GENERATION,
        [home(1)].into_iter(),
        || true,
        |_, _| Err(Error::Unsupported),
    )
    .unwrap();
    assert!(empty.is_empty());
}

#[test]
fn expired_cross_snapshot_mixed_or_repeated_choices_do_not_authorize_movement() {
    let (picker_a, mut tokens) = picker();
    let (picker_b, other) = picker();
    let now = Instant::now();
    expired(picker_a.select((5, 9), Grid, &tokens, now));
    expired(picker_a.select((4, 10), Grid, &tokens, now));
    expired(picker_a.select(GENERATION, Grid, &tokens, now + Duration::from_secs(121)));
    expired(picker_a.select(GENERATION, Halves, &tokens, now));
    expired(picker_b.select(GENERATION, Grid, &tokens, now));
    tokens[3] = tokens[0].clone();
    expired(picker_a.select(GENERATION, Grid, &tokens, now));
    tokens[3] = other[3].clone();
    expired(picker_a.select(GENERATION, Grid, &tokens, now));
}

#[test]
fn odd_negative_work_area_has_no_seams_in_halves_grid_or_primary() {
    let (selection, tokens) = picker();
    let frames = |mode, count| {
        let selected = selection
            .select(GENERATION, mode, &tokens[..count], Instant::now())
            .unwrap();
        selection
            .preflight(&odd_layout(), mode, &selected, || true, |_| Ok(()))
            .unwrap()
            .into_iter()
            .map(|entry| entry.frame)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        frames(Halves, 2),
        [rect(-1649., -315., 500., 701.), rect(-1149., -315., 501., 701.)]
    );
    assert_eq!(
        frames(Grid, 4),
        [
            rect(-1649., -315., 500., 350.),
            rect(-1149., -315., 501., 350.),
            rect(-1649., 35., 500., 351.),
            rect(-1149., 35., 501., 351.),
        ]
    );
    let main = rect(-1649., -315., 667., 701.);
    assert_eq!(frames(Primary, 2), [main, rect(-982., -315., 334., 701.)]);
    assert_eq!(
        frames(Primary, 3),
        [main, rect(-982., -315., 334., 350.), rect(-982., 35., 334., 351.)]
    );
    assert_eq!(
        frames(Primary, 4),
        [
            main,
            rect(-982., -315., 334., 233.),
            rect(-982., -82., 334., 234.),
            rect(-982., 152., 334., 234.),
        ]
    );
}

#[test]
fn preflight_refuses_a_changed_desktop_or_last_window_and_propagates_revocation() {
    let (selection, tokens) = picker();
    let selected = selection.select(GENERATION, Grid, &tokens, Instant::now()).unwrap();
    expired(selection.preflight(
        &layout(),
        Grid,
        &selected,
        || true,
        |_| panic!("display already changed"),
    ));
    let layout = odd_layout();
    let mut moved = home(4);
    moved.frame.x += 1.;
    let mut reused = home(4);
    reused.key.launched += 1;
    for last in [moved, reused] {
        expired(selection.preflight(
            &layout,
            Grid,
            &selected,
            || true,
            |window| {
                if window.key.number != 4 || window == last {
                    Ok(())
                } else {
                    Err(Error::Unavailable)
                }
            },
        ));
    }
    assert!(matches!(
        selection.preflight(&layout, Grid, &selected, || true, |_| Err(Error::Permission)),
        Err(ApiError::Unavailable { message }) if message.starts_with("accessibility_permission_required:")
    ));
    let active = Cell::new(true);
    let result = selection.preflight(
        &layout,
        Grid,
        &selected,
        || active.get(),
        |window| {
            assert_eq!(window, home(1));
            active.set(false);
            Ok(())
        },
    );
    assert!(matches!(result, Err(ApiError::InvalidState { .. })));
}

#[test]
fn primary_uses_selection_order_and_one_step_undo_leaves_a_user_drag_alone() {
    let (selection, mut tokens) = picker();
    tokens.rotate_right(1);
    let layout = odd_layout();
    let selected = selection
        .select(GENERATION, Primary, &tokens[..3], Instant::now())
        .unwrap();
    let entries = selection
        .preflight(&layout, Primary, &selected, || true, |_| Ok(()))
        .unwrap();
    let mut state = State::default();
    let mut actual = Vec::new();
    let report = replay(
        &mut state,
        &layout,
        Plan::Arrange(&entries),
        selected.into_iter().rev(),
        || true,
        |window, mut frame| {
            if window == home(2) {
                frame.width -= 20.;
            }
            actual.push(Window { frame, ..window });
            Ok(frame)
        },
    )
    .unwrap();
    assert_eq!((report.applied, report.adjusted, report.skipped), (3, 1, 0));
    assert_eq!(actual[0], window(4, rect(-1649., -315., 667., 701.)));
    assert_eq!(actual[1], window(1, rect(-982., -315., 334., 350.)));
    assert_eq!(actual[2], window(2, rect(-982., 35., 314., 351.)));
    actual[1].frame.x -= 1.;
    let undo = replay(
        &mut state,
        &layout,
        Plan::Undo,
        actual.into_iter(),
        || true,
        |window, target| {
            assert_ne!(window.key.number, 1);
            assert_eq!(target, home(1).frame);
            Ok(target)
        },
    )
    .unwrap();
    assert_eq!((undo.applied, undo.skipped), (2, 1));
    assert!(state.undo.is_empty());
}
