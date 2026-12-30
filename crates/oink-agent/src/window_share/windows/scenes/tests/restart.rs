use super::*;

const APP: &str = "org.example.Editor";

fn editor() -> Vec<Placement> {
    capture(&layout(), [sent(1)].into_iter(), || true, |_| Ok(Some(APP.into())))
        .unwrap()
        .0
}

fn replacement_window(number: u32) -> Window {
    let mut window = home(number);
    window.key.pid += 8;
    window.key.launched += 500;
    window
}

#[test]
fn only_explicit_restart_matching_can_use_a_new_window_and_undo_uses_its_real_key() {
    let mut entries = editor();
    let mut second = sent(2);
    second.key.pid += 1;
    second.frame.x += 800.;
    entries.extend(snapshot(&[second]));
    let survivor = Window {
        frame: home(2).frame,
        ..second
    };
    let new = replacement_window(8);
    let layout = layout();
    let mut state = State::default();
    let exact = replay(
        &mut state,
        &layout,
        Plan::Apply(&entries),
        [new].into_iter(),
        || true,
        |_, _| panic!("ordinary apply substituted the new process"),
    )
    .unwrap();
    assert_eq!((exact.applied, exact.skipped, exact.matched_by_app), (0, 2, None));

    let mut moves = Vec::new();
    let report = replay(
        &mut state,
        &layout,
        Plan::ByApp(&entries, &|id| {
            assert_eq!(id, APP);
            Ok(Some(new.key))
        }),
        [new, survivor].into_iter(),
        || true,
        |window, target| {
            moves.push(Window {
                frame: target,
                ..window
            });
            Ok(target)
        },
    )
    .unwrap();
    assert_eq!((report.applied, report.skipped, report.matched_by_app), (2, 0, Some(1)));
    assert_eq!(
        moves,
        [
            second,
            Window {
                frame: sent(1).frame,
                ..new
            }
        ]
    );
    let undo = replay(
        &mut state,
        &layout,
        Plan::Undo,
        moves.into_iter().chain([sent(1)]),
        || true,
        |window, target| {
            assert!(window.key == survivor.key || window.key == new.key);
            assert_eq!(target, home(1).frame);
            Ok(target)
        },
    )
    .unwrap();
    assert_eq!((undo.applied, undo.skipped), (2, 0));
}

#[test]
fn exact_match_never_falls_through_even_when_the_original_cannot_move() {
    let entries = editor();
    let report = replay(
        &mut State::default(),
        &layout(),
        Plan::ByApp(&entries, &|_| panic!("original still exists")),
        [replacement_window(9), home(1)].into_iter(),
        || true,
        |w, _| {
            assert_eq!(w, home(1));
            Err(Error::Unsupported)
        },
    )
    .unwrap();
    assert_eq!((report.applied, report.skipped, report.matched_by_app), (0, 1, Some(0)));
}

#[test]
fn closed_documents_reused_pids_older_instances_and_ambiguous_candidates_are_not_restarts() {
    let entries = editor();
    let new = replacement_window(9);
    let mut reused = home(1);
    reused.key.launched += 1;
    let mut older = new;
    older.key.launched = sent(1).key.launched - 1;
    for (live, resolved) in [
        (vec![home(5)], Some(home(5).key)),
        (vec![reused], Some(reused.key)),
        (vec![older], Some(older.key)),
        (vec![new, home(6)], Some(new.key)),
        (vec![new, replacement_window(10)], Some(new.key)),
        (vec![new], None), // another instance, hidden window or non-unique AX binding
        (vec![new], Some(replacement_window(10).key)), // replaced since CG scan
        (vec![], Some(new.key)),
    ] {
        assert!(restarted(&entries, 0, &live, &|_| Ok(resolved)).unwrap().is_none());
    }
}

#[test]
fn duplicate_or_mixed_saved_slots_are_not_filled_even_if_one_survives() {
    let new = replacement_window(9);
    for (pid, app) in [
        (42, None),
        (42, Some("org.example.Other")),
        (55, Some(APP)),
        (55, Some("org.example.editor")),
    ] {
        let mut entries = editor();
        let mut other = sent(2);
        other.key.pid = pid;
        entries.extend(snapshot(&[other]));
        entries[1].app = app.map(str::to_owned);
        let report = replay(
            &mut State::default(),
            &layout(),
            Plan::ByApp(&entries, &|_| panic!("ambiguous saved app")),
            [new, other].into_iter(),
            || true,
            |window, target| {
                assert_eq!(window, other);
                Ok(target)
            },
        )
        .unwrap();
        assert_eq!((report.applied, report.skipped, report.matched_by_app), (1, 1, Some(0)));
    }
}

#[test]
fn restart_lookup_cannot_outlive_the_lease_or_hide_a_permission_failure() {
    let entries = editor();
    let new = replacement_window(8);
    let active = Cell::new(true);
    let mut state = State::default();
    let report = replay(
        &mut state,
        &layout(),
        Plan::ByApp(&entries, &|_| {
            active.set(false);
            Ok(Some(new.key))
        }),
        [new].into_iter(),
        || active.get(),
        |_, _| panic!("expired during lookup"),
    )
    .unwrap();
    assert_eq!((report.applied, report.skipped, report.matched_by_app), (0, 1, Some(0)));
    assert!(state.undo.is_empty());
    assert!(matches!(
        replay(
            &mut state,
            &layout(),
            Plan::ByApp(&entries, &|_| Err(Error::Permission)),
            [new].into_iter(),
            || true,
            |_, _| panic!("no permission"),
        ),
        Err(crate::api::ApiError::Unavailable { message }) if message.starts_with("accessibility_permission_required:")
    ));
}
