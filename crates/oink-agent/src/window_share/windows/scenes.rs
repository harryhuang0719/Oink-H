//! Explicit, local-only named layouts. Neither automatic restore nor shutdown
//! opens this store. Undo belongs to this display owner, not to the file.
mod layout;
mod store;

use super::{
    ApiResult, Desktop, Home, MAX_PEERS, Memory, Screen, State, Window, WindowKey, WindowRect, Windows, lock,
    read_private, state_error, unavailable, valid_key, valid_scope,
};
use layout::{Layout, Output, Placement};
use oink_foundation::window_share::{MAX_SCENE_WINDOWS, WindowSceneAction, WindowSceneReport};
use oink_video::window_tools::Error;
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

fn capture(
    layout: &Layout,
    mut candidates: impl Iterator<Item = Window>,
    current: impl Fn() -> bool,
    mut eligible: impl FnMut(Window) -> Result<(), Error>,
) -> ApiResult<(Vec<Placement>, u32)> {
    let mut entries = Vec::<Placement>::new();
    let mut skipped = 0;
    while let Some(window) = candidates.next() {
        if entries.len() == MAX_SCENE_WINDOWS || !current() {
            skipped += 1 + candidates.count() as u32;
            break;
        }
        skipped += 1;
        let Some((on, screen)) = layout.locate(window.frame) else {
            continue;
        };
        if entries.iter().any(|entry| entry.key == window.key) {
            continue;
        }
        let entry = Placement {
            key: window.key,
            on: on.clone(),
            visible: screen.visible,
            frame: window.frame,
        };
        if !entry.valid() {
            continue;
        }
        match eligible(window) {
            Ok(()) => {
                entries.push(entry);
                skipped -= 1;
            }
            Err(Error::Unsupported | Error::Unavailable | Error::MoveFailed) => {}
            Err(error) => return Err(failure(error)),
        }
    }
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

#[derive(Clone, Copy)]
enum Plan<'a> {
    Apply(&'a [Placement]),
    Undo,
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
        Plan::Apply(_) => Vec::new(),
    };
    let mut changed = false;
    let count = match plan {
        Plan::Apply(entries) => entries.len(),
        Plan::Undo => previous.len(),
    };
    let request = |i: usize| match plan {
        Plan::Apply(entries) => (&entries[i], None),
        Plan::Undo => (&previous[i].before, Some(&previous[i])),
    };
    // Keep only exact process-incarnation + window-number matches. Work in
    // snapshot order, even when a formerly extended window is now on the Mac.
    let mut matched = [None; MAX_SCENE_WINDOWS];
    for window in live {
        if let Some(i) = (0..count).find(|&i| request(i).0.key == window.key) {
            matched[i] = Some(window);
        }
    }
    let mut report = WindowSceneReport {
        skipped: count as u32,
        ..WindowSceneReport::default()
    };
    for (i, window) in matched.into_iter().take(count).enumerate() {
        let Some(window) = window else { continue };
        let (entry, undo) = request(i);
        let Some((from, source)) = layout.locate(window.frame) else {
            continue;
        };
        if undo.is_some_and(|step| step.settled != window.frame || &step.on != from) {
            continue;
        }
        let Some(dest) = layout.resolve(&entry.on) else {
            continue;
        };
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
        report.adjusted +=
            u32::from(actual != target || (undo.is_some() && dest.visible == entry.visible && target != entry.frame));
        report.skipped -= 1;
    }
    Ok(report)
}

impl Windows {
    pub(in crate::window_share) fn scenes(
        &self,
        rect: WindowRect,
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
                before.desktop.eligible(window)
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
            replay(
                &mut state,
                &layout,
                plan,
                layout.windows(),
                current,
                |window, target| {
                    layout.desktop.arrange(window, target, false, || {
                        current() && layout.bound(window.frame) && layout.bound(target)
                    })
                },
            )
        };
        use WindowSceneAction::*;
        let write = matches!(action, Save { .. } | Update { .. } | Rename { .. } | Delete { .. });
        match action {
            List => {}
            Save { name } => store.save(&name, snapshot)?,
            Update { id } => store.update(&id, snapshot)?,
            Rename { id, name } => store.rename(&id, &name)?,
            Delete { id } => store.delete(&id)?,
            Apply { id } => report = move_windows(Plan::Apply(store.placements(&id)?))?,
            Undo => report = move_windows(Plan::Undo)?,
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
