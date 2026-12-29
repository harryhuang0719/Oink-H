//! Blocking, Mac-local window operations. Nothing here opens an application,
//! brings a window forward, or addresses one by title. The native side checks
//! the session lease on this worker, never on the AppKit main thread.

use oink_foundation::window_share::WindowRect;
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
            Self::MoveFailed => "window_move_failed: the window did not settle on the other display",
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

    /// Only moves across the boundary of this one dedicated display. Returns
    /// the actual confirmed frame; accepted requests may be clamped by macOS.
    pub fn place<F: Fn() -> bool>(
        &self,
        window: Window,
        target: WindowRect,
        focused: bool,
        active: F,
    ) -> Result<WindowRect, Error> {
        let from = self.screen(window.frame).ok_or(Error::Display)?;
        let to = self.screen(target).ok_or(Error::Display)?;
        if (from.id == self.extension.id) == (to.id == self.extension.id) {
            return Err(Error::Display);
        }
        let request = NativeMove {
            window: window.into(),
            from: from.into(),
            to: to.into(),
            target: target.into(),
            display: self.extension.id,
            focused,
        };
        unsafe extern "C" fn current<F: Fn() -> bool>(context: *const c_void) -> bool {
            // SAFETY: place lends &active to this synchronous call only.
            let active = unsafe { &*context.cast::<F>() };
            std::panic::catch_unwind(AssertUnwindSafe(active)).unwrap_or(false)
        }
        let mut actual = NativeRect::default();
        // SAFETY: All arguments live through the call; neither the callback
        // nor its context is retained or dispatched to a different thread.
        check(unsafe { oink_shuttle_place(&request, current::<F>, std::ptr::from_ref(&active).cast(), &mut actual) })?;
        Ok(actual.into())
    }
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

/// Only for the isolated AppKit probe. A lost focus or a different PID may
/// abort the probe but cannot make it pick another window. No bulk cleanup.
#[cfg(feature = "test-support")]
pub fn shuttle_probe(
    display: u32,
    bounds: WindowRect,
    allowed_pid: i32,
) -> anyhow::Result<(WindowRect, WindowRect, WindowRect)> {
    use anyhow::{Context, ensure};
    ensure!(allowed_pid > 0, "missing test child");
    let desktop = Desktop::read(display, bounds).context("reading the test display")?;
    let window = focused_pid(allowed_pid).context("resolving the foreground test window")?;
    ensure!(window.key.pid == allowed_pid, "the test child lost focus");
    ensure!(
        desktop.mac.iter().any(|s| s.holds(window.frame)),
        "fixture not on a physical screen: {:?}, displays: {:?}",
        window.frame,
        desktop.mac
    );
    let sent = desktop
        .place(window, desktop.extension.centered(window.frame), true, || true)
        .context("sending the focused fixture to the extension")?;
    let returned = desktop
        .place(Window { frame: sent, ..window }, window.frame, false, || true)
        .context("returning the fixture from the extension")?;
    Ok((window.frame, sent, returned))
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
    fn oink_shuttle_place(
        request: *const NativeMove,
        active: unsafe extern "C" fn(*const c_void) -> bool,
        context: *const c_void,
        actual: *mut NativeRect,
    ) -> i32;
}
