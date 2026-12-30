//! Explicit, local-only named layouts. Neither automatic restore nor shutdown
//! opens this store. Undo belongs to this display owner, not to the file.
mod layout;
mod selection;
mod store;

use super::{
    ApiResult, Desktop, Home, MAX_PEERS, Memory, Screen, State, Window, WindowKey, WindowRect, Windows, lock,
    read_private, state_error, unavailable, valid_key, valid_scope,
};
use layout::{Layout, Output, Placement};
use oink_foundation::window_share::{MAX_SCENE_WINDOWS, WindowSceneAction, WindowSceneReport};
use oink_video::window_tools::{Error, replacement};
pub(super) use selection::Selection;
use std::time::{Duration, Instant};
use store::Store;

// One deadline across the whole batch, not a fresh timeout per application.
const BUDGET: Duration = Duration::from_secs(6);

fn cancelled() -> super::super::ApiError {
    state_error(Error::Cancelled.to_string())
}

fn failure(error: Error) -> super::super::ApiError {
    unavailable(error.to_string())
}

// The picker and named scenes have the same eligibility, capacity and
// cancellation rules. They request different, disjoint kinds of metadata.
fn scan(
    layout: &Layout,
    mut candidates: impl Iterator<Item = Window>,
    current: impl Fn() -> bool,
    mut inspect: impl FnMut(Window) -> Result<Option<String>, Error>,
    mut record: impl FnMut(Window, &Output, Screen, Option<String>) -> ApiResult<bool>,
) -> ApiResult<u32> {
    let mut seen = [WindowKey::default(); MAX_SCENE_WINDOWS];
    let mut count = 0;
    let mut skipped = 0;
    while let Some(window) = candidates.next() {
        if count == MAX_SCENE_WINDOWS || !current() {
            skipped += 1 + candidates.count() as u32;
            break;
        }
        skipped += 1;
        if !valid_key(window.key) || !window.frame.valid() || seen[..count].contains(&window.key) {
            continue;
        }
        let Some((on, screen)) = layout.locate(window.frame) else {
            continue;
        };
        let metadata = match inspect(window) {
            Ok(metadata) => metadata,
            Err(Error::Unsupported | Error::Unavailable | Error::MoveFailed) => continue,
            Err(error) => return Err(failure(error)),
        };
        if record(window, on, screen, metadata)? {
            seen[count] = window.key;
            count += 1;
            skipped -= 1;
        }
    }
    Ok(skipped)
}

fn capture(
    layout: &Layout,
    candidates: impl Iterator<Item = Window>,
    current: impl Fn() -> bool,
    eligible: impl FnMut(Window) -> Result<Option<String>, Error>,
) -> ApiResult<(Vec<Placement>, u32)> {
    let mut entries = Vec::new();
    let skipped = scan(layout, candidates, current, eligible, |window, on, screen, app| {
        let entry = Placement {
            key: window.key,
            app: app.filter(|id| layout::valid_bundle(id)),
            on: on.clone(),
            visible: screen.visible,
            frame: window.frame,
        };
        if !entry.valid() {
            return Ok(false);
        }
        entries.push(entry);
        Ok(true)
    })?;
    if entries.is_empty() {
        return Err(unavailable("window_scene_empty: no visible, movable windows to save"));
    }
    Ok((entries, skipped))
}

pub(super) struct Undo {
    before: Placement,
    // The actual AX + WindowServer result, not the requested rectangle.
    settled: WindowRect,
    on: Output,
    origin: Option<Home>,
}

type Resolve<'a> = &'a dyn Fn(&str) -> Result<Option<WindowKey>, Error>;

#[derive(Clone, Copy)]
enum Plan<'a> {
    Apply(&'a [Placement]),
    ByApp(&'a [Placement], Resolve<'a>),
    Arrange(&'a [Placement]),
    Undo,
}

// A missing window alone is not evidence of a restart. Reject ambiguity
// across the whole saved scene (including exact matches and mixed legacy
// slots), the current CG snapshot, and the native, uncapped AX/app lookup.
fn restarted(
    entries: &[Placement],
    index: usize,
    live: &[Window],
    resolve: Resolve<'_>,
) -> Result<Option<Window>, Error> {
    let entry = &entries[index];
    let Some(app) = entry.app.as_deref() else {
        return Ok(None);
    };
    if entries.iter().enumerate().any(|(i, other)| {
        i != index
            && (other.key.pid == entry.key.pid || other.app.as_ref().is_some_and(|id| id.eq_ignore_ascii_case(app)))
    }) || live.iter().any(|window| window.key.pid == entry.key.pid)
    {
        return Ok(None);
    }
    let Some(key) = resolve(app)? else { return Ok(None) };
    if key.launched <= entry.key.launched || entries.iter().any(|saved| saved.key.pid == key.pid) {
        return Ok(None);
    }
    let mut windows = live.iter().filter(|window| window.key.pid == key.pid);
    Ok(windows
        .next()
        .copied()
        .filter(|window| window.key == key && windows.next().is_none()))
}

fn replay(
    state: &mut State,
    layout: &Layout,
    plan: Plan<'_>,
    live: impl Iterator<Item = Window>,
    current: impl Fn() -> bool,
    mut arrange: impl FnMut(Window, WindowRect) -> Result<WindowRect, Error>,
) -> ApiResult<WindowSceneReport> {
    if !current() {
        return Err(cancelled());
    }
    // A no-match or already-applied preset must not erase the last real
    // switch. Consume an undo only when it is explicitly requested.
    let previous = match plan {
        Plan::Undo => std::mem::take(&mut state.undo),
        _ => Vec::new(),
    };
    let mut changed = false;
    let count = match plan {
        Plan::Apply(entries) | Plan::ByApp(entries, _) | Plan::Arrange(entries) => entries.len(),
        Plan::Undo => previous.len(),
    };
    let request = |i: usize| match plan {
        Plan::Apply(entries) | Plan::ByApp(entries, _) | Plan::Arrange(entries) => (&entries[i], None),
        Plan::Undo => (&previous[i].before, Some(&previous[i])),
    };
    let by_app = matches!(plan, Plan::ByApp(..));
    let mut snapshot = Vec::new();
    let mut matched = [None; MAX_SCENE_WINDOWS];
    for window in live {
        if let Some(i) = (0..count).find(|&i| request(i).0.key == window.key) {
            matched[i] = Some(window);
        }
        if by_app {
            snapshot.push(window);
        }
    }
    let mut report = WindowSceneReport {
        skipped: count as u32,
        matched_by_app: by_app.then_some(0),
        ..WindowSceneReport::default()
    };
    // Give surviving originals the budget first. Never substitute when an
    // exact window exists but cannot be moved or its destination disappeared.
    let exact = (0..count).filter(|&i| matched[i].is_some());
    let missing = (0..count).filter(|&i| by_app && matched[i].is_none());
    for i in exact.chain(missing) {
        let (entry, undo) = request(i);
        let Some(dest) = layout.resolve(&entry.on) else {
            continue;
        };
        let window = match (matched[i], plan) {
            (Some(window), _) => window,
            (None, _) if !current() => break,
            (None, Plan::ByApp(entries, resolve)) => match restarted(entries, i, &snapshot, resolve) {
                Ok(Some(window)) => window,
                Err(Error::Permission) if report.applied == 0 => return Err(failure(Error::Permission)),
                Err(Error::Permission | Error::Cancelled) => break,
                _ => continue,
            },
            _ => continue,
        };
        let Some((from, source)) = layout.locate(window.frame) else {
            continue;
        };
        if undo.is_some_and(|step| step.settled != window.frame || &step.on != from) {
            continue;
        }
        // Arrange only accepts visible targets, including on undo. A window
        // that used to cross a screen edge must be fitted, not silently lost.
        let target = entry.remap(dest.visible);
        if !target.valid() || layout.desktop.screen(target) != Some(dest) {
            continue;
        }
        if !current() {
            break;
        }
        let origin = if *from == Output::Extension && entry.on != Output::Extension {
            state
                .homes
                .iter()
                .find(|(key, _)| *key == window.key)
                .map(|(_, home)| *home)
        } else {
            None
        };
        if entry.on == Output::Extension {
            state
                .prepare_send(&layout.desktop, window, undo.and_then(|step| step.origin))
                .map_err(failure)?;
        }
        let actual = match arrange(window, target) {
            Ok(actual) if actual.valid() && dest.holds(actual) => actual,
            Err(Error::Permission) if report.applied == 0 => return Err(failure(Error::Permission)),
            Err(Error::Cancelled | Error::Permission) => break,
            Err(Error::Unavailable | Error::Unsupported | Error::Display) if matches!(plan, Plan::Arrange(_)) => {
                if report.applied == 0 {
                    return Err(selection::expired());
                }
                break;
            }
            _ => continue,
        };
        if let Some(home) = Home::on_mac(&layout.desktop, actual) {
            state.remember(window.key, home);
        }
        if undo.is_none() && actual != window.frame {
            if !changed {
                state.undo.clear();
                changed = true;
            }
            state.undo.push(Undo {
                before: Placement {
                    key: window.key,
                    app: None,
                    on: from.clone(),
                    visible: source.visible,
                    frame: window.frame,
                },
                settled: actual,
                on: entry.on.clone(),
                origin,
            });
        }
        report.applied += 1;
        if let Some(matched_by_app) = &mut report.matched_by_app {
            *matched_by_app += u32::from(window.key != entry.key);
        }
        report.adjusted +=
            u32::from(actual != target || (undo.is_some() && dest.visible == entry.visible && target != entry.frame));
        report.skipped -= 1;
    }
    Ok(report)
}

fn execute(
    state: &mut State,
    layout: &Layout,
    plan: Plan<'_>,
    live: impl Iterator<Item = Window>,
    current: impl Fn() -> bool + Copy,
) -> ApiResult<WindowSceneReport> {
    replay(state, layout, plan, live, current, |window, target| {
        layout.desktop.arrange(window, target, false, || {
            current() && layout.bound(window.frame) && layout.bound(target)
        })
    })
}

impl Windows {
    pub(in crate::window_share) fn scenes(
        &self,
        rect: WindowRect,
        generation: (u64, u64),
        action: WindowSceneAction,
        active: impl Fn() -> bool,
    ) -> ApiResult<WindowSceneReport> {
        let mut state = lock(&self.state);
        if state.finished || !active() {
            return Err(cancelled());
        }
        let Some(memory) = &self.memory else {
            return if matches!(action, WindowSceneAction::List) {
                Ok(WindowSceneReport::default())
            } else {
                Err(unavailable(
                    "window_scene_local_only: start the extended display from this Mac",
                ))
            };
        };
        use WindowSceneAction::*;
        // One picker snapshot per Mac-created display owner. Refresh and every
        // admitted arrangement consume it, including failed preflights.
        let pending = match action {
            Candidates {} | Arrange { .. } => state.selection.take(),
            _ => None,
        };
        let mut store = Store::open(memory)?;
        let deadline = Instant::now() + BUDGET;
        let current = || Instant::now() < deadline && active();
        let layout = || {
            if !active() {
                return Err(cancelled());
            }
            let desktop = Desktop::read(self.display, rect).map_err(failure)?;
            Ok(Layout::new(desktop, oink_display::macos_display_key))
        };
        let mut report = WindowSceneReport::default();
        let snapshot = || {
            let before = layout()?;
            let captured = capture(&before, before.windows(), current, |window| {
                before.desktop.scene_app(window)
            });
            if !active() {
                return Err(cancelled());
            }
            let (entries, skipped) = captured?;
            if !before.unchanged(&layout()?) {
                return Err(failure(Error::Display));
            }
            report.skipped = skipped;
            Ok(entries)
        };
        let mut move_windows = |plan| {
            if matches!(plan, Plan::Undo) && state.undo.is_empty() {
                return Err(unavailable("window_scene_undo: there is no scene placement to undo"));
            }
            let layout = layout()?;
            execute(&mut state, &layout, plan, layout.windows(), current)
        };
        let write = matches!(action, Save { .. } | Update { .. } | Rename { .. } | Delete { .. });
        match action {
            List => {}
            Save { name } => store.save(&name, snapshot)?,
            Update { id } => store.update(&id, snapshot)?,
            Rename { id, name } => store.rename(&id, &name)?,
            Delete { id } => store.delete(&id)?,
            Apply { id } => report = move_windows(Plan::Apply(store.placements(&id)?))?,
            ApplyByApp { id } => report = move_windows(Plan::ByApp(store.placements(&id)?, &replacement))?,
            Undo => report = move_windows(Plan::Undo)?,
            Candidates {} => {
                let before = layout()?;
                let windows = before.windows();
                let (selection, choices) =
                    Selection::capture(before, generation, windows, current, Desktop::candidate_name)?;
                if !selection.layout.unchanged(&layout()?) {
                    return Err(selection::expired());
                }
                state.selection = Some(selection);
                report.candidates = Some(choices);
            }
            Arrange { layout: mode, tokens } => {
                let pending = pending.ok_or_else(selection::expired)?;
                let selected = pending.select(generation, mode, &tokens, Instant::now())?;
                let before = layout()?;
                let entries = pending.preflight(&before, mode, &selected, current, |window| {
                    before.desktop.eligible(window)
                })?;
                if !before.unchanged(&layout()?) {
                    return Err(selection::expired());
                }
                report = execute(
                    &mut state,
                    &before,
                    Plan::Arrange(&entries),
                    selected.into_iter(),
                    current,
                )?;
            }
        }
        if !active() {
            return Err(cancelled());
        }
        report.scenes = store.list();
        report.available = true;
        report.can_undo = !state.undo.is_empty();
        if write {
            store.commit(active)?;
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests;
