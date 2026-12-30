use super::super::tests::{desktop, rect, screen};
use super::*;
use std::cell::Cell;

mod arrangement;
mod persistence;
mod restart;

const PRIMARY: &str = "7330608A-B103-4CCA-B6F9-47E5F9F153BC";
const SIDE: &str = "E7E6B24E-8340-4C92-9464-7F651B13CEC2";

fn layout() -> Layout {
    Layout::new(desktop(), |id| Some(if id == 1 { PRIMARY } else { SIDE }.into()))
}

fn window(number: u32, frame: WindowRect) -> Window {
    Window {
        key: WindowKey {
            number,
            pid: 42,
            launched: 12345,
        },
        frame,
    }
}

fn home(n: u32) -> Window {
    window(n, rect(80., 60., 710., 380.))
}

fn sent(n: u32) -> Window {
    window(n, rect(-1600., -176., 800., 976.))
}

fn snapshot(windows: &[Window]) -> Vec<Placement> {
    capture(&layout(), windows.iter().copied(), || true, |_| Ok(None))
        .unwrap()
        .0
}

#[test]
fn captures_only_unique_eligible_windows_and_counts_unexamined_tail() {
    let mut checked = 0;
    let input = [sent(1), sent(2), home(1), home(0)]
        .into_iter()
        .chain((3..=36).map(home));
    let (items, skipped) = capture(
        &layout(),
        input,
        || true,
        |w| {
            checked += 1;
            if w.key.number == 2 {
                Err(Error::Unsupported)
            } else {
                Ok(None)
            }
        },
    )
    .unwrap();
    assert_eq!(items.len(), MAX_SCENE_WINDOWS);
    assert_eq!(items[0].on, Output::Extension);
    assert_eq!(items[1].key, home(3).key);
    assert_eq!(items.last().unwrap().key, home(33).key);
    assert_eq!((checked, skipped), (33, 6));

    let current = Cell::new(true);
    let (items, skipped) = capture(
        &layout(),
        (1..=9).map(home),
        || current.get(),
        |_| {
            current.set(false);
            Ok(None)
        },
    )
    .unwrap();
    assert_eq!((items.len(), skipped), (1, 8));
    assert!(capture(&layout(), [home(1)].into_iter(), || true, |_| Err(Error::Unsupported)).is_err());
    assert!(capture(&layout(), [sent(1)].into_iter(), || true, |_| Err(Error::Permission)).is_err());
}

#[test]
fn remaps_to_live_uuids_after_rotation_and_extension_recreation_not_reused_ids() {
    let old = snapshot(&[
        sent(1),
        window(2, rect(720., 24., 720., 876.)),
        window(3, rect(1450., -260., 770., 450.)),
    ]);
    let mut new = desktop();
    new.extension = screen(405, rect(2000., -320., 1000., 624.));
    new.mac = vec![
        screen(1, rect(0., 0., 1000., 700.)),
        screen(7, rect(-800., -1224., 800., 1224.)),
    ];
    let new = Layout::new(new, |id| (id == 7).then(|| PRIMARY.into()));
    let live = [
        window(1, rect(-770., -1200., 500., 300.)),
        window(2, rect(2100., -200., 420., 310.)),
        window(3, rect(-770., -1000., 500., 300.)),
    ];
    let mut moved = Vec::new();
    let report = replay(
        &mut State::default(),
        &new,
        Plan::Apply(&old),
        live.into_iter().rev(),
        || true,
        |w, target| {
            moved.push((w.key.number, target));
            Ok(target)
        },
    )
    .unwrap();
    assert_eq!(
        moved,
        [
            (1, rect(2000., -296., 500., 600.)),
            (2, rect(-400., -1200., 400., 1200.))
        ]
    );
    assert_eq!((report.applied, report.skipped), (2, 1));
    assert!(!layout().unchanged(&new));
    let ambiguous = Layout::new(desktop(), |_| Some(PRIMARY.into()));
    assert!(ambiguous.resolve(&old[1].on).is_none());
    assert!(ambiguous.locate(home(1).frame).is_none());
}

#[test]
fn fit_clamps_oversize_and_offscreen_origins_without_rounding_gaps() {
    let area = rect(-1024., 70., 1001., 500.);
    let oversized = snapshot(&[window(1, rect(-1800., -300., 1900., 1300.))]);
    assert_eq!(oversized[0].remap(area), area);
    let halves = snapshot(&[sent(1), window(2, rect(-800., -176., 800., 976.))]);
    let a = halves[0].remap(area);
    let b = halves[1].remap(area);
    assert_eq!(a.x + a.width, b.x);
    assert_eq!(a.width + b.width, area.width);
}

#[test]
fn exact_matches_only_and_undo_requires_actual_settled_frame_once() {
    let entries = snapshot(&(1..=7).map(sent).collect::<Vec<_>>());
    let mut live = (1..=6).map(home).collect::<Vec<_>>();
    live[2].key.pid += 1;
    live[3].key.launched += 1;
    live[4].key.number = 45;
    let mut state = State::default();
    let clamped = rect(-1480., -140., 900., 801.);
    let report = replay(
        &mut state,
        &layout(),
        Plan::Apply(&entries),
        live.into_iter(),
        || true,
        |w, target| match w.key.number {
            1 => Ok(clamped),
            2 => Ok(target),
            6 => Err(Error::MoveFailed),
            _ => panic!("closed or replaced window"),
        },
    )
    .unwrap();
    assert_eq!((report.applied, report.adjusted, report.skipped), (2, 1, 5));
    assert_eq!(state.undo.len(), 2);
    let mut dragged = sent(2);
    dragged.frame.x += 0.5;
    let undo = replay(
        &mut state,
        &layout(),
        Plan::Undo,
        [window(1, clamped), dragged, sent(6)].into_iter(),
        || true,
        |w, target| {
            assert_eq!(w, window(1, clamped));
            assert_eq!(target, home(1).frame);
            Ok(target)
        },
    )
    .unwrap();
    assert_eq!((undo.applied, undo.skipped), (1, 1));
    assert!(state.undo.is_empty());
}

#[test]
fn undo_survives_an_empty_switch_and_fits_an_originally_overhanging_window() {
    let layout = layout();
    let mut state = State::default();
    let outside = window(1, rect(-30., 12., 710., 380.));
    let saved = snapshot(&[sent(1)]);
    let place = |_: Window, target| Ok(target);
    replay(
        &mut state,
        &layout,
        Plan::Apply(&saved),
        [outside].into_iter(),
        || true,
        place,
    )
    .unwrap();
    for windows in [vec![sent(1)], vec![sent(5)]] {
        replay(
            &mut state,
            &layout,
            Plan::Apply(&saved),
            windows.into_iter(),
            || true,
            place,
        )
        .unwrap();
    }
    let report = replay(
        &mut state,
        &layout,
        Plan::Undo,
        [sent(1)].into_iter(),
        || true,
        |_, target| {
            assert_eq!(target, rect(0., 24., 710., 380.));
            Ok(target)
        },
    )
    .unwrap();
    assert_eq!((report.applied, report.adjusted, report.skipped), (1, 1, 0));
    assert!(state.undo.is_empty());
}

#[test]
fn partial_cancel_retains_only_verified_changes_and_first_send_origins() {
    let layout = layout();
    let entries = snapshot(&[sent(1), sent(2), sent(3)]);
    let mut state = State::default();
    let report = replay(
        &mut state,
        &layout,
        Plan::Apply(&entries),
        (1..=3).map(home),
        || true,
        |w, target| match w.key.number {
            1 => Ok(target),
            2 => Err(Error::Cancelled),
            _ => panic!("started another AX operation after cancellation"),
        },
    )
    .unwrap();
    assert_eq!((report.applied, report.skipped), (1, 2));
    assert_eq!(state.undo.len(), 1);
    // Even an interrupted send might already have crossed the boundary.
    assert_eq!(state.destination(&layout.desktop, sent(2)), home(2).frame);
    assert!(
        replay(
            &mut state,
            &layout,
            Plan::Undo,
            [sent(1)].into_iter(),
            || false,
            |_, _| panic!("expired")
        )
        .is_err()
    );
    let mut reused = sent(1);
    reused.key.launched += 1;
    let report = replay(
        &mut state,
        &layout,
        Plan::Undo,
        [reused].into_iter(),
        || true,
        |_, _| panic!("reused identity"),
    )
    .unwrap();
    assert_eq!((report.applied, report.skipped), (0, 1));
}

#[test]
fn early_snap_and_retile_do_not_replace_the_return_origin_even_across_undo() {
    let mut state = State::default();
    let layout = layout();
    // A local shortcut can precede the startup scan. The touched prefix
    // survives retiling and keeps automatic resume away from this window.
    state.prepare_send(&layout.desktop, home(1), None).unwrap();
    state.prepare_send(&layout.desktop, sent(1), None).unwrap();
    assert!(!state.started);
    assert_eq!(state.homes.len(), 1);
    let retiled = window(1, rect(-800., -176., 800., 976.));
    replay(
        &mut state,
        &layout,
        Plan::Apply(&snapshot(&[retiled])),
        [sent(1)].into_iter(),
        || true,
        |_, t| Ok(t),
    )
    .unwrap();
    assert_eq!(state.destination(&layout.desktop, retiled), home(1).frame);
    let side = window(1, rect(1500., -110., 730., 610.));
    replay(
        &mut state,
        &layout,
        Plan::Apply(&snapshot(&[side])),
        [retiled].into_iter(),
        || true,
        |_, t| Ok(t),
    )
    .unwrap();
    assert_eq!(state.undo.len(), 1);
    replay(
        &mut state,
        &layout,
        Plan::Undo,
        [side].into_iter(),
        || true,
        |_, t| {
            assert_eq!(t, retiled.frame);
            Ok(t)
        },
    )
    .unwrap();
    assert_eq!(state.destination(&layout.desktop, retiled), home(1).frame);
    assert!(state.undo.is_empty());
}
