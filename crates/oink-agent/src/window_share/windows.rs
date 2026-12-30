//! Mac-local window shuttle. Only a Mac-originated, visible session may
//! consume a previous workspace. A viewer request never reads or writes one.
//! This mutex belongs solely to the blocking management workers: neither the
//! owner nor the pointer path acquires it, even to cancel an operation.

mod scenes;

use super::{ApiResult, Node, WindowRect, WindowTransfer, lock, state_error, unavailable};
use oink_foundation::window_share::{WindowSnap, WindowTile};
use oink_video::window_tools::{self, Desktop, Screen, Window, WindowKey};
use serde::{Deserialize, Serialize};
use std::{
    fs::OpenOptions,
    io::{self, Read},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

const MAX_HOMES: usize = 256;
const MAX_WINDOWS: usize = 16;
const MAX_PEERS: usize = 8;
const MAX_BYTES: usize = 128 * 1024;
const BUDGET: Duration = Duration::from_millis(1500);

pub(super) struct Windows {
    display: u32,
    memory: Option<Memory>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    started: bool,
    finished: bool,
    // A snapshot before any manual drags, amended by explicit sends and
    // returns. Only its extension slots enter the automatic one-shot cache.
    homes: Vec<(WindowKey, Home)>,
    // Never persisted or shared with another display session.
    undo: Vec<scenes::Undo>,
    selection: Option<scenes::Selection>,
}

impl State {
    fn remember(&mut self, key: WindowKey, home: Home) {
        if let Some(index) = self.homes.iter().position(|(id, _)| *id == key) {
            self.homes.remove(index);
        } else if self.homes.len() == MAX_HOMES {
            self.homes.remove(0);
        }
        self.homes.push((key, home));
    }

    // Record a crossing before AX writes: a failed verification can still
    // leave the window on the extension. Re-tiling there is not a new send.
    fn prepare_send(
        &mut self,
        desktop: &Desktop,
        window: Window,
        origin: Option<Home>,
    ) -> Result<(), window_tools::Error> {
        if !desktop.extension.holds(window.frame) {
            let home = Home::on_mac(desktop, window.frame).ok_or(window_tools::Error::Display)?;
            self.remember(window.key, origin.unwrap_or(home));
        }
        Ok(())
    }

    fn destination(&self, desktop: &Desktop, window: Window) -> WindowRect {
        if let Some((_, home)) = self.homes.iter().find(|(key, _)| *key == window.key)
            && let Some(screen) = desktop.mac.iter().find(|s| s.id == home.screen)
        {
            if screen.bounds == home.bounds {
                // Preserve even a deliberately partially off-screen window.
                return home.frame;
            }
            return fit(relative(home.frame, home.bounds), *screen);
        }
        // Created during the share, or the original monitor was unplugged.
        // Desktop::read requires at least one unmirrored physical screen.
        fit(relative(window.frame, desktop.extension.bounds), desktop.mac[0])
    }
}

fn relative(frame: WindowRect, bounds: WindowRect) -> WindowRect {
    WindowRect {
        x: frame.x - bounds.x,
        y: frame.y - bounds.y,
        ..frame
    }
}

/// Keep point offsets across a re-dock, shrinking only to fit a smaller mode.
fn fit(offset: WindowRect, screen: Screen) -> WindowRect {
    let area = screen.visible;
    let width = offset.width.min(area.width);
    let height = offset.height.min(area.height);
    WindowRect {
        x: area.x + (offset.x + screen.bounds.x - area.x).clamp(0., area.width - width),
        y: area.y + (offset.y + screen.bounds.y - area.y).clamp(0., area.height - height),
        width,
        height,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Home {
    screen: u32,
    bounds: WindowRect,
    frame: WindowRect,
}

impl Home {
    fn on_mac(desktop: &Desktop, frame: WindowRect) -> Option<Self> {
        let screen = desktop.mac.iter().find(|s| s.holds(frame))?;
        Some(Self {
            screen: screen.id,
            bounds: screen.bounds,
            frame,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Slot {
    key: WindowKey,
    // Actual settled frame after returning, never the requested position.
    home: Home,
    offset: WindowRect,
}

impl Slot {
    fn resume(self, desktop: &Desktop, homes: &[(WindowKey, Home)]) -> Option<(Window, WindowRect)> {
        // No nearest match, tolerance or app-level fallback. A change of even
        // one point, a different display, or a replaced process wins.
        let (_, live) = homes.iter().find(|(key, _)| *key == self.key)?;
        (*live == self.home).then(|| {
            (
                Window {
                    key: self.key,
                    frame: live.frame,
                },
                fit(self.offset, desktop.extension),
            )
        })
    }
}

impl Windows {
    pub(super) fn new(node: &Node, scope: String, locally_started: bool, display: u32) -> Self {
        Self {
            display,
            memory: Memory::for_session(node.data_dir(), scope, locally_started),
            state: Mutex::default(),
        }
    }

    pub(super) fn toggle(&self, rect: WindowRect, active: impl Fn() -> bool) -> ApiResult<WindowTransfer> {
        let mut state = lock(&self.state);
        if state.finished || !active() {
            return Err(state_error(window_tools::Error::Cancelled.to_string()));
        }
        let failure = |error: window_tools::Error| unavailable(error.to_string());
        let desktop = Desktop::read(self.display, rect).map_err(failure)?;
        let window = window_tools::focused().map_err(failure)?;
        if desktop.extension.holds(window.frame) {
            let target = state.destination(&desktop, window);
            let actual = desktop.place(window, target, true, active).map_err(failure)?;
            if let Some(home) = Home::on_mac(&desktop, actual) {
                state.remember(window.key, home);
            }
            Ok(WindowTransfer::Returned)
        } else {
            state.prepare_send(&desktop, window, None).map_err(failure)?;
            desktop
                .place(window, desktop.extension.centered(window.frame), true, active)
                .map_err(failure)?;
            Ok(WindowTransfer::Sent)
        }
    }

    pub(super) fn snap(&self, rect: WindowRect, tile: WindowTile, active: impl Fn() -> bool) -> ApiResult<WindowSnap> {
        let mut state = lock(&self.state);
        if state.finished || !active() {
            return Err(state_error(window_tools::Error::Cancelled.to_string()));
        }
        let failure = |error: window_tools::Error| unavailable(error.to_string());
        let desktop = Desktop::read(self.display, rect).map_err(failure)?;
        let window = window_tools::focused().map_err(failure)?;
        let target = desktop.extension.tile(tile);
        if !active() {
            return Err(state_error(window_tools::Error::Cancelled.to_string()));
        }
        state.prepare_send(&desktop, window, None).map_err(failure)?;
        let actual = desktop.arrange(window, target, true, active).map_err(failure)?;
        Ok(WindowSnap {
            adjusted: actual != target,
        })
    }

    pub(super) fn restore(&self, rect: WindowRect, active: impl Fn() -> bool) {
        let mut state = lock(&self.state);
        if state.finished || state.started || !active() {
            return;
        }
        state.started = true;
        let deadline = Instant::now() + BUDGET;
        let Ok(desktop) = Desktop::read(self.display, rect) else {
            return;
        };
        // A shortcut can beat the first stable video revision. Those windows
        // already have an explicit placement; only restore the untouched ones.
        let touched = state.homes.len();
        for window in desktop.scan(false) {
            if let Some(home) = Home::on_mac(&desktop, window.frame) {
                if state.homes[..touched].iter().any(|(key, _)| *key == window.key) {
                    continue;
                }
                if state.homes.len() == MAX_HOMES {
                    break;
                }
                state.homes.push((window.key, home));
            }
        }
        let Some(memory) = &self.memory else { return };
        let current = || Instant::now() < deadline && active();
        if !current() {
            return;
        }
        // Consume once, before sending anything. A crash or stale callback
        // cannot replay a workspace that was explicitly emptied this session.
        let Ok(slots) = memory.replace(Vec::new()) else { return };
        for slot in slots {
            if !current() {
                break;
            }
            if let Some((window, target)) = slot.resume(&desktop, &state.homes[touched..]) {
                let _ = desktop.place(window, target, false, current);
            }
        }
    }

    /// The display is still owned exclusively, but no viewer can receive it.
    /// The existing display-removal sweep handles all leftovers (including
    /// windows beyond our history/time budget). Never pull a window off a Mac
    /// display just because it was once sent during this session.
    pub(super) fn finish(&self, rect: WindowRect) {
        let mut state = lock(&self.state);
        if state.finished {
            return;
        }
        state.finished = true;
        let deadline = Instant::now() + BUDGET;
        let Ok(desktop) = Desktop::read(self.display, rect) else {
            return;
        };
        let current = || Instant::now() < deadline;
        let mut slots = Vec::new();
        for window in desktop.scan(true) {
            if !current() {
                break;
            }
            let target = state.destination(&desktop, window);
            if let Ok(frame) = desktop.place(window, target, false, current)
                && self.memory.is_some()
                && slots.len() < MAX_WINDOWS
                && let Some(home) = Home::on_mac(&desktop, frame)
            {
                slots.push(Slot {
                    key: window.key,
                    home,
                    offset: relative(window.frame, desktop.extension.bounds),
                });
            }
        }
        if let Some(memory) = &self.memory
            && (state.started || !slots.is_empty())
            && memory.replace(slots).is_err()
        {
            tracing::warn!("could not save the local extended-display window positions");
        }
    }
}

// One bounded, private cache, not one file per membership. The parent supplies
// the digest of the group and both signed memberships. Never use it as a path.
struct Memory {
    path: PathBuf,
    scope: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Workspace {
    scope: String,
    slots: Vec<Slot>,
}

fn valid_scope(scope: &str) -> bool {
    scope.len() == 64 && scope.bytes().all(|b| b.is_ascii_hexdigit())
}

fn valid_key(key: WindowKey) -> bool {
    key.number != 0 && key.pid > 0 && key.launched != 0
}

// Both stores are private, bounded, local files. Only the disposable
// one-shot cache may treat malformed contents as empty.
fn read_private(path: &Path, limit: usize) -> io::Result<Option<Vec<u8>>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    // SAFETY: geteuid has no preconditions.
    let owner = unsafe { libc::geteuid() };
    if !meta.is_file()
        || meta.uid() != owner
        || meta.nlink() != 1
        || meta.mode() & 0o077 != 0
        || meta.len() > limit as u64
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = Vec::with_capacity(meta.len() as usize);
    file.take(limit as u64 + 1).read_to_end(&mut data)?;
    if data.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(data))
}

impl Memory {
    fn for_session(dir: &Path, scope: String, local: bool) -> Option<Self> {
        (local && valid_scope(&scope)).then(|| Self {
            path: dir.join("window-positions-v1.json"),
            scope,
        })
    }

    fn read(&self) -> io::Result<Vec<Workspace>> {
        let data = match read_private(&self.path, MAX_BYTES) {
            Ok(Some(bytes)) => bytes,
            Ok(None) => return Ok(Vec::new()),
            Err(e) if e.kind() == io::ErrorKind::InvalidData => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let Ok(rows) = serde_json::from_slice::<Vec<Workspace>>(&data) else {
            return Ok(Vec::new());
        };
        if rows.len() > MAX_PEERS
            || rows.iter().enumerate().any(|(i, row)| {
                !valid_scope(&row.scope)
                    || rows[..i].iter().any(|other| other.scope == row.scope)
                    || row.slots.len() > MAX_WINDOWS
                    || row.slots.iter().enumerate().any(|(j, slot)| {
                        !valid_key(slot.key)
                            || slot.home.screen == 0
                            || !slot.home.frame.valid()
                            || !slot.home.bounds.valid()
                            || !slot.offset.valid()
                            || row.slots[..j].iter().any(|other| other.key == slot.key)
                    })
            })
        {
            return Ok(Vec::new());
        }
        Ok(rows)
    }

    /// Source display lifetimes are exclusive, including the final publication.
    fn replace(&self, slots: Vec<Slot>) -> io::Result<Vec<Slot>> {
        let mut rows = self.read()?;
        let previous = rows
            .iter()
            .position(|row| row.scope == self.scope)
            .map(|i| rows.remove(i).slots);
        if slots.is_empty() && previous.is_none() {
            return Ok(Vec::new());
        }
        if !slots.is_empty() {
            if rows.len() == MAX_PEERS {
                rows.remove(0);
            }
            rows.push(Workspace {
                scope: self.scope.clone(),
                slots,
            });
        }
        let bytes = serde_json::to_vec(&rows).map_err(io::Error::other)?;
        oink_foundation::storage::atomic_write(&self.path, &bytes)?;
        Ok(previous.unwrap_or_default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn rect(x: f64, y: f64, width: f64, height: f64) -> WindowRect {
        WindowRect { x, y, width, height }
    }

    pub(super) fn screen(id: u32, bounds: WindowRect) -> Screen {
        Screen {
            id,
            bounds,
            visible: WindowRect {
                y: bounds.y + 24.,
                height: bounds.height - 24.,
                ..bounds
            },
        }
    }

    pub(super) fn desktop() -> Desktop {
        Desktop {
            extension: screen(99, rect(-1600., -200., 1600., 1000.)),
            mac: vec![
                screen(1, rect(0., 0., 1440., 900.)),
                screen(2, rect(1440., -400., 900., 1440.)),
            ],
        }
    }

    fn slot() -> Slot {
        Slot {
            key: WindowKey {
                pid: 51,
                number: 27,
                launched: 100_123,
            },
            home: Home::on_mac(&desktop(), rect(1460., -330., 720., 800.)).unwrap(),
            offset: rect(85., 70., 930., 510.),
        }
    }

    #[test]
    fn exact_home_on_rotated_secondary_beats_main_and_recomputes_after_redock() {
        let mut layout = desktop();
        let s = slot();
        let window = Window {
            key: s.key,
            frame: rect(-1540., -150., 1330., 790.),
        };
        let mut state = State::default();
        state.remember(s.key, s.home);
        assert_eq!(state.destination(&layout, window), s.home.frame);
        layout.mac[1] = screen(2, rect(0., -1440., 900., 1440.));
        assert_eq!(state.destination(&layout, window), rect(20., -1370., 720., 800.));
        layout.mac.pop();
        assert_eq!(state.destination(&layout, window), rect(60., 50., 1330., 790.));
    }

    #[test]
    fn no_resume_for_closed_replaced_or_manually_moved_windows() {
        let layout = desktop();
        let s = slot();
        assert!(s.resume(&layout, &[]).is_none());
        for key in [
            WindowKey { pid: 99, ..s.key },
            WindowKey { number: 28, ..s.key },
            WindowKey {
                launched: 100_124,
                ..s.key
            },
        ] {
            assert!(s.resume(&layout, &[(key, s.home)]).is_none());
        }
        let frame = s.home.frame;
        for changed in [
            WindowRect {
                x: frame.x + 0.5,
                ..frame
            },
            WindowRect {
                height: frame.height + 1.,
                ..frame
            },
        ] {
            let live = Home::on_mac(&layout, changed).unwrap();
            assert!(s.resume(&layout, &[(s.key, live)]).is_none());
        }
        assert!(s.resume(&layout, &[(s.key, Home { screen: 8, ..s.home })]).is_none());
    }

    #[test]
    fn matching_actual_rest_restores_offset_and_fits_changed_viewer() {
        let s = slot();
        let mut layout = desktop();
        let homes = [(s.key, s.home)];
        let (live, target) = s.resume(&layout, &homes).unwrap();
        assert_eq!(live.frame, s.home.frame);
        assert_eq!(target, rect(-1515., -130., 930., 510.));
        layout.extension = screen(99, rect(2340., 500., 640., 400.));
        assert_eq!(s.resume(&layout, &homes).unwrap().1, layout.extension.visible);
    }

    #[test]
    fn latest_explicit_send_replaces_baseline_for_manual_drag_back() {
        let s = slot();
        let layout = desktop();
        let mut state = State::default();
        state.remember(s.key, s.home);
        let second = rect(105., 245., 400., 320.);
        state.remember(s.key, Home::on_mac(&layout, second).unwrap());
        let window = Window {
            key: s.key,
            frame: rect(-900., 200., 420., 350.),
        };
        assert_eq!(state.destination(&layout, window), second);
    }

    #[test]
    fn memory_is_private_bounded_one_shot_and_inaccessible_to_viewer_starts() {
        let dir = tempfile::tempdir().unwrap();
        let memory = |i: usize| Memory::for_session(dir.path(), format!("{i:064x}"), true).unwrap();
        let old = memory(0);
        old.replace(vec![slot()]).unwrap();
        assert_eq!(old.path.metadata().unwrap().mode() & 0o077, 0);
        assert!(Memory::for_session(dir.path(), old.scope.clone(), false).is_none());
        assert!(Memory::for_session(dir.path(), "../outside".into(), true).is_none());
        assert!(memory(1).replace(Vec::new()).unwrap().is_empty());
        assert_eq!(memory(0).replace(Vec::new()).unwrap(), vec![slot()]);
        assert!(memory(0).replace(Vec::new()).unwrap().is_empty());
        for i in 0..=MAX_PEERS {
            memory(i).replace(vec![slot()]).unwrap();
        }
        assert!(memory(0).replace(Vec::new()).unwrap().is_empty());
        assert_eq!(memory(1).replace(Vec::new()).unwrap(), vec![slot()]);
    }

    #[test]
    fn late_workers_cannot_consume_or_replace_the_next_sessions_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let cache = || Memory::for_session(dir.path(), "c".repeat(64), true).unwrap();
        let windows = Windows {
            display: 0,
            memory: Some(cache()),
            state: Mutex::new(State {
                finished: true,
                ..State::default()
            }),
        };
        cache().replace(vec![slot()]).unwrap();
        let rect = desktop().extension.bounds;
        windows.restore(rect, || panic!("retired session queried a new lease"));
        assert!(
            windows
                .toggle(rect, || panic!("retired session queried a new lease"))
                .is_err()
        );
        assert!(
            windows
                .snap(rect, WindowTile::Left, || panic!("retired lease"))
                .is_err()
        );
        windows.finish(rect);
        assert_eq!(cache().replace(Vec::new()).unwrap(), vec![slot()]);
    }

    #[test]
    fn corrupt_or_overlarge_cache_cannot_supply_restore_candidates() {
        let dir = tempfile::tempdir().unwrap();
        let memory = Memory::for_session(dir.path(), "b".repeat(64), true).unwrap();
        for data in [b"not JSON".to_vec(), vec![b' '; MAX_BYTES + 1]] {
            oink_foundation::storage::atomic_write(&memory.path, &data).unwrap();
            assert!(memory.replace(Vec::new()).unwrap().is_empty());
        }
    }
}
