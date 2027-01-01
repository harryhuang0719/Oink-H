//! The extended display behind one source session. It starts empty; people
//! drag any windows onto it and those come back to the main display when it closes.
//! Every method blocks on native display work; call them from blocking threads.
use super::{
    Node, lock,
    placement::{Dock, Placement},
};
use crate::config_module::DisplayDock;
use oink_foundation::{
    DeviceId, Point,
    window_share::{DisplayMode, WindowRect},
};
use oink_video::capture::VirtualDisplay;

pub(crate) struct ExtendedScreen {
    display: VirtualDisplay,
    // Field order matters: release the observer receipt after the native owner.
    dock: Option<Dock>,
    // Observe the final physical arrangement only after native teardown.
    _protection: Option<crate::screen_guard::Extension>,
    key: String,
    placement: Placement,
    // Remember the request separately from the effective rate: if macOS
    // falls back, the same ViewerSize must not cause repeated mode switches.
    requested: (DisplayMode, u32),
}

impl std::fmt::Debug for ExtendedScreen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExtendedScreen")
            .field("display", &self.display)
            .field("requested", &self.requested)
            .finish()
    }
}

/// A stable display serial per peer keeps the macOS display UUID, and with it
/// Oink's per-screen layout state, the same across sessions.
pub(crate) fn display_serial(peer: DeviceId) -> u32 {
    u32::from_le_bytes([peer.0[0], peer.0[1], peer.0[2], peer.0[3]]).max(1)
}

/// Only the display UUID supplied by CoreGraphics is a layout identity. The
/// per-peer serial is an input to display creation, never a screen key.
#[cfg(target_os = "macos")]
fn native_key(display_id: u32) -> Option<String> {
    oink_display::macos_display_key(display_id)
        .filter(|key| oink_foundation::window_share::valid_source_display_key(key))
}
#[cfg(not(target_os = "macos"))]
fn native_key(_: u32) -> Option<String> {
    None
}

pub(super) const IDENTITY_LOST: &str = "extended_display_identity_lost: the virtual display changed or disconnected";

fn initial_key(mut read: impl FnMut() -> Option<String>, mut wait: impl FnMut()) -> Option<String> {
    // CoreGraphics can enumerate a newly created display one or two callbacks
    // after its handle becomes available. Keep the retry on the blocking thread.
    for _ in 0..5 {
        if let Some(key) = read() {
            return Some(key);
        }
        wait();
    }
    read()
}

pub(super) const NOT_DEDICATED: &str = "extended_display_not_dedicated: the extended display is mirrored, overlaps another screen or could not be confirmed";

fn verify_identity(expected: &str, current: Option<String>, dedicated: impl FnOnce() -> bool) -> Result<(), String> {
    if current.as_deref() != Some(expected) {
        return Err(IDENTITY_LOST.into());
    }
    if !dedicated() {
        return Err(NOT_DEDICATED.into());
    }
    Ok(())
}

// A placement callback can race another display change after the owner
// confirmed its mode. Never pair a previous rectangle with the new pixels.
fn verify_bounds(bounds: WindowRect, mode: DisplayMode) -> Result<(), String> {
    if !bounds.valid() || bounds.width != f64::from(mode.points.0) || bounds.height != f64::from(mode.points.1) {
        return Err("extended_display_busy: the extended display changed while being positioned".into());
    }
    Ok(())
}

impl ExtendedScreen {
    /// Create at the selected mode, returning the placed rectangle and the
    /// usable panel clock. The sender still caps its cadence at `hz`.
    pub(crate) fn open(
        node: &Node,
        peer: DeviceId,
        mode: DisplayMode,
        hz: u32,
        dock: bool,
    ) -> Result<(Self, WindowRect, u32), String> {
        // Keep the default Quartz origin out of the shared layout until
        // the dedicated display has a collision-free position.
        let _observation = lock(&node.inner.profiles.native.observation_gate);
        let desktop = node
            .inner
            .display_backend
            .as_ref()
            .and_then(|backend| backend.native_configuration().ok());
        let protection = crate::screen_guard::before_extension(node);
        let (display, actual_hz) =
            VirtualDisplay::create_with_refresh(display_serial(peer), mode.points, mode.density, hz)
                .map_err(|e| e.to_string())?;
        let mut screen = Self {
            placement: Placement::default(),
            dock: None,
            _protection: protection,
            key: initial_key(
                || native_key(display.id()),
                || std::thread::sleep(std::time::Duration::from_millis(40)),
            )
            .ok_or(IDENTITY_LOST)?,
            display,
            requested: (mode, hz),
        };
        if dock
            && let Some(desktop) = desktop.as_ref()
            && !desktop.displays.iter().any(|d| d.key == screen.key)
            && let Some(receipt) = DisplayDock::candidate(node, peer, &screen.key)
            && let Some(bounds) = screen.align(node, desktop, &receipt)?
        {
            verify_bounds(bounds, mode)?;
            // Register last, while the observer is still excluded. No failure
            // path may drop an armed receipt under this same gate.
            screen.dock = Some(Dock::register(node, receipt)?);
            return Ok((screen, bounds, actual_hz));
        }
        let bounds = screen.place(node, desktop.as_ref(), None)?;
        verify_bounds(bounds, mode)?;
        Ok((screen, bounds, actual_hz))
    }

    pub(super) fn bounds(&self) -> Result<WindowRect, String> {
        self.display
            .bounds()
            .ok_or_else(|| "The extended display has no position".to_string())
    }

    fn align(
        &self,
        node: &Node,
        desktop: &oink_display::arrangement::NativeConfiguration,
        receipt: &DisplayDock,
    ) -> Result<Option<WindowRect>, String> {
        self.verify_binding()?;
        let Some(expected) = receipt.position(node, desktop, self.bounds()?)? else {
            return Ok(None);
        };
        self.verify_binding()?;
        let bounds = self.bounds()?;
        if Point::new(bounds.x, bounds.y) != expected {
            return Err(NOT_DEDICATED.into());
        }
        Ok(Some(bounds))
    }

    pub(super) fn docked_to(&self) -> Option<&str> {
        self.dock.as_ref().map(|dock| dock.receipt.target.display.as_str())
    }

    fn place(
        &mut self,
        node: &Node,
        desktop: Option<&oink_display::arrangement::NativeConfiguration>,
        before: Option<WindowRect>,
    ) -> Result<WindowRect, String> {
        self.verify_binding()?;
        let current = self.bounds()?;
        self.placement.arrange(node, &self.key, desktop, before, current);
        self.verify_binding()?;
        // Never feed predicted coordinates to the video or input paths.
        self.bounds()
    }

    pub(crate) fn display_id(&self) -> u32 {
        self.display.id()
    }

    pub(super) fn source_display_key(&self) -> &str {
        &self.key
    }

    pub(super) fn verify_binding(&self) -> Result<(), String> {
        let id = self.display_id();
        verify_identity(&self.key, native_key(id), || {
            oink_video::capture::is_extended_display(id)
        })
    }

    pub(crate) fn matches(&self, mode: DisplayMode, hz: u32) -> bool {
        self.requested == (mode, hz)
    }

    pub(crate) fn resize(
        &mut self,
        node: &Node,
        mode: DisplayMode,
        hz: u32,
        active: impl FnOnce() -> bool,
    ) -> Result<(WindowRect, u32), String> {
        self.verify_binding()?;
        let before = self.bounds()?;
        if let Some(dock) = &self.dock {
            use crate::config_module::DockStatus;
            let config = node.link_config().map_err(|_| NOT_DEDICATED)?;
            match config.display_dock_status(dock.receipt.target.device, &self.key, &dock.receipt.target.display) {
                DockStatus::Current => {}
                DockStatus::Waiting => return Err(super::request::INTERRUPTED.into()),
                DockStatus::Revoked => return Err(NOT_DEDICATED.into()),
            }
        }
        let desktop = node
            .inner
            .display_backend
            .as_ref()
            .and_then(|backend| backend.native_configuration().ok());
        let actual = self
            .display
            .resize_with_refresh(mode.points, mode.density, hz)
            .map_err(|e| e.to_string())?;
        let rect = if !active() {
            self.verify_binding()?;
            self.bounds()?
        } else if let Some(dock) = &self.dock {
            self.align(node, desktop.as_ref().ok_or(NOT_DEDICATED)?, &dock.receipt)?
                .ok_or(NOT_DEDICATED)?
        } else {
            self.place(node, desktop.as_ref(), Some(before))?
        };
        verify_bounds(rect, mode)?;
        self.requested = (mode, hz);
        Ok((rect, actual))
    }
}

impl Drop for ExtendedScreen {
    /// Brings the windows on the display back to the main display first, so
    /// they do not land wherever macOS puts a removed display's windows, then
    /// removes the display.
    fn drop(&mut self) {
        // Never move windows from a replacement display. The native return
        // plan rechecks dedication again for each process.
        if self.verify_binding().is_ok() {
            let returned = self.display.return_windows();
            tracing::info!(
                moved = returned.moved,
                left = returned.left,
                outcome = ?returned.outcome,
                "returned windows from the extended display"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delayed_uuid_is_retried_but_missing_identity_never_invents_a_key() {
        let mut attempts = [None, None, Some("uuid".into())].into_iter();
        let mut waits = 0;
        assert_eq!(
            initial_key(|| attempts.next().unwrap(), || waits += 1).as_deref(),
            Some("uuid")
        );
        assert_eq!(waits, 2);
        waits = 0;
        assert_eq!(initial_key(|| None, || waits += 1), None);
        assert_eq!(waits, 5);
        assert!(verify_identity("current", Some("current".into()), || true).is_ok());
        assert_eq!(verify_identity("current", None, || true), Err(IDENTITY_LOST.into()));
        assert_eq!(
            verify_identity("current", Some("replacement".into()), || true),
            Err(IDENTITY_LOST.into())
        );
        assert_eq!(
            verify_identity("current", Some("current".into()), || false),
            Err(NOT_DEDICATED.into())
        );
    }

    #[test]
    fn placement_requires_current_points_not_the_backing_or_previous_rectangle() {
        let mode = DisplayMode {
            points: (1440, 900),
            density: 2,
            pixels: (2880, 1800),
        };
        let placed = WindowRect {
            x: -1440.,
            y: 0.,
            width: 1440.,
            height: 900.,
        };
        assert!(verify_bounds(placed, mode).is_ok());
        for (width, height) in [(1920., 1200.), (2880., 1800.), (1440., 833.)] {
            assert!(
                verify_bounds(
                    WindowRect {
                        width,
                        height,
                        ..placed
                    },
                    mode
                )
                .is_err()
            );
        }
    }

    #[test]
    fn display_serial_is_stable_per_peer_and_never_zero() {
        let peer = DeviceId([7; 32]);
        assert_eq!(display_serial(peer), display_serial(peer));
        assert_ne!(display_serial(peer), display_serial(DeviceId([8; 32])));
        assert_eq!(display_serial(DeviceId([0; 32])), 1);
    }
}
