//! macOS extended-display capture. Call blocking entry points away from the UI thread.
//! The host must initialize AppKit on its main thread first; Oink's macOS backend
//! already owns that application/run-loop lifetime.
//!
//! The native owner serializes capture/encoder work and disables callbacks before
//! it stops. Callback closures must enqueue work and must not destroy their own
//! capture session from inside the callback.

use anyhow::{Result, bail};
use oink_foundation::window_share::{WindowGeometry, WindowInfo, WindowRect};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

/// One complete Annex-B H.264 access unit, including parameter sets on each IDR.
#[derive(Clone, Debug)]
pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub duration: Duration,
    pub timestamp: Instant,
    /// Fresh WindowServer display time, bounded by the first SCK callback,
    /// in raw uptime microseconds modulo 2³². Retained and untimed pictures have none.
    pub captured_us: Option<u32>,
    pub geometry: WindowGeometry,
}

/// Cumulative capture and encoder counts, plus the current profile and rate target.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureCounters {
    /// New screen pictures accepted from ScreenCaptureKit.
    pub screen_frames: u64,
    /// Pictures handed to the encoder, including idle repeats.
    pub submitted: u64,
    /// Idle repeats of an unchanged picture.
    pub repeated: u64,
    /// Encoded frames delivered to the sender.
    pub encoded: u64,
    /// Frames the encoder dropped or failed.
    pub encoder_dropped: u64,
    /// New pictures that waited because the encoder had two frames in flight.
    pub encoder_busy: u64,
    /// `level_idc` of the latest encoded SPS, 0 before the first keyframe.
    pub sps_level: u64,
    /// Average bitrate accepted by the current encoder, 0 when it is absent.
    pub target_bps: u64,
    /// Current encoder cadence, independent of the source's display refresh.
    pub target_fps: u64,
    /// Cumulative submission-to-callback time for frames counted in `encoded`.
    pub encode_time_us: u64,
    /// Verified virtual display frequency, zero if unavailable.
    pub panel_hz: u64,
    /// Positive new-picture intervals up to 125 ms and their total duration.
    pub intervals: u64,
    pub interval_us: u64,
    pub gaps_over_25ms: u64,
    /// Observations where the callback did not precede the reported scanout.
    pub callback_samples: u64,
    pub callback_us: u64,
}

pub type FrameCallback = Arc<dyn Fn(EncodedFrame) + Send + Sync>;
pub type ErrorCallback = Arc<dyn Fn(String) + Send + Sync>;

#[cfg(any(target_os = "macos", test))]
fn normalized_cursor(rect: WindowRect, x: f64, y: f64) -> Option<(u16, u16)> {
    let x = (x - rect.x) / rect.width;
    let y = (y - rect.y) / rect.height;
    let unit = 0.0..1.0;
    if !unit.contains(&x) || !unit.contains(&y) {
        return None;
    }
    let quantize = |value: f64| (value * f64::from(u16::MAX)).round() as u16;
    Some((quantize(x), quantize(y)))
}

#[cfg(any(target_os = "macos", test))]
const MAX_ACCESS_UNIT: usize = 8 * 1024 * 1024;

/// Convert a complete AVCC access unit without assuming aligned four-byte NAL lengths.
/// Parameter sets are already Annex-B, copied from the sample's format description.
#[cfg(any(target_os = "macos", test))]
fn annex_b(avcc: &[u8], length_bytes: usize, parameters: &[u8]) -> Result<Vec<u8>> {
    if !matches!(length_bytes, 1 | 2 | 4) || avcc.is_empty() || avcc.len() > MAX_ACCESS_UNIT || parameters.len() > 65536
    {
        bail!("invalid H.264 access unit");
    }
    let mut result = Vec::with_capacity(avcc.len().saturating_add(parameters.len()).saturating_add(64));
    result.extend_from_slice(parameters);
    let mut cursor = 0usize;
    while cursor < avcc.len() {
        let header_end = cursor
            .checked_add(length_bytes)
            .filter(|end| *end <= avcc.len())
            .ok_or_else(|| anyhow::anyhow!("truncated H.264 NAL length"))?;
        let length = avcc[cursor..header_end]
            .iter()
            .fold(0usize, |n, byte| (n << 8) | usize::from(*byte));
        let end = header_end
            .checked_add(length)
            .filter(|end| *end <= avcc.len())
            .ok_or_else(|| anyhow::anyhow!("truncated H.264 NAL payload"))?;
        if length == 0 || result.len().saturating_add(length).saturating_add(4) > MAX_ACCESS_UNIT {
            bail!("invalid H.264 NAL size");
        }
        result.extend_from_slice(&[0, 0, 0, 1]);
        result.extend_from_slice(&avcc[header_end..end]);
        cursor = end;
    }
    Ok(result)
}

#[cfg(target_os = "macos")]
mod platform {
    use super::*;
    use crate::cursor::{CursorBitmap, CursorSample, MAX_BITMAP_SIDE};
    mod holder;
    pub use holder::run_display_owner;
    use std::{
        ffi::{CStr, c_char, c_void},
        ptr::NonNull,
        sync::Mutex,
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NativeGeometry {
        revision: u64,
        x: f64,
        y: f64,
        width_points: f64,
        height_points: f64,
        width: u32,
        height: u32,
    }

    type NativeFrameCallback =
        unsafe extern "C" fn(*mut c_void, *const u8, usize, u32, *const u8, usize, u64, u64, u64, NativeGeometry, u32);
    type NativeErrorCallback = unsafe extern "C" fn(*mut c_void, *const c_char);

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct NativeRect {
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    }

    unsafe extern "C" {
        fn oink_video_windows(error: *mut *mut c_char) -> *mut c_char;
        fn oink_window_move_to_display(
            window: u32,
            expected_pid: i32,
            x: f64,
            y: f64,
            width: f64,
            height: f64,
            error: *mut *mut c_char,
        ) -> *mut c_char;
        fn oink_window_restore(window: u32, expected_pid: i32, x: f64, y: f64, width: f64, height: f64) -> bool;
        fn oink_vdisplay_alloc(
            serial: u32,
            width: u32,
            height: u32,
            display_id: *mut u32,
            error: *mut *mut c_char,
        ) -> *mut c_void;
        fn oink_vdisplay_set_mode(
            handle: *mut c_void,
            width: u32,
            height: u32,
            density: u32,
            refresh_hz: u32,
            error: *mut *mut c_char,
        ) -> i32;
        fn oink_vdisplay_source_hz(fps: u32) -> u32;
        fn oink_vdisplay_bounds(display: u32) -> NativeRect;
        fn oink_vdisplay_host_mode(display: u32, width: u32, height: u32, density: u32, hz: u32, refresh: bool) -> i32;
        fn oink_vdisplay_keeps_awake(handle: *mut c_void) -> bool;
        fn oink_vdisplay_destroy(handle: *mut c_void);
        fn oink_vdisplay_is_dedicated(display: u32) -> bool;
        fn oink_vdisplay_return_windows(display: u32, moved: *mut u32, left: *mut u32) -> i32;
        fn oink_video_start_display(
            display: u32,
            geometry: NativeGeometry,
            initial_fps: u32,
            context: *mut c_void,
            frame: NativeFrameCallback,
            error_callback: NativeErrorCallback,
            error: *mut *mut c_char,
        ) -> *mut c_void;
        fn oink_video_confirmed_bounds(handle: *mut c_void) -> NativeRect;
        fn oink_video_resize(handle: *mut c_void, geometry: NativeGeometry) -> bool;
        fn oink_video_set_frame_rate(handle: *mut c_void, fps: u32) -> bool;
        fn oink_video_bitrate(width: u32, height: u32, percent: u32, fps: u32) -> i64;
        fn oink_video_set_bitrate_percent(handle: *mut c_void, percent: u32, rejected: extern "C" fn(u32, i32))
        -> bool;
        fn oink_video_set_embedded_cursor(handle: *mut c_void, embedded: bool, error: *mut *mut c_char) -> bool;
        fn oink_video_cursor_position(display: u32, geometry: NativeGeometry, x: *mut f64, y: *mut f64) -> i32;
        fn oink_video_cursor_available() -> bool;
        fn oink_video_cursor_bitmap(
            scale: f64,
            pixels: *mut u8,
            capacity: usize,
            width: *mut u16,
            height: *mut u16,
            hot_x: *mut u16,
            hot_y: *mut u16,
        ) -> bool;
        fn oink_video_keyframe(handle: *mut c_void);
        fn oink_video_viewer_visible(handle: *mut c_void, visible: bool);
        fn oink_video_counters(handle: *mut c_void, out: *mut CaptureCounters);
        fn oink_video_stop(handle: *mut c_void);
        fn oink_video_free(value: *mut c_char);
    }

    fn native_geometry(geometry: WindowGeometry) -> NativeGeometry {
        NativeGeometry {
            revision: geometry.revision,
            x: geometry.rect.x,
            y: geometry.rect.y,
            width_points: geometry.rect.width,
            height_points: geometry.rect.height,
            width: geometry.width,
            height: geometry.height,
        }
    }

    struct CallbackContext {
        on_frame: FrameCallback,
        on_error: ErrorCallback,
        clock: Mutex<Option<(u64, Instant, u64)>>,
    }

    /// The native object serializes capture and configuration independently so
    /// a blocking configuration change cannot hold up the capture queue.
    pub struct CaptureSession {
        native: NonNull<c_void>,
        context: Box<CallbackContext>,
    }
    impl std::fmt::Debug for CaptureSession {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("CaptureSession").finish_non_exhaustive()
        }
    }
    // SAFETY: Native stop synchronously revokes/waits for callbacks and drains
    // capture work. All other mutable native state belongs to its serial queue.
    unsafe impl Send for CaptureSession {}
    // SAFETY: Shared mutations use native queues or atomics. Drop requires
    // exclusive Rust ownership, so it cannot race a safe shared method call.
    unsafe impl Sync for CaptureSession {}

    impl CaptureSession {
        /// Current dedicated display rectangle, absent during reconfiguration.
        pub(crate) fn confirmed_bounds(&self) -> Option<WindowRect> {
            // SAFETY: self owns the native capture. The accessor only reads
            // its atomics and copies a rectangle by value.
            let r = unsafe { oink_video_confirmed_bounds(self.native.as_ptr()) };
            let rect = WindowRect {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
            };
            rect.valid().then_some(rect)
        }

        pub(crate) fn set_viewer_visible(&self, visible: bool) {
            // SAFETY: The handle is live and the serial capture queue retains
            // the native owner until this transition has been consumed.
            unsafe { oink_video_viewer_visible(self.native.as_ptr(), visible) };
        }
        pub fn request_keyframe(&self) {
            // SAFETY: The native owner remains alive for the lifetime of self.
            unsafe { oink_video_keyframe(self.native.as_ptr()) };
        }
        pub fn counters(&self) -> CaptureCounters {
            let mut counters = CaptureCounters::default();
            // SAFETY: The native owner is alive; the out-pointer is a valid repr(C) value.
            unsafe { oink_video_counters(self.native.as_ptr(), &mut counters) };
            counters
        }
        /// Queue a cadence change without reconfiguring the virtual display.
        /// The capture queue applies it in order with geometry changes.
        pub fn set_frame_rate(&self, fps: u32) -> Result<()> {
            if !(30..=240).contains(&fps) {
                bail!("video frame rate must be between 30 and 240 fps");
            }
            // SAFETY: self keeps the capture alive. Only the integer rate is queued.
            if !unsafe { oink_video_set_frame_rate(self.native.as_ptr(), fps) } {
                bail!("display capture could not schedule a frame rate change");
            }
            Ok(())
        }
        /// Queue an in-place rate change relative to the full desktop bitrate.
        /// The encoder's last accepted rate is available in `counters().target_bps`.
        pub fn set_bitrate_percent(&self, percent: u32) -> Result<()> {
            if !(50..=100).contains(&percent) {
                bail!("video bitrate must be between 50 and 100 percent");
            }
            extern "C" fn rejected(percent: u32, status: i32) {
                let _ = std::panic::catch_unwind(|| {
                    tracing::warn!(percent, status, "VideoToolbox rejected a live bitrate change");
                });
            }
            // SAFETY: The capture is alive and the callback is a static function
            // with no borrowed state. Stop drains pending capture work.
            if !unsafe { oink_video_set_bitrate_percent(self.native.as_ptr(), percent, rejected) } {
                bail!("display capture could not schedule a bitrate change");
            }
            Ok(())
        }
        /// Applies a new display rectangle and/or encoded size. Frames of the new
        /// geometry start with a keyframe; earlier-size frames are discarded natively.
        pub fn resize(&self, geometry: WindowGeometry) -> Result<()> {
            if !geometry.valid() || !geometry.width.is_multiple_of(2) || !geometry.height.is_multiple_of(2) {
                bail!("invalid display capture geometry");
            }
            // SAFETY: The native owner remains alive for the lifetime of self; the
            // change is queued onto its private serial queue.
            if !unsafe { oink_video_resize(self.native.as_ptr(), native_geometry(geometry)) } {
                bail!("display capture rejected its new geometry");
            }
            Ok(())
        }
        /// Blocking, off the main thread: wait for ScreenCaptureKit to apply
        /// the agreed cursor mode. A configuration failure ends the capture.
        pub(crate) fn set_embedded_cursor(&self, embedded: bool) -> Result<()> {
            let mut error = std::ptr::null_mut();
            // SAFETY: The live handle accepts updates on its configuration
            // queue. The error pointer remains valid for the whole call.
            let ok = unsafe { oink_video_set_embedded_cursor(self.native.as_ptr(), embedded, &mut error) };
            // SAFETY: A native error string transfers ownership to the caller.
            let problem = unsafe { take_string(error) };
            if !ok {
                bail!(problem.unwrap_or_else(|| "display capture rejected its cursor mode".into()));
            }
            Ok(())
        }
    }
    impl Drop for CaptureSession {
        fn drop(&mut self) {
            // SAFETY: This unique owner consumes the native retained handle.
            // stop returns only after callback pointers have been revoked and
            // previously running callbacks and encoder work have completed.
            unsafe { oink_video_stop(self.native.as_ptr()) };
            // Keep the box visibly live until the native barrier has completed.
            let _ = &self.context;
        }
    }

    unsafe fn take_string(value: *mut c_char) -> Option<String> {
        if value.is_null() {
            return None;
        }
        // SAFETY: Every non-null native string is a strdup-owned NUL-terminated
        // allocation and is freed exactly once through the matching allocator.
        let text = unsafe { CStr::from_ptr(value) }.to_string_lossy().into_owned();
        // SAFETY: Ownership of value was transferred by the native call.
        unsafe { oink_video_free(value) };
        Some(text)
    }

    const CURSOR_BYTES: usize = MAX_BITMAP_SIDE as usize * MAX_BITMAP_SIDE as usize * 4;
    const SHAPE_INTERVAL: Duration = Duration::from_millis(32);

    /// Position is sampled each time the caller requests it. The window-server
    /// bitmap query runs at a lower rate and keeps the same allocation until a
    /// dimension, hot spot or pixel changes.
    pub(crate) struct CursorSampler {
        display: u32,
        ready: bool,
        scratch: Box<[u8; CURSOR_BYTES]>,
        shape: Option<Arc<CursorBitmap>>,
        shape_visible: bool,
        refreshed: Option<(Instant, f64)>,
    }

    impl CursorSampler {
        pub(crate) fn new(display: u32) -> Self {
            Self {
                display,
                ready: false,
                scratch: Box::new([0; CURSOR_BYTES]),
                shape: None,
                shape_visible: false,
                refreshed: None,
            }
        }

        pub(crate) fn sample(&mut self, geometry: WindowGeometry) -> Option<CursorSample> {
            if self.display == 0 || !geometry.valid() {
                return None;
            }
            if !self.ready {
                // SAFETY: Read-only system capability query, without out-pointers.
                self.ready = unsafe { oink_video_cursor_available() };
                if !self.ready {
                    return None;
                }
            }
            let Some((mut x, mut y)) = self.position(geometry)? else {
                self.refreshed = None;
                return Some(CursorSample::Hidden);
            };
            let scale = (f64::from(geometry.width) / geometry.rect.width)
                .min(f64::from(geometry.height) / geometry.rect.height);
            let now = Instant::now();
            if self.refreshed.is_none_or(|(when, previous)| {
                previous.to_bits() != scale.to_bits() || now.duration_since(when) >= SHAPE_INTERVAL
            }) {
                self.refresh_shape(scale)?;
                // The system cursor can change apps while the bitmap is being
                // copied. Never publish a sample after leaving the shared screen.
                if let Some(current) = self.position(geometry)? {
                    (x, y) = current;
                } else {
                    self.refreshed = None;
                    return Some(CursorSample::Hidden);
                }
                self.refreshed = Some((now, scale));
            }
            if !self.shape_visible {
                return Some(CursorSample::Hidden);
            }
            let bitmap = Arc::clone(self.shape.as_ref()?);
            Some(CursorSample::Visible { x, y, bitmap })
        }

        fn position(&self, geometry: WindowGeometry) -> Option<Option<(u16, u16)>> {
            let (mut x, mut y) = (0.0, 0.0);
            // SAFETY: The position query only reads a display ID and geometry;
            // both out-pointers point to writable f64 values.
            match unsafe { oink_video_cursor_position(self.display, native_geometry(geometry), &mut x, &mut y) } {
                0 => Some(None),
                1 => Some(normalized_cursor(geometry.rect, x, y)),
                _ => None,
            }
        }

        fn refresh_shape(&mut self, scale: f64) -> Option<()> {
            let (mut width, mut height, mut hot_x, mut hot_y) = (0, 0, 0, 0);
            // SAFETY: The native rasterizer receives the size of the bounded
            // scratch allocation and four valid u16 out-pointers.
            let ok = unsafe {
                oink_video_cursor_bitmap(
                    scale,
                    self.scratch.as_mut_ptr(),
                    self.scratch.len(),
                    &mut width,
                    &mut height,
                    &mut hot_x,
                    &mut hot_y,
                )
            };
            if !ok
                || !(1..=MAX_BITMAP_SIDE).contains(&width)
                || !(1..=MAX_BITMAP_SIDE).contains(&height)
                || hot_x >= width
                || hot_y >= height
            {
                return None;
            }
            let pixels = &self.scratch[..usize::from(width) * usize::from(height) * 4];
            if self.shape.as_ref().is_none_or(|old| {
                old.width != width
                    || old.height != height
                    || old.hot_x != hot_x
                    || old.hot_y != hot_y
                    || old.bgra.as_ref() != pixels
            }) {
                self.shape_visible = pixels.as_chunks::<4>().0.iter().any(|pixel| pixel[3] != 0);
                self.shape = Some(Arc::new(CursorBitmap {
                    width,
                    height,
                    hot_x,
                    hot_y,
                    bgra: Arc::from(pixels),
                }));
            }
            Some(())
        }
    }

    pub fn windows() -> Result<Vec<WindowInfo>> {
        let mut error = std::ptr::null_mut();
        // SAFETY: Both result pointers are owned native C strings.
        let result = unsafe { oink_video_windows(&mut error) };
        // SAFETY: Matching ownership contract described above.
        let problem = unsafe { take_string(error) };
        // SAFETY: Matching ownership contract described above.
        let json = unsafe { take_string(result) };
        let json =
            json.ok_or_else(|| anyhow::anyhow!(problem.unwrap_or_else(|| "window enumeration failed".into())))?;
        let windows: Vec<WindowInfo> = serde_json::from_str(&json)?;
        if windows.len() > 256 || windows.iter().any(|window| !window.valid()) {
            bail!("window enumeration returned invalid metadata");
        }
        Ok(windows)
    }

    /// Moves `window` onto `display` (global points) and activates it there.
    /// Returns the window's previous frame for [`restore_window`].
    pub fn move_window_to_display(window: &WindowInfo, display: WindowRect) -> Result<WindowRect> {
        if !window.valid() || !display.valid() {
            bail!("invalid window or display");
        }
        let mut error = std::ptr::null_mut();
        // SAFETY: This native operation returns owned C strings.
        let result = unsafe {
            oink_window_move_to_display(
                window.id,
                window.pid,
                display.x,
                display.y,
                display.width,
                display.height,
                &mut error,
            )
        };
        // SAFETY: Consume each allocation exactly once.
        let problem = unsafe { take_string(error) };
        // SAFETY: Consume each allocation exactly once.
        let json = unsafe { take_string(result) };
        let json =
            json.ok_or_else(|| anyhow::anyhow!(problem.unwrap_or_else(|| "the window could not be moved".into())))?;
        let rect: WindowRect = serde_json::from_str(&json)?;
        if !rect.valid() {
            bail!("the moved window reported an invalid frame");
        }
        Ok(rect)
    }

    /// Best effort: the window may have been closed during the share.
    pub fn restore_window(window: &WindowInfo, frame: WindowRect) -> bool {
        // SAFETY: Plain values only; the native side validates both.
        window.valid()
            && frame.valid()
            && unsafe { oink_window_restore(window.id, window.pid, frame.x, frame.y, frame.width, frame.height) }
    }

    /// One extended display on this Mac. Dropping it removes the display, and
    /// macOS moves any windows still on it to another display.
    pub struct VirtualDisplay {
        owner: Mutex<holder::Owner>,
        id: u32,
    }
    impl std::fmt::Debug for VirtualDisplay {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("VirtualDisplay")
                .field("id", &self.id)
                .finish_non_exhaustive()
        }
    }
    impl VirtualDisplay {
        /// Create a 1× display at the default video rate.
        pub fn create(serial: u32, points: (u32, u32)) -> Result<Self> {
            Self::create_with_refresh(serial, points, 1, oink_foundation::window_share::DEFAULT_VIDEO_FPS)
                .map(|(display, _)| display)
        }

        /// Blocking: apply the requested mode as the very first settings.
        /// Return the verified panel clock (the legacy 30 fps ceiling when
        /// unknown), not a new target for the sender.
        pub fn create_with_refresh(serial: u32, points: (u32, u32), density: u32, hz: u32) -> Result<(Self, u32)> {
            let requested = holder::Mode { points, density, hz };
            let (owner, id, actual) = holder::Owner::create(serial, requested)?;
            let display = Self {
                owner: Mutex::new(owner),
                id,
            };
            let clock = display.wait_for_mode(requested, actual)?;
            Ok((display, clock))
        }

        fn host_mode(&self, mode: holder::Mode, publish: bool) -> i32 {
            // SAFETY: Plain values only. Quartz verifies dedication, logical
            // dimensions, backing pixels and clock in the same main-loop turn.
            unsafe { oink_vdisplay_host_mode(self.id, mode.points.0, mode.points.1, mode.density, mode.hz, publish) }
        }

        /// Read-only check for the hardware probe, which requires an exact
        /// match even when a fallback would be usable in production.
        #[cfg(feature = "test-support")]
        pub fn has_mode(&self, points: (u32, u32), density: u32, hz: u32) -> bool {
            hz > 0 && u32::try_from(self.host_mode(holder::Mode { points, density, hz }, false)) == Ok(hz)
        }

        fn wait_for_mode(&self, requested: holder::Mode, actual: holder::Mode) -> Result<u32> {
            let deadline = Instant::now() + Duration::from_secs(1);
            let mut publish = true;
            loop {
                let bounds = self.bounds();
                if bounds.is_some() {
                    if let Ok(clock) = u32::try_from(self.host_mode(actual, publish)) {
                        tracing::info!(
                            display = self.id,
                            requested_hz = requested.hz,
                            actual_hz = clock,
                            requested_density = requested.density,
                            actual_density = actual.density,
                            backing_width = actual.points.0 * actual.density,
                            backing_height = actual.points.1 * actual.density,
                            "extended display mode verified"
                        );
                        // Quartz permits a standard 60 Hz panel with an unknown
                        // clock. Keep it usable, but never promote the stream to
                        // 60 fps without observing that rate.
                        return Ok(if clock == 0 {
                            oink_foundation::window_share::DEFAULT_VIDEO_FPS
                        } else {
                            clock
                        });
                    }
                    publish = false;
                }
                if Instant::now() >= deadline {
                    bail!("extended_display_busy: the host did not observe {actual:?}, last bounds: {bounds:?}");
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        pub fn id(&self) -> u32 {
            self.id
        }
        /// Blocking: changes the display's size at one backing pixel per point.
        pub fn resize(&self, points: (u32, u32)) -> Result<()> {
            self.resize_with_density(points, 1)
        }
        /// Request a 1× or 2× backing store. When HiDPI is unavailable, the
        /// display keeps its logical size and the verified fallback is logged.
        pub fn resize_with_density(&self, points: (u32, u32), density: u32) -> Result<()> {
            self.resize_with_refresh(points, density, oink_foundation::window_share::DEFAULT_VIDEO_FPS)
                .map(|_| ())
        }
        /// Apply a display mode and return its verified integer refresh rate
        /// or the legacy 30 fps ceiling if Quartz reports no clock.
        /// The virtual clock can exceed the requested stream rate. The sender
        /// must use the lower of the requested rate and the verified clock.
        pub fn resize_with_refresh(&self, points: (u32, u32), density: u32, hz: u32) -> Result<u32> {
            let requested = holder::Mode { points, density, hz };
            let mut owner = self.owner.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let actual = owner.resize(requested)?;
            self.wait_for_mode(requested, actual)
        }
        /// The display's current global rectangle in points.
        pub fn bounds(&self) -> Option<WindowRect> {
            // SAFETY: This only queries the host's view of a numeric display ID.
            let r = unsafe { oink_vdisplay_bounds(self.id) };
            let rect = WindowRect {
                x: r.x,
                y: r.y,
                width: r.width,
                height: r.height,
            };
            rect.valid().then_some(rect)
        }
        /// Blocking, off the main thread, a few seconds at most: moves the
        /// ordinary windows on this display to the main display, keeping their
        /// offset from its top-left corner where they fit. Each window's current
        /// frame is checked again first, and nothing moves unless the display is
        /// still a dedicated extended display. Windows left behind are relocated
        /// by macOS when the display goes.
        pub fn return_windows(&self) -> ReturnedWindows {
            let (mut moved, mut left) = (0, 0);
            // SAFETY: The native side checks the ID and dedication again; both outputs are writable.
            let outcome = unsafe { oink_vdisplay_return_windows(self.id, &mut moved, &mut left) };
            ReturnedWindows {
                moved,
                left,
                outcome: ReturnOutcome::from_native(outcome),
            }
        }
    }
    /// True only for Oink's own extended display while it is dedicated: not
    /// mirrored and not overlapping another screen. Unknown counts as false.
    pub fn is_extended_display(display: u32) -> bool {
        // SAFETY: A plain display id; the native side only reads display facts.
        unsafe { oink_vdisplay_is_dedicated(display) }
    }

    /// Captures and encodes one whole display at `geometry.width × geometry.height`.
    /// `initial_fps` is the viewer's target limited to the verified panel rate.
    pub fn start_display(
        display: u32,
        geometry: WindowGeometry,
        initial_fps: u32,
        on_frame: FrameCallback,
        on_error: ErrorCallback,
    ) -> Result<CaptureSession> {
        if display == 0
            || !geometry.valid()
            || !geometry.width.is_multiple_of(2)
            || !geometry.height.is_multiple_of(2)
            || !(30..=240).contains(&initial_fps)
        {
            bail!("invalid display capture request");
        }
        let mut context = Box::new(CallbackContext {
            on_frame,
            on_error,
            clock: Mutex::new(None),
        });
        let mut error = std::ptr::null_mut();
        // SAFETY: The boxed callback context has a stable address. Native startup
        // failure stops/revokes callbacks before returning, and success transfers
        // their lifetime to CaptureSession::drop.
        let raw = unsafe {
            oink_video_start_display(
                display,
                native_geometry(geometry),
                initial_fps,
                (&mut *context as *mut CallbackContext).cast(),
                frame_callback,
                error_callback,
                &mut error,
            )
        };
        // SAFETY: Consume the optional owned native error string exactly once.
        let problem = unsafe { take_string(error) };
        let native = NonNull::new(raw)
            .ok_or_else(|| anyhow::anyhow!(problem.unwrap_or_else(|| "display capture failed".into())))?;
        Ok(CaptureSession { native, context })
    }

    unsafe extern "C" fn error_callback(context: *mut c_void, message: *const c_char) {
        if context.is_null() || message.is_null() {
            return;
        }
        // SAFETY: Native serializes callback access against stop; both pointers
        // remain live for the duration of this call.
        let state = unsafe { &*context.cast::<CallbackContext>() };
        // SAFETY: Native emits a NUL-terminated NSString UTF8String in scope.
        let message = unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (state.on_error)(message)));
    }

    unsafe extern "C" fn frame_callback(
        context: *mut c_void,
        data: *const u8,
        length: usize,
        nal_length: u32,
        parameters: *const u8,
        parameter_length: usize,
        pts_us: u64,
        duration_us: u64,
        captured_us: u64,
        native: NativeGeometry,
        target_fps: u32,
    ) {
        if context.is_null()
            || data.is_null()
            || length == 0
            || length > MAX_ACCESS_UNIT
            || parameter_length > 65536
            || (parameter_length > 0 && parameters.is_null())
        {
            return;
        }
        // SAFETY: Native stop waits for this callback before releasing context.
        // The sample and any flattened storage are borrowed only until return;
        // annex_b copies the payload into the owned frame sent downstream.
        let state = unsafe { &*context.cast::<CallbackContext>() };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: Length and pointers were checked above; native promises
            // valid buffers of these lengths for the duration of the callback.
            let data = unsafe { std::slice::from_raw_parts(data, length) };
            let parameters = if parameter_length == 0 {
                &[][..]
            } else {
                // SAFETY: Non-null parameter buffer is checked above.
                unsafe { std::slice::from_raw_parts(parameters, parameter_length) }
            };
            let geometry = WindowGeometry {
                revision: native.revision,
                rtp_timestamp: None,
                rect: WindowRect {
                    x: native.x,
                    y: native.y,
                    width: native.width_points,
                    height: native.height_points,
                },
                width: native.width,
                height: native.height,
            };
            if !geometry.valid() || duration_us == 0 {
                (state.on_error)("invalid capture frame geometry or timing".into());
                return;
            }
            let data = match annex_b(data, nal_length as usize, parameters) {
                Ok(data) => data,
                Err(error) => {
                    (state.on_error)(error.to_string());
                    return;
                }
            };
            let timestamp = {
                let Ok(mut clock) = state.clock.lock() else {
                    return;
                };
                let (first_pts, first_instant, revision) = clock.get_or_insert_with(|| (pts_us, Instant::now(), 0));
                if *revision != geometry.revision {
                    *revision = geometry.revision;
                    // SAFETY: Pure native function of the verified frame dimensions.
                    let full_rate_bps = unsafe { oink_video_bitrate(geometry.width, geometry.height, 100, target_fps) };
                    tracing::info!(
                        revision = geometry.revision,
                        points_width = geometry.rect.width,
                        points_height = geometry.rect.height,
                        encoded_width = geometry.width,
                        encoded_height = geometry.height,
                        target_fps,
                        full_rate_bps,
                        "first encoded frame at display geometry"
                    );
                }
                let Some(elapsed) = pts_us.checked_sub(*first_pts) else {
                    return;
                };
                let Some(timestamp) = first_instant.checked_add(Duration::from_micros(elapsed)) else {
                    return;
                };
                timestamp
            };
            (state.on_frame)(EncodedFrame {
                data,
                duration: Duration::from_micros(duration_us),
                timestamp,
                // Test the full-width sentinel before wrapping: Some(0) is valid.
                captured_us: (captured_us != 0).then_some(captured_us as u32),
                geometry,
            });
        }));
    }

    #[cfg(test)]
    #[test]
    fn first_retina_callback_preserves_points_pixels_and_cadence_and_rejects_stale_pts() {
        let (frames, output) = std::sync::mpsc::channel();
        let (errors, faults) = std::sync::mpsc::channel();
        let mut state = CallbackContext {
            on_frame: Arc::new(move |frame| {
                frames.send(frame).unwrap();
            }),
            on_error: Arc::new(move |error| {
                errors.send(error).unwrap();
            }),
            clock: Mutex::new(None),
        };
        let geometry = WindowGeometry {
            revision: 1,
            rtp_timestamp: None,
            rect: WindowRect {
                x: -1440.,
                y: 0.,
                width: 1440.,
                height: 900.,
            },
            width: 2880,
            height: 1800,
        };
        let data = [0, 0, 0, 2, 0x65, 0x88];
        let mut deliver = |geometry, pts, duration, captured| {
            // SAFETY: The callback is synchronous; its context and AVCC data
            // are live throughout and no parameter buffer is supplied.
            unsafe {
                frame_callback(
                    (&mut state as *mut CallbackContext).cast(),
                    data.as_ptr(),
                    data.len(),
                    4,
                    std::ptr::null(),
                    0,
                    pts,
                    duration,
                    captured,
                    native_geometry(geometry),
                    60,
                );
            }
        };
        deliver(geometry, 100_000, 16_666, 89_000);
        let first = output.try_recv().unwrap();
        assert_eq!(first.geometry, geometry);
        assert_eq!(first.duration, Duration::from_micros(16_666));
        assert_eq!(first.captured_us, Some(89_000));
        assert_eq!(first.data, [0, 0, 0, 1, 0x65, 0x88]);
        deliver(geometry, 99_999, 16_666, 88_999);
        assert!(output.try_recv().is_err());
        assert!(faults.try_recv().is_err());
        deliver(
            WindowGeometry {
                revision: 0,
                ..geometry
            },
            116_666,
            16_666,
            0,
        );
        deliver(geometry, 133_332, 0, 120_000);
        assert_eq!(faults.try_iter().count(), 2);
        assert!(output.try_recv().is_err());
        deliver(geometry, 350_000, 250_000, 0);
        assert_eq!(output.try_recv().unwrap().captured_us, None);
        deliver(geometry, (1 << 32) + 16_666, 16_666, 1 << 32);
        assert_eq!(output.try_recv().unwrap().captured_us, Some(0));
    }
}

#[cfg(target_os = "macos")]
pub(crate) use platform::CursorSampler;
#[cfg(target_os = "macos")]
pub use platform::{
    CaptureSession, VirtualDisplay, is_extended_display, move_window_to_display, restore_window, run_display_owner,
    start_display, windows,
};

/// What happened to the windows on an extended display as it closed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReturnedWindows {
    pub moved: u32,
    /// Seen on the display but not moved; macOS relocates them.
    pub left: u32,
    pub outcome: ReturnOutcome,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReturnOutcome {
    Done,
    /// Mirrored, overlapping or unconfirmed: no window was touched from then on.
    NotDedicated,
    /// The time budget ran out; the rest is left to macOS.
    OutOfTime,
    /// No Accessibility, main thread or no display: nothing was attempted.
    #[default]
    Skipped,
}
impl ReturnOutcome {
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn from_native(value: i32) -> Self {
        match value {
            0 => Self::Done,
            1 => Self::NotDedicated,
            2 => Self::OutOfTime,
            _ => Self::Skipped,
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod unavailable {
    use super::*;
    #[derive(Debug)]
    pub struct CaptureSession;
    impl CaptureSession {
        pub fn request_keyframe(&self) {}
        pub fn counters(&self) -> CaptureCounters {
            CaptureCounters::default()
        }
        pub fn set_bitrate_percent(&self, _: u32) -> Result<()> {
            bail!("display capture is available on macOS only")
        }
        pub fn set_frame_rate(&self, _: u32) -> Result<()> {
            bail!("display capture is available on macOS only")
        }
        pub fn resize(&self, _: WindowGeometry) -> Result<()> {
            bail!("display capture is available on macOS only")
        }
    }
    #[derive(Debug)]
    pub struct VirtualDisplay;
    impl VirtualDisplay {
        pub fn create(_: u32, _: (u32, u32)) -> Result<Self> {
            bail!("extended displays are available on macOS only")
        }
        pub fn create_with_refresh(_: u32, _: (u32, u32), _: u32, _: u32) -> Result<(Self, u32)> {
            bail!("extended displays are available on macOS only")
        }
        pub fn id(&self) -> u32 {
            0
        }
        pub fn resize(&self, _: (u32, u32)) -> Result<()> {
            bail!("extended displays are available on macOS only")
        }
        pub fn resize_with_density(&self, _: (u32, u32), _: u32) -> Result<()> {
            bail!("extended displays are available on macOS only")
        }
        pub fn resize_with_refresh(&self, _: (u32, u32), _: u32, _: u32) -> Result<u32> {
            bail!("extended displays are available on macOS only")
        }
        pub fn bounds(&self) -> Option<WindowRect> {
            None
        }
        pub fn return_windows(&self) -> ReturnedWindows {
            ReturnedWindows::default()
        }
    }
    pub fn is_extended_display(_: u32) -> bool {
        false
    }
    pub fn windows() -> Result<Vec<WindowInfo>> {
        bail!("window capture is available on macOS only")
    }
    pub fn move_window_to_display(_: &WindowInfo, _: WindowRect) -> Result<WindowRect> {
        bail!("window placement is available on macOS only")
    }
    pub fn restore_window(_: &WindowInfo, _: WindowRect) -> bool {
        false
    }
    pub fn start_display(
        _: u32,
        _: WindowGeometry,
        _: u32,
        _: FrameCallback,
        _: ErrorCallback,
    ) -> Result<CaptureSession> {
        bail!("display capture is available on macOS only")
    }
}
#[cfg(not(target_os = "macos"))]
pub use unavailable::*;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cursor_reports_only_points_inside_the_extended_display() {
        let rect = WindowRect {
            x: -1920.0,
            y: -100.0,
            width: 960.0,
            height: 540.0,
        };
        assert_eq!(normalized_cursor(rect, -1920.0, -100.0), Some((0, 0)));
        assert_eq!(normalized_cursor(rect, -1440.0, 170.0), Some((32768, 32768)));
        assert_eq!(normalized_cursor(rect, -960.0, 170.0), None);
        assert_eq!(normalized_cursor(rect, -1440.0, 440.0), None);
        assert_eq!(normalized_cursor(rect, -1920.25, 170.0), None);
        assert_eq!(normalized_cursor(rect, f64::NAN, 170.0), None);
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn virtual_clock_can_run_ahead_without_raising_stream_fps() {
        unsafe extern "C" {
            fn oink_vdisplay_source_hz(fps: u32) -> u32;
        }
        for (fps, clock) in [
            (30, 60),
            (59, 60),
            (60, 180),
            (75, 121),
            (90, 121),
            (120, 121),
            (144, 144),
            (240, 240),
        ] {
            // SAFETY: Pure integer mapping for validated rates.
            assert_eq!(unsafe { oink_vdisplay_source_hz(fps) }, clock);
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn capture_clock_survives_cold_resize_idle_and_cursor_updates() {
        #[repr(C)]
        #[derive(Debug, PartialEq, Eq)]
        struct Plan {
            target: u32,
            capture: u32,
            update_stream: bool,
        }
        unsafe extern "C" {
            fn oink_video_capture_plan(w: u32, h: u32, fps: u32, applied: u32, format: bool) -> Plan;
        }
        // SAFETY: This plans the actual SCK and encoder transitions without a display.
        let plan = |w, h, fps, applied, format| unsafe { oink_video_capture_plan(w, h, fps, applied, format) };
        let cold = plan(1920, 1200, 30, 0, false);
        assert_eq!((cold.target, cold.capture), (30, 60));
        let resized = plan(2880, 1800, 30, cold.capture, true);
        assert_eq!((resized.target, resized.capture, resized.update_stream), (30, 60, true));
        let motion = plan(2880, 1800, 60, resized.capture, false);
        assert_eq!((motion.target, motion.capture, motion.update_stream), (60, 120, true));
        let warm = plan(2880, 1800, 60, 0, false);
        assert_eq!((warm.target, warm.capture), (60, 120));
        let mut clock = warm.capture;
        for rate in [45, 30, 45, 60] {
            let step = plan(2880, 1800, rate, clock, false);
            assert_eq!((step.target, step.capture, step.update_stream), (rate, 120, false));
            clock = step.capture;
        }
        // An encoder that can already run at 60 must not hide a stale SCK clock.
        assert!(plan(2880, 1800, 60, 30, false).update_stream);
        let faster = plan(1920, 1200, 120, motion.capture, false);
        assert_eq!((faster.target, faster.capture, faster.update_stream), (120, 120, false));
        let idle = plan(1920, 1200, 30, faster.capture, false);
        assert_eq!((idle.target, idle.capture, idle.update_stream), (30, 120, false));
        let cursor = plan(1920, 1200, 30, idle.capture, true);
        assert_eq!((cursor.target, cursor.capture, cursor.update_stream), (30, 120, true));
        assert_eq!(plan(1920, 1200, 120, cursor.capture, false).target, 120);
        let capped = plan(3840, 2160, 120, cursor.capture, true);
        assert_eq!((capped.target, capped.capture), (64, 120));
        for invalid in [0, 29, 241] {
            let rejected = plan(2880, 1800, invalid, warm.capture, false);
            assert_eq!((rejected.target, rejected.update_stream), (0, false));
        }
    }

    #[cfg(target_os = "macos")]
    #[repr(C)]
    #[derive(Default)]
    struct Picture {
        newest: u64,
        eligible_since: u64,
        pending: u64,
        last_display_us: u64,
        fresh: bool,
    }

    #[cfg(target_os = "macos")]
    unsafe extern "C" {
        fn oink_video_picture_reset(clock: &mut Picture, since: u64);
        fn oink_video_picture_arrived(clock: &mut Picture, display_time: u64, arrival: u64) -> bool;
        fn oink_video_picture_submitted(clock: &mut Picture, numer: u32, denom: u32) -> u64;
        fn oink_video_measure_picture(clock: &mut Picture, out: &mut CaptureCounters, display: u64, arrival: u64);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn capture_intervals_exclude_untimed_hidden_and_idle_edges_without_losing_delayed_frames() {
        let mut picture = Picture::default();
        let mut totals = CaptureCounters::default();
        // SAFETY: Both structs have the native layout and live through all calls.
        unsafe {
            for (display, arrival) in [
                (100_000, 99_000),
                (125_000, 126_000),
                (150_001, 151_501),
                (275_001, 275_101),
                (400_002, 400_102),
            ] {
                oink_video_measure_picture(&mut picture, &mut totals, display, arrival);
            }
            assert_eq!(
                (totals.intervals, totals.interval_us, totals.gaps_over_25ms),
                (3, 175_001, 2)
            );
            assert_eq!((totals.callback_samples, totals.callback_us), (4, 2_700));
            oink_video_measure_picture(&mut picture, &mut totals, 0, 403_000);
            oink_video_measure_picture(&mut picture, &mut totals, 420_000, 421_000);
            oink_video_picture_reset(&mut picture, 425_000);
            oink_video_measure_picture(&mut picture, &mut totals, 436_667, 437_667);
            assert_eq!((totals.screen_frames, totals.intervals), (8, 3));
            assert_eq!((totals.callback_samples, totals.callback_us), (6, 4_700));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_predicted_scanout_cannot_match_input_that_arrives_after_the_picture() {
        let mut picture = Picture::default();
        // SAFETY: Uses a live repr(C) clock and a 1:1 nanosecond timebase.
        unsafe {
            assert!(oink_video_picture_arrived(&mut picture, 18_000_000, 10_000_000));
            assert_eq!(oink_video_picture_submitted(&mut picture, 1, 1), 10_000);
            assert!(!oink_video_picture_arrived(&mut picture, 18_000_000, 19_000_000));
            oink_video_picture_reset(&mut picture, 29_000_000);
            assert!(oink_video_picture_arrived(&mut picture, 32_000_000, 28_000_000));
            assert_eq!(oink_video_picture_submitted(&mut picture, 1, 1), 0);
            assert!(oink_video_picture_arrived(&mut picture, 34_000_000, 35_000_000));
            assert_eq!(oink_video_picture_submitted(&mut picture, 1, 1), 34_000);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn only_new_visible_screen_pictures_carry_a_capture_time() {
        let mut picture = Picture::default();
        // SAFETY: Native calls only mutate this repr(C) state during the call.
        // The 125/3 timebase corresponds to 24 ticks per microsecond.
        unsafe {
            assert!(oink_video_picture_arrived(&mut picture, 24_000, 24_000));
            assert!(!oink_video_picture_arrived(&mut picture, 24_000, 24_000));
            assert!(!oink_video_picture_arrived(&mut picture, 23_999, 23_999));
            assert_eq!(oink_video_picture_submitted(&mut picture, 125, 3), 1000);
            assert_eq!(oink_video_picture_submitted(&mut picture, 125, 3), 0);
            assert!(oink_video_picture_arrived(&mut picture, 48_000, 48_000));
            assert!(oink_video_picture_arrived(&mut picture, 0, 0));
            assert_eq!(oink_video_picture_submitted(&mut picture, 125, 3), 0);
            assert!(!oink_video_picture_arrived(&mut picture, 48_000, 48_000));

            oink_video_picture_reset(&mut picture, u64::MAX);
            assert!(oink_video_picture_arrived(&mut picture, 72_000, 72_000));
            oink_video_picture_reset(&mut picture, 96_000);
            // Retained IDR on restore, then a queued pre-restore SCK sample.
            assert_eq!(oink_video_picture_submitted(&mut picture, 125, 3), 0);
            assert!(oink_video_picture_arrived(&mut picture, 90_000, 90_000));
            assert_eq!(oink_video_picture_submitted(&mut picture, 125, 3), 0);
            assert!(oink_video_picture_arrived(&mut picture, 96_000, 96_000));
            assert!(oink_video_picture_arrived(&mut picture, 120_000, 120_000));
            assert_eq!(oink_video_picture_submitted(&mut picture, 125, 3), 5000);
            assert!(oink_video_picture_arrived(&mut picture, 144_000, 144_000));
            assert_eq!(oink_video_picture_submitted(&mut picture, 125, 0), 0);
            assert!(oink_video_picture_arrived(&mut picture, 24 << 32, 24 << 32));
            assert_eq!(oink_video_picture_submitted(&mut picture, 125, 3), 1 << 32);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn refresh_verification_accepts_fractional_rates_but_never_guesses_high_refresh() {
        unsafe extern "C" {
            fn oink_video_refresh_matches(reported: f64, requested: u32) -> bool;
        }
        // SAFETY: A pure comparison, independent of connected displays.
        unsafe {
            assert!(oink_video_refresh_matches(59.94, 60));
            assert!(oink_video_refresh_matches(143.98, 144));
            assert!(oink_video_refresh_matches(30.0, 30));
            assert!(oink_video_refresh_matches(0.0, 60));
            assert!(!oink_video_refresh_matches(0.0, 144));
            assert!(!oink_video_refresh_matches(60.0, 120));
            assert!(!oink_video_refresh_matches(f64::NAN, 60));
            assert!(!oink_video_refresh_matches(241.0, 241));
        }
    }
    #[cfg(target_os = "macos")]
    #[repr(C)]
    struct FreshPlan {
        slot: u64,
        retry_at: u64,
    }

    #[cfg(target_os = "macos")]
    fn plan(clock: u32, fps: u32, now: u64, previous: u64, submitted: u64) -> FreshPlan {
        unsafe extern "C" {
            fn oink_video_plan_fresh(clock: u32, fps: u32, now: u64, previous: u64, submitted: u64) -> FreshPlan;
        }
        // SAFETY: Pure microsecond arithmetic, with the native two-u64 return layout.
        unsafe { oink_video_plan_fresh(clock, fps, now, previous, submitted) }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn video_cadence_tracks_the_viewer_within_the_macroblock_budget() {
        unsafe extern "C" {
            fn oink_video_capped_fps(width: u32, height: u32, fps: u32) -> u32;
            fn oink_video_frame_duration(pts_us: u64, previous_us: u64, fps: u32) -> u64;
        }
        // SAFETY: Pure native geometry and timing calculations.
        unsafe {
            assert_eq!(oink_video_capped_fps(2560, 1440, 144), 144);
            assert_eq!(oink_video_capped_fps(2560, 1440, 165), 144);
            assert_eq!(oink_video_capped_fps(3840, 2160, 144), 64);
            assert_eq!(oink_video_capped_fps(3840, 2160, 60), 60);
            assert_eq!(oink_video_capped_fps(2880, 1800, 60), 60);
            assert_eq!(oink_video_capped_fps(1920, 1080, 240), 240);
            assert_eq!(oink_video_capped_fps(1920, 1080, 29), 0);
            for fps in [30, 50, 59, 60, 75, 120, 144, 165, 240] {
                let period = 1_000_000 / u64::from(fps);
                assert_eq!(oink_video_frame_duration(100_000, 0, fps), period);
                let mut previous = 0;
                for tick in 0..2 * u64::from(fps) {
                    let pts = 1_000_000 + tick * 500_000 / u64::from(fps);
                    let slot = plan(fps, fps, pts, previous, previous).slot;
                    assert_eq!(slot != 0, tick % 2 == 0, "fps={fps} tick={tick}");
                    if slot != 0 {
                        previous = slot;
                    }
                }
            }
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn resume_after_a_long_capture_pause_restarts_the_frame_cadence() {
        unsafe extern "C" {
            fn oink_video_frame_duration(pts_us: u64, previous_us: u64, fps: u32) -> u64;
        }
        // SAFETY: This pure native timing helper has no pointers or capture side effects.
        unsafe {
            assert_eq!(oink_video_frame_duration(100_000, 0, 60), 16_666);
            assert_eq!(oink_video_frame_duration(116_670, 100_000, 60), 16_670);
            assert_eq!(oink_video_frame_duration(15_100_000, 100_000, 60), 16_666);
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn pictures_of_a_120_hz_display_leave_at_60_fps() {
        let reserve = |now, previous| plan(120, 60, now, previous, previous).slot;
        assert_eq!(reserve(100_000, 0), 100_000);
        assert_eq!(reserve(108_333, 100_000), 0);
        assert_eq!(reserve(116_667, 100_000), 116_667);
        // A 60 Hz picture can arrive early, but another one cannot accumulate the allowance.
        let early = reserve(115_000, 100_000);
        assert_eq!(early, 116_666);
        assert_eq!(reserve(130_000, early), 0);
        assert_eq!(reserve(133_333, early), 133_333);
        assert_eq!(reserve(113_000, 100_000), 0);
        // Every 120 Hz refresh carries a new picture: one in two is sent, evenly.
        let mut previous = 0;
        let mut sent = Vec::new();
        for refresh in 0..24u64 {
            let pts = 1_000_000 + refresh * 1_000_000 / 120;
            let slot = reserve(pts, previous);
            if slot != 0 {
                sent.push(slot - previous);
                previous = slot;
            }
        }
        assert_eq!(sent.len(), 12);
        assert!(sent[1..].iter().all(|gap| (16_666..=16_667).contains(gap)), "{sent:?}");
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_downshift_waits_for_the_aligned_refresh_without_delaying_an_early_new_picture() {
        let last = 1_000_000;
        for (clock, fps) in [(60, 30), (120, 60), (144, 48), (180, 60), (180, 45), (180, 30)] {
            let deadline = last + 1_000_000_u64.div_ceil(u64::from(fps));
            let intermediate = last + 1_000_000 / u64::from(clock);
            let wait = plan(clock, fps, intermediate, last, last);
            assert_eq!(wait.slot, 0);
            assert_eq!(wait.retry_at, deadline);
            assert_ne!(plan(clock, fps, deadline - 1000, last, last).slot, 0);
            assert_ne!(plan(clock, fps, deadline, last, last).slot, 0);
        }
        for (clock, fps) in [(60, 60), (60, 45), (144, 60)] {
            let at = plan(clock, fps, last + 1, last, last).retry_at;
            assert_eq!(plan(clock, fps, at - 1, last, last).slot, 0);
            assert_ne!(plan(clock, fps, at, last, last).slot, 0);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn aligned_retries_never_drift_into_the_previous_panel_picture() {
        for (clock, fps) in [(120, 60), (180, 60), (180, 45), (240, 120)] {
            let start = 1_000_000;
            let mut previous = start;
            for frame in 1..=60 * u64::from(fps) {
                let aligned = start + frame * 1_000_000 / u64::from(fps);
                let intermediate = aligned - 1_000_000 / u64::from(clock);
                let wait = plan(clock, fps, intermediate, previous, previous);
                assert_eq!(wait.slot, 0);
                assert!((aligned..=aligned + 1).contains(&wait.retry_at));
                previous = plan(clock, fps, aligned, previous, previous).slot;
                assert_eq!(previous, aligned);
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_missed_180_hz_update_recovers_without_a_burst_or_replaying_a_pause() {
        let start = 1_000_000;
        let mut last = start;
        let mut slot = start;
        // One 33.33 ms gap followed by three 11.11 ms gaps. Resetting the
        // phase at the long gap coalesces updates despite 60 fps of demand.
        for cycle in 0..60 {
            for offset in [6, 8, 10, 12] {
                let at = start + (cycle * 12 + offset) * 1_000_000 / 180;
                let decision = plan(180, 60, at, slot, last);
                assert_ne!(decision.slot, 0, "lost fresh picture at {at}");
                assert!(decision.slot >= slot + 16_666);
                (slot, last) = (decision.slot, at);
            }
        }
        let late = last + 33_334;
        slot = plan(180, 60, late, slot, last).slot;
        let wait = plan(180, 60, late + 5_556, slot, late);
        assert_eq!(wait.slot, 0);
        assert_eq!(wait.retry_at, late + 12_500);
        assert_eq!(plan(180, 60, late + 11_110, slot, late).slot, 0);
        assert_ne!(plan(180, 60, late + 11_111, slot, late).slot, 0);
        assert_ne!(plan(180, 60, wait.retry_at, slot, late).slot, 0);
        let resumed = late + 250_000;
        assert_eq!(plan(180, 60, resumed, slot, late).slot, resumed);
        assert!(plan(180, 60, resumed + 11_111, resumed, resumed).retry_at > resumed + 11_111);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn catch_up_is_limited_to_one_slot_on_integer_downsamples() {
        let start = 1_000_000;
        for (clock, fps) in [(60, 30), (180, 45), (180, 60), (240, 120)] {
            let period = 1_000_000 / u64::from(fps);
            let late = start + 3 * period - 1;
            let next = plan(clock, fps, late, start, start);
            assert_eq!(next.slot, late - period);
            assert_eq!(plan(clock, fps, late + 1, start, start).slot, late + 1);
            // A second callback gap of two periods is not a three-period
            // pause simply because the first submission was one slot late.
            let second = late + 2 * period;
            let continued = plan(clock, fps, second, next.slot, late);
            assert_eq!(continued.slot, second - period);
            let paused = late + 3 * period;
            assert_eq!(plan(clock, fps, paused, next.slot, late).slot, paused);
        }
        for clock in [60, 144] {
            let late = start + 33_334;
            assert_eq!(plan(clock, 60, late, start, start).slot, late);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn late_drag_callbacks_do_not_move_the_next_refresh_deadline() {
        let mut previous = 1_000_000;
        let mut submitted = previous;
        for i in 1..=300 {
            let at = 1_000_000 + i * 1_000_000 / 60 + if i % 8 == 0 { 4000 } else { 0 };
            let next = plan(60, 60, at, previous, submitted);
            assert_ne!(next.slot, 0, "missed refresh {i}");
            (previous, submitted) = (next.slot, at);
        }
        // A 13 ms stall must not turn into a permanent 8 ms phase shift.
        let stalled = previous + 16_666 + 13_000;
        let slot = plan(60, 60, stalled, previous, submitted).slot;
        assert!((previous + 16_666..=previous + 16_667).contains(&slot));
        let retry = plan(60, 60, stalled + 1, slot, stalled).retry_at;
        assert_eq!(retry - stalled, 9166);
        let next = plan(60, 60, retry, slot, stalled).slot;
        assert!((slot + 16_666..=slot + 16_667).contains(&next));
        assert_eq!(plan(60, 60, next + 16_666, next, retry).slot, next + 16_666);
        let after_idle = previous + 250_000;
        assert_eq!(plan(60, 60, after_idle, previous, submitted).slot, after_idle);
        assert_eq!(plan(60, 60, after_idle + 8333, after_idle, after_idle).slot, 0);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn keepalives_yield_to_encoder_work_and_recovery_does_not_wait_for_idle() {
        unsafe extern "C" {
            fn oink_video_repeat_due(elapsed_us: u64, in_flight: u32, keyframe: bool) -> bool;
        }
        // SAFETY: Pure native pacing calculation with no pointers.
        unsafe {
            assert!(!oink_video_repeat_due(249_999, 0, false));
            assert!(oink_video_repeat_due(250_000, 0, false));
            assert!(!oink_video_repeat_due(250_000, 1, false));
            assert!(!oink_video_repeat_due(250_000, 2, true));
            assert!(oink_video_repeat_due(16_667, 0, true));
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn virtual_display_accepts_portrait_and_ultrawide_within_the_4k_budget() {
        unsafe extern "C" {
            fn oink_video_valid_pixels(width: u32, height: u32) -> bool;
        }
        // SAFETY: Pure native bounds check on untrusted dimensions.
        unsafe {
            assert!(oink_video_valid_pixels(3840, 2160));
            assert!(oink_video_valid_pixels(2160, 3840));
            assert!(oink_video_valid_pixels(4096, 2024));
            assert!(!oink_video_valid_pixels(4096, 2026));
            assert!(!oink_video_valid_pixels(4098, 1000));
            assert!(!oink_video_valid_pixels(u32::MAX, u32::MAX));
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn bitrate_follows_the_60_fps_picture_size_within_lan_bounds() {
        unsafe extern "C" {
            fn oink_video_bitrate(width: u32, height: u32, percent: u32, fps: u32) -> i64;
        }
        // SAFETY: A pure native function of four integers.
        unsafe {
            assert_eq!(oink_video_bitrate(1920, 1200, 100, 30), 8_640_000);
            assert_eq!(oink_video_bitrate(640, 400, 100, 60), 6_000_000);
            assert_eq!(oink_video_bitrate(1280, 720, 100, 60), 6_912_000);
            assert_eq!(oink_video_bitrate(1920, 1080, 100, 60), 15_552_000);
            assert_eq!(oink_video_bitrate(2560, 1384, 100, 60), 26_572_800);
            assert_eq!(oink_video_bitrate(2880, 1800, 100, 60), 38_880_000);
            assert_eq!(oink_video_bitrate(3840, 2160, 100, 60), 45_000_000);
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn bitrate_percentage_scales_the_bounded_target_at_each_size() {
        unsafe extern "C" {
            fn oink_video_bitrate(width: u32, height: u32, percent: u32, fps: u32) -> i64;
        }
        // SAFETY: This calculation never creates a display or encoder.
        unsafe {
            assert_eq!(oink_video_bitrate(2560, 1440, 49, 60), 0);
            assert_eq!(oink_video_bitrate(2560, 1440, 101, 60), 0);
            assert_eq!(oink_video_bitrate(2560, 1440, 50, 60), 13_824_000);
            assert_eq!(oink_video_bitrate(2560, 1440, 75, 60), 20_736_000);
            assert_eq!(oink_video_bitrate(3840, 2160, 75, 60), 33_750_000);
            assert_eq!(oink_video_bitrate(640, 400, 75, 60), 4_500_000);
            assert_eq!(oink_video_bitrate(2560, 1440, 100, 30), 13_824_000);
            assert_eq!(oink_video_bitrate(2560, 1440, 100, 120), 41_472_000);
            assert_eq!(oink_video_bitrate(2560, 1440, 75, 120), 31_104_000);
            assert_eq!(oink_video_bitrate(2560, 1440, 50, 144), 23_500_800);
            assert_eq!(oink_video_bitrate(2560, 1440, 100, 0), 0);
        }
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn windows_return_at_the_same_offset_and_are_pulled_in_to_fit() {
        #[repr(C)]
        #[derive(Clone, Copy, Debug, PartialEq)]
        struct Rect(f64, f64, f64, f64);
        unsafe extern "C" {
            fn oink_vdisplay_return_frame(window: Rect, from: Rect, to: Rect) -> Rect;
        }
        let from = Rect(1470., 0., 1600., 900.);
        let to = Rect(0., 33., 1470., 856.);
        // SAFETY: A pure native function of three rectangles.
        let place = |window| unsafe { oink_vdisplay_return_frame(window, from, to) };
        assert_eq!(place(Rect(1570., 100., 800., 600.)), Rect(100., 133., 800., 600.));
        // Near the far edge: pulled back so the whole window is visible.
        assert_eq!(place(Rect(2770., 700., 300., 200.)), Rect(1170., 689., 300., 200.));
        // Larger than the destination: shrunk to it, at its corner.
        assert_eq!(place(Rect(1470., 0., 1600., 900.)), Rect(0., 33., 1470., 856.));
        // Partly above or left of the extended display: never placed above the menu bar.
        assert_eq!(place(Rect(1400., -50., 400., 300.)), Rect(0., 33., 400., 300.));
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_mirrored_or_overlapping_extended_display_is_never_dedicated() {
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Rect(f64, f64, f64, f64);
        unsafe extern "C" {
            fn oink_vdisplay_rect_clear(own: Rect, others: *const Rect, count: u32) -> bool;
        }
        let own = Rect(1470., 0., 1600., 900.);
        let clear = |others: &[Rect]| {
            // SAFETY: A pure native function over a slice it only reads.
            unsafe { oink_vdisplay_rect_clear(own, others.as_ptr(), others.len() as u32) }
        };
        // Beside the built-in screen and a monitor above: touching edges only.
        assert!(clear(&[Rect(0., 0., 1470., 956.), Rect(1470., -1080., 1920., 1080.)]));
        assert!(clear(&[]));
        // Mirrored: same rectangle as a physical screen.
        assert!(!clear(&[Rect(0., 0., 1470., 956.), Rect(1470., 0., 1600., 900.)]));
        // Moved so that it overlaps a physical screen.
        assert!(!clear(&[Rect(0., 0., 1600., 956.)]));
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn a_window_dragged_back_since_the_snapshot_is_not_returned() {
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct Rect(f64, f64, f64, f64);
        unsafe extern "C" {
            fn oink_vdisplay_window_on(window: Rect, display: Rect) -> bool;
        }
        let display = Rect(1470., 0., 1600., 900.);
        // SAFETY: A pure native function of two rectangles.
        let on = |window| unsafe { oink_vdisplay_window_on(window, display) };
        assert!(on(Rect(1600., 100., 800., 600.)));
        // Now mostly on the built-in screen, even if it still reaches over.
        assert!(!on(Rect(400., 100., 1200., 600.)));
        assert!(!on(Rect(100., 100., 800., 600.)));
    }
    #[cfg(target_os = "macos")]
    #[test]
    fn an_unconfirmed_display_is_never_captured() {
        // The test harness never services the main queue, so the check times
        // out: unknown counts as not dedicated, and the late block owns its storage.
        assert!(!is_extended_display(1));
        assert!(!is_extended_display(0));
    }
    #[test]
    fn native_return_outcomes_map_to_their_meaning() {
        assert_eq!(ReturnOutcome::from_native(0), ReturnOutcome::Done);
        assert_eq!(ReturnOutcome::from_native(1), ReturnOutcome::NotDedicated);
        assert_eq!(ReturnOutcome::from_native(2), ReturnOutcome::OutOfTime);
        assert_eq!(ReturnOutcome::from_native(3), ReturnOutcome::Skipped);
        assert_eq!(ReturnOutcome::from_native(-1), ReturnOutcome::Skipped);
    }
    #[test]
    fn avcc_preserves_whole_access_unit_and_prefixes_parameter_sets() {
        let data = [0, 2, 0x65, 0x88, 0, 1, 0x06];
        let parameters = [0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f];
        assert_eq!(
            annex_b(&data, 2, &parameters).unwrap(),
            [
                0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x1f, 0, 0, 0, 1, 0x65, 0x88, 0, 0, 0, 1, 0x06
            ]
        );
    }
    #[test]
    fn avcc_rejects_truncated_or_empty_nals_and_invalid_header_sizes() {
        for data in [&[0, 0, 0][..], &[0, 0, 0, 2, 0x65], &[0, 0, 0, 0]] {
            assert!(annex_b(data, 4, &[]).is_err());
        }
        assert!(annex_b(&[1, 0x65], 3, &[]).is_err());
        assert_eq!(annex_b(&[1, 0x65], 1, &[]).unwrap(), [0, 0, 0, 1, 0x65]);
    }
}
