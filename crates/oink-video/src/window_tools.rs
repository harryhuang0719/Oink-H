//! Blocking, Mac-local window operations. Nothing here opens an application,
//! brings a window forward, or addresses one by title. The native side checks
//! the session lease on this worker, never on the AppKit main thread.

use oink_foundation::window_share::{WindowRect, WindowSceneLayout, WindowTile};
use serde::{Deserialize, Serialize};
use std::{ffi::c_void, fmt, panic::AssertUnwindSafe};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Permission,
    Unavailable,
    Unsupported,
    MoveFailed,
    Display,
    Cancelled,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Permission => {
                "accessibility_permission_required: allow Oink-H to move windows in Accessibility settings"
            }
            Self::Unavailable => "window_unavailable: focus a visible app window on this Mac",
            Self::Unsupported => "window_not_controllable: choose a movable window outside full screen",
            Self::MoveFailed => "window_move_failed: the window did not settle on the requested display",
            Self::Display => "extended_display_not_dedicated: check the display arrangement and turn off mirroring",
            Self::Cancelled => "display_request_interrupted: the extended display changed or stopped",
        })
    }
}
impl std::error::Error for Error {}

fn check(status: i32) -> Result<(), Error> {
    match status {
        0.. => Ok(()),
        -1 => Err(Error::Permission),
        -2 => Err(Error::Unavailable),
        -3 => Err(Error::Unsupported),
        -5 => Err(Error::Display),
        -6 => Err(Error::Cancelled),
        _ => Err(Error::MoveFailed),
    }
}

/// The CG window number within one live process incarnation. Not a bundle
/// identifier: relaunching the same application must never match.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowKey {
    pub number: u32,
    pub pid: i32,
    pub launched: u64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Window {
    pub key: WindowKey,
    pub frame: WindowRect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Screen {
    pub id: u32,
    pub bounds: WindowRect,
    pub visible: WindowRect,
}

impl Screen {
    /// The same center-point rule as the final display-removal sweep.
    pub fn holds(&self, frame: WindowRect) -> bool {
        let x = frame.x + frame.width * 0.5;
        let y = frame.y + frame.height * 0.5;
        (self.bounds.x..self.bounds.x + self.bounds.width).contains(&x)
            && (self.bounds.y..self.bounds.y + self.bounds.height).contains(&y)
    }

    /// AppKit reports usable space in global points, even on a Retina display.
    pub fn tile(&self, tile: WindowTile) -> WindowRect {
        let area = self.visible;
        let left = (area.width / 2.).floor();
        match tile {
            WindowTile::Left => WindowRect { width: left, ..area },
            WindowTile::Right => WindowRect {
                x: area.x + left,
                width: area.width - left,
                ..area
            },
            WindowTile::Fill => area,
        }
    }

    /// Work in logical points. Round shared edges, not individual sizes, so
    /// the last tile keeps the remaining points even on a negative origin.
    pub fn arrangement(&self, mode: WindowSceneLayout, index: usize, count: usize) -> Option<WindowRect> {
        if !mode.accepts(count) || index >= count {
            return None;
        }
        let area = self.visible;
        let (column, row, rows) = match mode {
            WindowSceneLayout::Halves | WindowSceneLayout::Grid => {
                let side = if index.is_multiple_of(2) {
                    WindowTile::Left
                } else {
                    WindowTile::Right
                };
                (self.tile(side), index / 2, count / 2)
            }
            WindowSceneLayout::Primary => {
                let width = (area.width * 2. / 3.).floor();
                if index == 0 {
                    (WindowRect { width, ..area }, 0, 1)
                } else {
                    (
                        WindowRect {
                            x: area.x + width,
                            width: area.width - width,
                            ..area
                        },
                        index - 1,
                        count - 1,
                    )
                }
            }
        };
        let edge = |i: usize| {
            if i == rows {
                area.height
            } else {
                (area.height * i as f64 / rows as f64).floor()
            }
        };
        let top = edge(row);
        let frame = WindowRect {
            y: area.y + top,
            height: edge(row + 1) - top,
            ..column
        };
        (self.fits(frame) && frame.width > 1. && frame.height > 1.).then_some(frame)
    }

    fn fits(&self, target: WindowRect) -> bool {
        let area = self.visible;
        target.valid()
            && target.x >= area.x
            && target.y >= area.y
            && target.x + target.width <= area.x + area.width
            && target.y + target.height <= area.y + area.height
    }

    pub fn centered(&self, frame: WindowRect) -> WindowRect {
        let width = frame.width.min(self.visible.width);
        let height = frame.height.min(self.visible.height);
        WindowRect {
            x: self.visible.x + ((self.visible.width - width) / 2.).floor(),
            y: self.visible.y + ((self.visible.height - height) / 2.).floor(),
            width,
            height,
        }
    }
}

#[derive(Clone, Copy)]
enum Placement {
    Transfer,
    Arrange,
}

#[derive(Debug)]
pub struct Desktop {
    pub extension: Screen,
    /// Primary first, excluding mirrored and other extension displays.
    pub mac: Vec<Screen>,
}

impl Desktop {
    pub fn read(display: u32, bounds: WindowRect) -> Result<Self, Error> {
        let mut screens = [NativeScreen::default(); 32];
        // SAFETY: Native code writes at most capacity records synchronously.
        let n = unsafe { oink_shuttle_screens(display, bounds.into(), screens.as_mut_ptr(), screens.len()) };
        check(n)?;
        Ok(Self {
            extension: screens[0].into(),
            mac: screens[1..n as usize].iter().copied().map(Screen::from).collect(),
        })
    }

    pub fn screen(&self, frame: WindowRect) -> Option<Screen> {
        std::iter::once(&self.extension)
            .chain(&self.mac)
            .find(|s| s.holds(frame))
            .copied()
    }

    /// A bounded CG-only candidate list. A candidate cannot be moved until AX
    /// confirms its exact identity, visibility, movability and current frame.
    pub fn scan(&self, extension: bool) -> impl Iterator<Item = Window> + use<> {
        let mut windows = Vec::<NativeWindow>::with_capacity(256);
        // SAFETY: The native scan initializes the first n elements only, never
        // exceeding the supplied capacity, and retains no pointer to the Vec.
        unsafe {
            let n = oink_shuttle_scan(
                self.extension.bounds.into(),
                extension,
                windows.as_mut_ptr(),
                windows.capacity(),
            );
            windows.set_len(n);
        }
        windows.into_iter().map(Window::from)
    }

    /// Read-only check for an explicit local scene capture. A later placement
    /// always rechecks the window and layout, even if this just succeeded.
    pub fn eligible(&self, window: Window) -> Result<(), Error> {
        self.inspect(window, false, &mut []).map(|_| ())
    }

    /// Only a uniquely running, single-window app gets restart matching.
    /// Other eligible windows can still be captured and restored exactly.
    pub fn scene_app(&self, window: Window) -> Result<Option<String>, Error> {
        self.inspect(window, false, &mut [0; 256])
    }

    /// Picker metadata for an eligible window, never its title.
    pub fn candidate_name(&self, window: Window) -> Result<Option<String>, Error> {
        self.inspect(window, true, &mut [0; 256])
    }

    fn inspect(&self, window: Window, label: bool, text: &mut [u8]) -> Result<Option<String>, Error> {
        let from = self.screen(window.frame).ok_or(Error::Display)?;
        let out = if text.is_empty() {
            std::ptr::null_mut()
        } else {
            text.as_mut_ptr()
        };
        // SAFETY: The optional synchronous output is bounded by text.len().
        // Native code neither retains this buffer nor passes out AX handles.
        let n = unsafe {
            oink_shuttle_eligible(
                window.into(),
                from.into(),
                self.extension.into(),
                label,
                out,
                text.len(),
            )
        };
        check(n)?;
        if n == 0 {
            return Ok(None);
        }
        Ok(std::str::from_utf8(&text[..n as usize]).ok().map(str::to_owned))
    }

    /// Local, explicit commands only. A focused tile always goes to the
    /// extension. A scene may also restore a window on a physical screen.
    pub fn arrange(
        &self,
        window: Window,
        target: WindowRect,
        focused: bool,
        active: impl Fn() -> bool,
    ) -> Result<WindowRect, Error> {
        self.move_window(Placement::Arrange, window, target, focused, active)
    }

    /// Only moves across the boundary of this one dedicated display. Returns
    /// the actual confirmed frame; accepted requests may be clamped by macOS.
    pub fn place<F: Fn() -> bool>(
        &self,
        window: Window,
        target: WindowRect,
        focused: bool,
        active: F,
    ) -> Result<WindowRect, Error> {
        self.move_window(Placement::Transfer, window, target, focused, active)
    }

    fn route(
        &self,
        placement: Placement,
        frame: WindowRect,
        target: WindowRect,
        focused: bool,
    ) -> Result<(Screen, Screen), Error> {
        let from = self.screen(frame).ok_or(Error::Display)?;
        let to = self.screen(target).ok_or(Error::Display)?;
        let sending = to.id == self.extension.id;
        let allowed = match placement {
            // The original home may intentionally be partially off screen.
            Placement::Transfer => (from.id == self.extension.id) != sending,
            Placement::Arrange => (!focused || sending) && to.fits(target),
        };
        allowed.then_some((from, to)).ok_or(Error::Display)
    }

    fn move_window<F: Fn() -> bool>(
        &self,
        placement: Placement,
        window: Window,
        target: WindowRect,
        focused: bool,
        active: F,
    ) -> Result<WindowRect, Error> {
        let (from, to) = self.route(placement, window.frame, target, focused)?;
        let request = NativeMove {
            window: window.into(),
            from: from.into(),
            to: to.into(),
            target: target.into(),
            display: self.extension.id,
            focused,
        };
        unsafe extern "C" fn current<F: Fn() -> bool>(context: *const c_void) -> bool {
            // SAFETY: move_window lends &active to this synchronous call only.
            let active = unsafe { &*context.cast::<F>() };
            std::panic::catch_unwind(AssertUnwindSafe(active)).unwrap_or(false)
        }
        let mut actual = NativeRect::default();
        let context = std::ptr::from_ref(&active).cast();
        // SAFETY: All arguments live through the call; neither the callback
        // nor its context is retained or dispatched to a different thread.
        check(unsafe {
            match placement {
                Placement::Transfer => oink_shuttle_place(&request, current::<F>, context, &mut actual),
                Placement::Arrange => {
                    oink_shuttle_arrange(&request, self.extension.into(), current::<F>, context, &mut actual)
                }
            }
        })?;
        Ok(actual.into())
    }
}

/// Read-only resolution, not a capability. The agent must still match this
/// key to its live scan, exclude the old process and revalidate before AX.
pub fn replacement(bundle: &str) -> Result<Option<WindowKey>, Error> {
    let mut key = WindowKey::default();
    // SAFETY: The borrowed string and output live throughout the synchronous call.
    let n = unsafe { oink_shuttle_replacement(bundle.as_ptr(), bundle.len(), &mut key) };
    check(n)?;
    Ok((n > 0).then_some(key))
}

pub fn focused() -> Result<Window, Error> {
    focused_pid(0)
}

fn focused_pid(pid: i32) -> Result<Window, Error> {
    let mut window = NativeWindow::default();
    // SAFETY: The out pointer is writable and not retained.
    check(unsafe { oink_shuttle_focus(pid, &mut window) })?;
    Ok(window.into())
}

/// Test-support never resolves a different app when the fixture loses focus.
#[cfg(feature = "test-support")]
pub fn focused_fixture(child: &mut std::process::Child) -> anyhow::Result<Window> {
    use anyhow::{Context, ensure};

    let pid = i32::try_from(child.id())?;
    ensure!(pid > 0 && child.try_wait()?.is_none(), "missing test child");
    let window = focused_pid(pid).context("resolving the foreground test window")?;
    ensure!(window.key.pid == pid, "the test child lost focus");
    Ok(window)
}

/// Only for the isolated AppKit probe. Take the still-unreaped child, not a
/// caller-supplied PID. All moves use the one original test window's key.
#[cfg(feature = "test-support")]
pub fn shuttle_probe(
    display: u32,
    bounds: WindowRect,
    child: &mut std::process::Child,
) -> anyhow::Result<(WindowRect, WindowRect, WindowRect)> {
    use anyhow::{Context, ensure};

    let desktop = Desktop::read(display, bounds).context("reading the test display")?;
    let window = focused_fixture(child)?;
    ensure!(
        desktop.mac.iter().any(|s| s.holds(window.frame)),
        "fixture not on a physical screen: {:?}, displays: {:?}",
        window.frame,
        desktop.mac
    );
    desktop
        .eligible(window)
        .context("checking the fixture without changing it")?;
    let sent = desktop
        .place(window, desktop.extension.centered(window.frame), true, || true)
        .context("sending the focused fixture to the extension")?;
    let mut live = Window { frame: sent, ..window };
    live.frame = desktop
        .place(live, window.frame, false, || true)
        .context("returning the fixture")?;
    ensure!(live == window, "transfer changed the initial frame: {:?}", live.frame);

    for tile in [WindowTile::Left, WindowTile::Right, WindowTile::Fill] {
        let desktop = Desktop::read(display, bounds)?;
        let target = desktop.extension.tile(tile);
        live.frame = desktop
            .arrange(live, target, true, || true)
            .with_context(|| format!("tiling {tile:?}"))?;
        ensure!(
            live.frame == target,
            "{tile:?}: expected {target:?}, got {:?}",
            live.frame
        );
    }
    live.frame = desktop
        .place(live, window.frame, false, || true)
        .context("restoring after tiling")?;
    ensure!(live == window, "tiling changed the initial frame: {:?}", live.frame);

    // Exercise the non-activating scene path without opening a second window
    // or allowing the probe to choose any other process as a target.
    ensure!(focused_fixture(child)?.key == window.key, "fixture lost focus");
    let desktop = Desktop::read(display, bounds)?;
    desktop.eligible(live).context("rechecking the test subject")?;
    let destination = desktop
        .mac
        .iter()
        .find(|s| !s.holds(window.frame))
        .unwrap_or(&desktop.mac[0]);
    let target = destination.tile(WindowTile::Left);
    live.frame = desktop
        .arrange(live, target, false, || true)
        .context("applying scene placement")?;
    ensure!(live.frame == target, "scene missed its target");
    live.frame = desktop
        .arrange(live, window.frame, false, || true)
        .context("undoing scene placement")?;
    ensure!(
        live == window,
        "scene undo changed the original frame: {:?} -> {:?}",
        window.frame,
        live.frame
    );
    Ok((window.frame, sent, live.frame))
}

/// Exercise the same geometry and AX placement as the local chooser. Never
/// accept a caller-supplied window ID, a reaped process, or a different app.
#[cfg(feature = "test-support")]
pub fn workspace_probe(display: u32, bounds: WindowRect, child: &mut std::process::Child) -> anyhow::Result<()> {
    use WindowSceneLayout::*;
    use anyhow::{Context, ensure};

    let owner = focused_fixture(child)?.key;
    let desktop = Desktop::read(display, bounds)?;
    let mut fixtures = desktop
        .scan(false)
        .filter(|w| w.key.pid == owner.pid && w.key.launched == owner.launched)
        .collect::<Vec<_>>();
    ensure!(fixtures.len() == 4, "expected four visible fixture windows");
    for &window in &fixtures {
        desktop.eligible(window)?;
        ensure!(desktop.scene_app(window)?.is_none(), "ambiguous app accepted");
    }
    let originals = fixtures.clone();
    for (mode, count) in [(Halves, 2), (Grid, 4), (Primary, 4)] {
        ensure!(child.try_wait()?.is_none(), "test process exited");
        let desktop = Desktop::read(display, bounds)?;
        for (index, window) in fixtures.iter_mut().take(count).enumerate() {
            let target = desktop
                .extension
                .arrangement(mode, index, count)
                .context("invalid work area")?;
            window.frame = desktop
                .arrange(*window, target, false, || true)
                .with_context(|| format!("placing fixture {} in {mode:?}", index + 1))?;
            ensure!(window.frame == target, "{mode:?} did not settle on its requested tile");
        }
    }
    for (&window, original) in fixtures.iter().zip(originals) {
        let restored = Desktop::read(display, bounds)?.arrange(window, original.frame, false, || true)?;
        ensure!(restored == original.frame, "fixture did not return to its exact origin");
    }
    Ok(())
}

// WindowRect has Rust layout; keep the native ABI private and explicit.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NativeRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NativeWindow {
    key: WindowKey,
    frame: NativeRect,
}
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct NativeScreen {
    id: u32,
    bounds: NativeRect,
    visible: NativeRect,
}
#[repr(C)]
struct NativeMove {
    window: NativeWindow,
    from: NativeScreen,
    to: NativeScreen,
    target: NativeRect,
    display: u32,
    focused: bool,
}
impl From<NativeRect> for WindowRect {
    fn from(r: NativeRect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}
impl From<WindowRect> for NativeRect {
    fn from(r: WindowRect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}
impl From<NativeScreen> for Screen {
    fn from(s: NativeScreen) -> Self {
        Self {
            id: s.id,
            bounds: s.bounds.into(),
            visible: s.visible.into(),
        }
    }
}
impl From<Screen> for NativeScreen {
    fn from(s: Screen) -> Self {
        Self {
            id: s.id,
            bounds: s.bounds.into(),
            visible: s.visible.into(),
        }
    }
}
impl From<NativeWindow> for Window {
    fn from(w: NativeWindow) -> Self {
        Self {
            key: w.key,
            frame: w.frame.into(),
        }
    }
}
impl From<Window> for NativeWindow {
    fn from(w: Window) -> Self {
        Self {
            key: w.key,
            frame: w.frame.into(),
        }
    }
}

unsafe extern "C" {
    fn oink_shuttle_screens(display: u32, expected: NativeRect, out: *mut NativeScreen, capacity: usize) -> i32;
    fn oink_shuttle_scan(display: NativeRect, extension: bool, out: *mut NativeWindow, capacity: usize) -> usize;
    fn oink_shuttle_focus(allowed_pid: i32, window: *mut NativeWindow) -> i32;
    fn oink_shuttle_replacement(bytes: *const u8, length: usize, key: *mut WindowKey) -> i32;
    fn oink_shuttle_eligible(
        window: NativeWindow,
        from: NativeScreen,
        extension: NativeScreen,
        label: bool,
        text: *mut u8,
        capacity: usize,
    ) -> i32;
    #[cfg(test)]
    fn oink_shuttle_shrink_first(start: NativeRect, target: NativeRect, destination: NativeRect) -> bool;
    #[cfg(test)]
    fn oink_shuttle_resolve(
        extension: NativeScreen,
        from: NativeScreen,
        to: NativeScreen,
        screens: *const NativeScreen,
        n: i32,
        target: *const NativeRect,
        area: *mut NativeRect,
    ) -> bool;
    fn oink_shuttle_arrange(
        request: *const NativeMove,
        extension: NativeScreen,
        active: unsafe extern "C" fn(*const c_void) -> bool,
        context: *const c_void,
        actual: *mut NativeRect,
    ) -> i32;
    fn oink_shuttle_place(
        request: *const NativeMove,
        active: unsafe extern "C" fn(*const c_void) -> bool,
        context: *const c_void,
        actual: *mut NativeRect,
    ) -> i32;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> WindowRect {
        WindowRect { x, y, width, height }
    }

    fn desktop() -> Desktop {
        Desktop {
            extension: Screen {
                id: 3,
                bounds: rect(-1440., -200., 1440., 900.),
                visible: rect(-1440., -176., 1440., 876.),
            },
            mac: vec![
                Screen {
                    id: 1,
                    bounds: rect(0., 0., 1512., 982.),
                    visible: rect(57., 38., 1455., 944.),
                },
                Screen {
                    id: 2,
                    bounds: rect(0., -1080., 1920., 1080.),
                    visible: rect(0., -1056., 1920., 990.),
                },
            ],
        }
    }

    #[test]
    fn portrait_to_laptop_shrinks_before_crossing_but_growth_is_applied_at_destination() {
        let portrait = rect(1728., 24., 540., 1896.);
        let laptop = rect(0., 33., 1728., 1006.);
        let home = rect(32., 695., 480., 312.);
        let first = |a: WindowRect, b: WindowRect, size: WindowRect| {
            // SAFETY: pure native decision on three by-value rectangles.
            unsafe { oink_shuttle_shrink_first(a.into(), b.into(), size.into()) }
        };
        assert!(first(portrait, home, laptop));
        assert!(first(rect(0., 0., 1920., 700.), home, laptop));
        assert!(!first(home, portrait, rect(1728., 24., 1080., 1896.)));
        assert!(!first(portrait, rect(0., 33., 900., 500.), laptop));
        assert!(!first(rect(32., 50., 720., 600.), home, laptop));
    }

    #[test]
    fn focus_can_change_dock_insets_but_not_the_binding_or_target_safety() {
        let d = desktop();
        let extension = d.extension;
        let from = d.mac[0];
        let target = extension.tile(WindowTile::Left);
        let resolve = |source: Screen, dest: Screen, target: WindowRect| {
            let screens: [NativeScreen; 2] = [dest.into(), source.into()];
            let mut visible = NativeRect::default();
            // SAFETY: Both native records and the target remain valid for
            // this synchronous geometry check. No system display is read.
            let ok = unsafe {
                oink_shuttle_resolve(
                    extension.into(),
                    from.into(),
                    extension.into(),
                    screens.as_ptr(),
                    screens.len() as i32,
                    &target.into(),
                    &mut visible,
                )
            };
            ok.then(|| WindowRect::from(visible))
        };
        let mut before = from;
        before.visible.height -= 2.;
        assert_eq!(resolve(before, extension, target), Some(extension.visible));
        let mut smaller = extension;
        smaller.visible.height -= 2.;
        assert_eq!(
            resolve(from, smaller, target),
            None,
            "the old tile overlaps the new Dock"
        );
        assert_eq!(
            resolve(from, smaller, smaller.tile(WindowTile::Left)),
            Some(smaller.visible)
        );
        let mut moved = from;
        moved.bounds.x += 1.;
        assert_eq!(resolve(moved, extension, target), None);
        let mut replaced = extension;
        replaced.id += 1;
        assert_eq!(resolve(from, replaced, target), None);
        let mut changed = extension;
        changed.bounds.width += 1.;
        assert_eq!(resolve(from, changed, target), None);
    }

    #[test]
    fn tiles_use_points_not_retina_pixels_and_leave_the_menu_bar_alone() {
        let screen = desktop().extension;
        assert_eq!(screen.tile(WindowTile::Left), rect(-1440., -176., 720., 876.));
        assert_eq!(screen.tile(WindowTile::Right), rect(-720., -176., 720., 876.));
        assert_eq!(screen.tile(WindowTile::Fill), rect(-1440., -176., 1440., 876.));
    }

    #[test]
    fn odd_usable_width_after_a_side_dock_assigns_the_extra_point_to_the_right() {
        let screen = desktop().mac[0];
        assert_eq!(screen.tile(WindowTile::Left), rect(57., 38., 727., 944.));
        assert_eq!(screen.tile(WindowTile::Right), rect(784., 38., 728., 944.));
        assert_eq!(screen.tile(WindowTile::Fill), screen.visible);
    }

    #[test]
    fn only_explicit_placement_can_retile_or_move_between_physical_screens() {
        let d = desktop();
        let left = d.extension.tile(WindowTile::Left);
        let right = d.extension.tile(WindowTile::Right);
        let home = d.mac[0].visible;
        let above = d.mac[1].visible;
        for (from, to) in [(left, right), (home, above), (above, home), (home, home)] {
            assert_eq!(d.route(Placement::Transfer, from, to, false), Err(Error::Display));
            assert!(d.route(Placement::Arrange, from, to, false).is_ok());
        }
        assert!(d.route(Placement::Arrange, left, right, true).is_ok());
        assert!(d.route(Placement::Arrange, home, left, true).is_ok());
        assert_eq!(d.route(Placement::Arrange, left, home, true), Err(Error::Display));
        assert!(d.route(Placement::Transfer, home, left, true).is_ok());
        let partial = rect(-10., 20., 500., 400.);
        assert!(d.route(Placement::Transfer, right, partial, false).is_ok());
        assert_eq!(d.route(Placement::Arrange, right, partial, false), Err(Error::Display));
    }

    #[test]
    fn scene_targets_must_fit_the_entire_current_visible_area() {
        let d = desktop();
        let above = d.mac[1].visible;
        for target in [
            WindowRect { x: -1., ..above },
            WindowRect {
                y: above.y - 1.,
                ..above
            },
            WindowRect {
                width: above.width + 1.,
                ..above
            },
            WindowRect {
                height: above.height + 1.,
                ..above
            },
            WindowRect {
                width: -1.,
                x: 100.,
                ..above
            },
            WindowRect { height: 0., ..above },
            WindowRect { y: f64::NAN, ..above },
        ] {
            assert_eq!(
                d.route(Placement::Arrange, d.extension.visible, target, false),
                Err(Error::Display)
            );
        }
        // Center exactly on the common edge belongs to the screen to its right.
        assert_eq!(d.screen(rect(-100., 50., 200., 120.)), Some(d.mac[0]));
    }
}
