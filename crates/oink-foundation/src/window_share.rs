//! Window-share session identities and geometry; video bytes never enter these messages.
use crate::{
    DeviceId,
    input::{Gesture, KeyCode, MouseButton, ScrollPhase, SourceKind},
    session::Boot,
};
use serde::{Deserialize, Serialize};

/// The W0 lane and its window-session messages, as first released.
pub const CAPABILITY: &str = "oink.window-share/1";
/// Sessions that show a Mac extended display: larger pictures, viewer sizes,
/// no single source window. A peer with only [`CAPABILITY`] cannot take part.
pub const DISPLAY_CAPABILITY: &str = "oink.display-extension/1";
pub const MAX_SDP_BYTES: usize = 8 * 1024;

/// Older viewers validate the two dimensions independently.
pub const FLEXIBLE_VIDEO_CAPABILITY: &str = "oink.display-geometry/1";
/// Peers with this capability accept a refresh rate in ViewerSize.
pub const REFRESH_CAPABILITY: &str = "oink.display-refresh/1";
/// The source may identify its virtual display in the acknowledged geometry.
pub const DISPLAY_KEY_CAPABILITY: &str = "meldow.display-key/1";
/// A Windows viewer may ask an authorized Mac source to open a display.
pub const DISPLAY_REQUEST_CAPABILITY: &str = "meldow.display-request/1";
/// Live desktop switching and panel docking, never implied by pairing or W0.
pub const WORKSPACE_CAPABILITY: &str = "oink.display-workspace/1";
/// Optional bidirectional measurements and adaptive native-density transport.
pub const ADAPTIVE_DISPLAY_CAPABILITY: &str = "oink.display-adaptive/1";
/// Exact-session recovery and optional input→presentation correlation.
pub const CONTINUITY_CAPABILITY: &str = "oink.display-continuity/1";
/// A viewer positively acknowledges the source's rejoin on the replacement link.
pub const REJOIN_ACK_CAPABILITY: &str = "oink.display-rejoin-ack/1";
/// Optional aggregate progress on the existing presentation timing exchange.
pub const TIMING_DIAGNOSTICS_CAPABILITY: &str = "oink.display-timing-diagnostics/1";
/// Optional source capture counters on adaptive display encoder reports.
pub const CAPTURE_CADENCE_CAPABILITY: &str = "oink.display-capture-cadence/1";
/// Optional native viewer delivery measurements on adaptive playback reports.
pub const DELIVERY_CAPABILITY: &str = "oink.display-delivery/1";
pub const DEFAULT_VIDEO_FPS: u32 = 30;
pub const MAX_VIDEO_FPS: u32 = 240;
pub const MAX_VIDEO_EDGE: u32 = 4096;
/// Keep the same pixel budget in landscape and portrait.
pub const MAX_VIDEO: (u32, u32) = (3840, 2160);
/// Smallest extended display in points; a smaller viewer is letterboxed.
pub const MIN_SCREEN_POINTS: (u32, u32) = (640, 400);
/// Extended display size before the viewer has reported its own size.
pub const DEFAULT_SCREEN_POINTS: (u32, u32) = (1920, 1200);

pub fn valid_session_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Exact CFUUID spelling is retained for matching the owner's DisplayInfo.key.
pub fn valid_source_display_key(key: &str) -> bool {
    key.len() == 36
        && key != "00000000-0000-0000-0000-000000000000"
        && key.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}
impl WindowRect {
    pub fn valid(self) -> bool {
        [self.x, self.y, self.width, self.height]
            .into_iter()
            .all(f64::is_finite)
            && self.width > 0.0
            && self.height > 0.0
            && self.width <= 32768.0
            && self.height <= 32768.0
            && self.x.abs() <= 1_000_000.0
            && self.y.abs() <= 1_000_000.0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowInfo {
    pub id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub rect: WindowRect,
}
impl WindowInfo {
    pub fn valid(&self) -> bool {
        self.id != 0 && self.pid > 0 && self.app_name.len() <= 1024 && self.title.len() <= 4096 && self.rect.valid()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowGeometry {
    pub revision: u64,
    #[serde(default)]
    pub rtp_timestamp: Option<u32>,
    pub rect: WindowRect,
    pub width: u32,
    pub height: u32,
}
impl WindowGeometry {
    pub fn valid(self) -> bool {
        self.revision > 0
            && self.rect.valid()
            && self.width > 0
            && self.height > 0
            && self.width <= MAX_VIDEO_EDGE
            && self.height <= MAX_VIDEO_EDGE
            && self.width * self.height <= MAX_VIDEO.0 * MAX_VIDEO.1
    }
}

/// The viewer's picture area in physical pixels and its display scale (DPI / 96).
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerSize {
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    /// Zero when the monitor rate is unknown or the peer predates negotiation.
    #[serde(default, skip_serializing_if = "unknown_refresh")]
    pub refresh_hz: u32,
}

fn unknown_refresh(hz: &u32) -> bool {
    *hz == 0
}

impl ViewerSize {
    /// Older viewers reject unfamiliar fields. Only send the extension after
    /// both ends have negotiated it on the authenticated control link.
    pub fn for_peer(self, refresh_supported: bool) -> Self {
        Self {
            refresh_hz: if refresh_supported { self.refresh_hz } else { 0 },
            ..self
        }
    }

    pub fn valid(self) -> bool {
        (1..=16384).contains(&self.width)
            && (1..=16384).contains(&self.height)
            && (self.refresh_hz == 0 || (30..=MAX_VIDEO_FPS).contains(&self.refresh_hz))
            && self.scale.is_finite()
            && (0.5..=4.0).contains(&self.scale)
    }
}

/// A single decision for macOS display configuration and video capture.
/// Never stretch one axis independently when fitting a larger desktop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DisplayMode {
    pub points: (u32, u32),
    pub density: u32,
    pub pixels: (u32, u32),
}

impl DisplayMode {
    /// Respect the H.264 level 5.2 macroblock budget without changing the
    /// desktop's size. Use a common monitor rate when we cannot match exactly.
    pub fn video_fps(self, refresh_hz: u32) -> u32 {
        let requested = if refresh_hz == 0 {
            DEFAULT_VIDEO_FPS
        } else {
            refresh_hz.clamp(30, MAX_VIDEO_FPS)
        };
        let (w, h) = self.pixels;
        let blocks = u64::from(w.div_ceil(16)) * u64::from(h.div_ceil(16));
        let limit = (2_073_600 / blocks.max(1)) as u32;
        if requested <= limit {
            return requested;
        }
        [240, 200, 180, 165, 144, 120, 100, 90, 75, 60]
            .into_iter()
            .find(|&fps| fps <= limit)
            .unwrap_or(DEFAULT_VIDEO_FPS)
    }
}

fn fit_video(width: u32, height: u32, flexible: bool) -> (u32, u32) {
    let (w, h) = (width.max(2) as f64, height.max(2) as f64);
    let (max_w, max_h) = if flexible {
        (MAX_VIDEO_EDGE, MAX_VIDEO_EDGE)
    } else {
        MAX_VIDEO
    };
    let scale = 1.0_f64
        .min(max_w as f64 / w)
        .min(max_h as f64 / h)
        .min(((MAX_VIDEO.0 * MAX_VIDEO.1) as f64 / (w * h)).sqrt());
    let even = |v: f64| ((v * scale) as u32 & !1).max(2);
    (even(w), even(h))
}

impl ViewerSize {
    pub fn display_mode(self, flexible: bool) -> DisplayMode {
        let (width, height) = fit_video(self.width, self.height, flexible);
        let (min_w, min_h) = MIN_SCREEN_POINTS;
        // Prefer native pixels to upsampling a 1x desktop. A small window
        // can switch to 1x when a Retina desktop would no longer fit.
        let density = if self.scale >= 1.4 && width >= min_w * 2 && height >= min_h * 2 {
            2
        } else {
            1
        };
        if width >= min_w && height >= min_h {
            return DisplayMode {
                points: (width / density, height / density),
                density,
                pixels: (width, height),
            };
        }
        // Very small windows display a scaled desktop. Bound extreme aspect
        // ratios as well, so dragging to a sliver never creates a huge display.
        let grow = (min_w as f64 / width as f64).max(min_h as f64 / height as f64);
        let points = (
            ((width as f64 * grow).round() as u32).clamp(min_w, MAX_VIDEO_EDGE),
            ((height as f64 * grow).round() as u32).clamp(min_h, MAX_VIDEO_EDGE),
        );
        DisplayMode {
            points,
            density: 1,
            pixels: if points.0 == MAX_VIDEO_EDGE || points.1 == MAX_VIDEO_EDGE {
                encode_size(points, Some(ViewerSize { width, height, ..self }))
            } else {
                (width, height)
            },
        }
    }
}

pub fn screen_points(viewer: ViewerSize) -> (u32, u32) {
    viewer.display_mode(true).points
}

/// Fit an existing display in both dimensions of the available picture area.
pub fn encode_size(points: (u32, u32), viewer: Option<ViewerSize>) -> (u32, u32) {
    let (pw, ph) = (points.0.max(2) as f64, points.1.max(2) as f64);
    let scale = viewer.map_or(1.0, |v| (v.width as f64 / pw).min(v.height as f64 / ph));
    fit_video((pw * scale) as u32, (ph * scale) as u32, true)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowDirection {
    Source,
    Viewer,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowState {
    Connecting,
    Ready,
    /// Only the original virtual screen is held. No media or input is authorized.
    Reconnecting,
    Closed,
    Failed,
}
/// Pixel presets keep the Mac's actual desktop usable at laptop density.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayResolution {
    #[serde(rename = "fixed_800p")]
    Fixed800p,
    #[serde(rename = "fixed_1000p")]
    Fixed1000p,
    #[default]
    #[serde(rename = "fixed_1200p")]
    Fixed1200p,
    #[serde(rename = "fixed_1600p")]
    Fixed1600p,
    #[serde(rename = "fixed_1800p")]
    Fixed1800p,
    Follow,
}

impl DisplayResolution {
    /// The legacy preset stays at 30 fps. The two HiDPI presets can instead
    /// follow the viewer's monitor, both at warm start and on a live change.
    pub fn fixed_request(self, refresh_hz: u32, enhanced: bool) -> Option<ViewerSize> {
        let mut size = self.fixed_size()?;
        if enhanced && size.scale == 2.0 {
            size.refresh_hz = if refresh_hz == 0 {
                60
            } else {
                refresh_hz.clamp(DEFAULT_VIDEO_FPS, 60)
            };
        }
        Some(size)
    }

    pub fn fixed_size(self) -> Option<ViewerSize> {
        let (width, height, scale) = match self {
            Self::Fixed800p => (1280, 800, 1.0),
            Self::Fixed1000p => (1600, 1000, 1.0),
            Self::Fixed1200p => (DEFAULT_SCREEN_POINTS.0, DEFAULT_SCREEN_POINTS.1, 1.0),
            Self::Fixed1600p => (2560, 1600, 2.0),
            Self::Fixed1800p => (2880, 1800, 2.0),
            Self::Follow => return None,
        };
        Some(ViewerSize {
            width,
            height,
            scale,
            refresh_hz: DEFAULT_VIDEO_FPS,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum DisplayCommand {
    Show { visible: bool },
    Resolution { resolution: DisplayResolution },
}

/// A local snapshot, not permission to open a new session. Only the viewer
/// reports actual visibility; only the source grants a docked position.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayWorkspace {
    /// Set locally only after negotiating both ends of the live direct link.
    #[serde(default)]
    pub enhanced: bool,
    /// Zero for legacy sessions, otherwise incremented before replacing transport.
    #[serde(default)]
    pub transport_epoch: u32,
    pub visible: bool,
    pub resolution: DisplayResolution,
    pub docked_to: Option<String>,
}

impl Default for DisplayWorkspace {
    fn default() -> Self {
        Self {
            enhanced: false,
            transport_epoch: 0,
            visible: true,
            resolution: DisplayResolution::default(),
            docked_to: None,
        }
    }
}

/// Local Mac action result. Window identity and contents never travel over W0.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowTransfer {
    Sent,
    Returned,
}

/// Local Mac window commands, never a DisplayCommand or a W0 capability.
/// Only the Mac derives the target rectangle from the live visible frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowTile {
    Left,
    Right,
    Fill,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSnap {
    /// The application constrained the requested size or position.
    pub adjusted: bool,
}

pub const MAX_WINDOW_SCENES: usize = 8;
pub const MAX_SCENE_WINDOWS: usize = 32;

/// Validate the stored, trimmed form. Names appear as single-line labels,
/// never as path components, application selectors or shortcut targets.
pub fn valid_scene_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32 * 4
        && name.trim() == name
        && name.chars().count() <= 32
        && !name.chars().any(|c| {
            c.is_control()
                || matches!(c,
                    '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
                )
        })
        && name
            .chars()
            .any(|c| !c.is_whitespace() && !matches!(c, '\u{200b}'..='\u{200d}' | '\u{2060}' | '\u{feff}'))
}

/// Local extended-display arrangements. The caller chooses the order only.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSceneLayout {
    Halves,
    Grid,
    Primary,
}

impl WindowSceneLayout {
    pub fn accepts(self, count: usize) -> bool {
        match self {
            Self::Halves => count == 2,
            Self::Grid => count == 4,
            Self::Primary => (2..=4).contains(&count),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WindowSceneAction {
    List,
    Save {
        name: String,
    },
    Update {
        id: String,
    },
    Rename {
        id: String,
        name: String,
    },
    Apply {
        id: String,
    },
    ApplyByApp {
        id: String,
    },
    Delete {
        id: String,
    },
    Candidates {},
    Arrange {
        layout: WindowSceneLayout,
        #[serde(deserialize_with = "crate::content::bounded::vec::<_, _, 4>")]
        tokens: Vec<String>,
    },
    Undo,
}

/// Local, short-lived choices. Never a window title, PID or app identifier.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSceneCandidate {
    pub token: String,
    pub app: String,
    pub ordinal: u32,
}

/// Only user-chosen labels and counts are exposed to the local UI. The
/// actual app/window keys and native display coordinates stay in the agent.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowScene {
    pub id: String,
    pub name: String,
    pub windows: u32,
    pub screens: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSceneReport {
    pub available: bool,
    pub scenes: Vec<WindowScene>,
    pub can_undo: bool,
    pub applied: u32,
    /// Subset of applied windows whose exact requested frame did not fit.
    pub adjusted: u32,
    pub skipped: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidates: Option<Vec<WindowSceneCandidate>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_by_app: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayPace {
    #[default]
    Steady,
    Idle,
    Network,
    Viewer,
    Encoder,
}

/// Source observations for the enclosing encoder interval. A retained picture
/// is never a fresh arrival or a fresh submission.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CaptureSample {
    /// Verified virtual display mode, not the negotiated encoder target.
    pub panel_hz: Option<u32>,
    pub fresh_fps_x10: u32,
    pub submitted_fps_x10: u32,
    pub repeat_fps_x10: u32,
    /// Mean positive separation of timestamped fresh frames, excluding idle gaps.
    pub interval_us: Option<u32>,
    pub intervals: u32,
    pub gaps_over_25ms: u32,
    /// Mean display-to-callback delay, only for samples with a valid clock.
    pub callback_us: Option<u32>,
}

impl CaptureSample {
    pub fn valid(self) -> bool {
        if self.panel_hz.is_some_and(|hz| !(1..=MAX_VIDEO_FPS).contains(&hz))
            || self.fresh_fps_x10 > 10_000
            || self.submitted_fps_x10.saturating_add(self.repeat_fps_x10) > 10_000
            || self.callback_us.is_some_and(|us| us > 60_000_000)
            || (self.fresh_fps_x10 == 0 && (self.intervals != 0 || self.callback_us.is_some()))
            || self.intervals > 10_000
            || self.gaps_over_25ms > self.intervals
        {
            return false;
        }
        match (self.intervals, self.interval_us) {
            (0, None) => true,
            (0, Some(_)) | (_, None) => false,
            (count, Some(mean)) => {
                // Each short interval is 1..=25_000 us, each long one
                // 25_001..=125_000. The source truncates the integer mean.
                let min = 1 + 25_000 * self.gaps_over_25ms / count;
                let max = 25_000 + 100_000 * self.gaps_over_25ms / count;
                (min..=max).contains(&mean)
            }
        }
    }
}

/// Per-interval counters use fixed units. None means no measured pictures,
/// not a claim of zero latency. Revisions fence late pre-resize observations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EncoderSample {
    pub revision: u64,
    pub sent_fps_x10: u32,
    pub target_fps: u32,
    pub encode_us: Option<u32>,
    pub bitrate_kbps: u32,
    pub reason: DisplayPace,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture: Option<CaptureSample>,
}

impl EncoderSample {
    pub fn valid(self) -> bool {
        self.revision != 0
            && self.sent_fps_x10 <= 10_000
            && self.target_fps <= MAX_VIDEO_FPS
            && self.bitrate_kbps <= 10_000_000
            && self.encode_us.is_none_or(|v| v <= 60_000_000)
            && self.capture.is_none_or(CaptureSample::valid)
    }
}

/// Native viewer observations from the same interval as the playback report.
/// Durations cover successfully presented pictures only; zero is a measurement.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeliverySample {
    /// Mean first to last video packet.
    pub receive_us: Option<u32>,
    /// Mean last video packet to decode start.
    pub queue_us: Option<u32>,
    pub queue_max_us: Option<u32>,
    /// Decoded pictures replaced by a newer one, already included in `dropped`.
    pub superseded: u32,
    /// Observed viewer monitor mode, never the requested stream rate.
    pub refresh_hz: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerSample {
    pub revision: u64,
    pub presented_fps_x10: u32,
    pub decode_us: Option<u32>,
    pub present_us: Option<u32>,
    /// First video packet at the receiver to presentation, not input-to-photon.
    pub receive_to_present_us: Option<u32>,
    pub dropped: u32,
    pub overloaded: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<DeliverySample>,
}

impl ViewerSample {
    pub fn valid(self) -> bool {
        self.revision != 0
            && self.presented_fps_x10 <= 10_000
            && self.dropped <= 1_000_000
            && [self.decode_us, self.present_us, self.receive_to_present_us]
                .into_iter()
                .flatten()
                .all(|v| v <= 60_000_000)
            && self.delivery.is_none_or(|delivery| {
                // Only the means share the end-to-end denominator. A single
                // frame's queue maximum may exceed the mean total delay.
                let total = self.receive_to_present_us.unwrap_or(60_000_000);
                self.presented_fps_x10 != 0
                    && delivery.superseded <= self.dropped
                    && delivery.refresh_hz.is_none_or(|hz| (30..=MAX_VIDEO_FPS).contains(&hz))
                    && delivery.receive_us.is_none_or(|us| us <= total)
                    && match (delivery.queue_us, delivery.queue_max_us) {
                        (None, None) => true,
                        (Some(mean), Some(max)) => mean <= total && mean <= max && max <= 60_000_000,
                        _ => false,
                    }
            })
    }
}

/// Fresh, successfully packetized pictures only. Time is in the source's
/// native monotonic capture domain (microseconds modulo 2^32).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapturedPoint {
    pub revision: u64,
    pub rtp_timestamp: u32,
    pub captured_us: u32,
}

/// Local process boundary only. A received or decoded frame is not a presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PresentedPoint {
    pub rtp_timestamp: u32,
    pub at_us: u32,
}

/// Input to next freshly captured picture that reached the Windows swap chain.
/// Remote-clock readings carry their synchronization uncertainty separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InputLatency {
    pub revision: u64,
    pub input_to_present_us: u32,
    pub uncertainty_us: u32,
    pub samples: u32,
    pub source: WindowDirection,
}

/// Why the current visible picture does or does not have a timing sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimingStage {
    WaitingInput,
    OutsideDisplay,
    WaitingDelivery,
    WaitingCapture,
    WaitingPresentation,
    ClockUncertain,
    Unmatched,
    Measuring,
    WaitingPeer,
    WaitingAnchor,
}

/// Recent evidence only. None means not observed, not zero. This is a local
/// projection; a peer cannot claim counters on behalf of the other endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimingDiagnostics {
    pub revision: u64,
    pub stage: TimingStage,
    pub mac_inputs: Option<u32>,
    pub windows_inputs: Option<u32>,
    pub delivered_inputs: Option<u32>,
    pub fresh_frames: Option<u32>,
    pub presented_frames: Option<u32>,
    pub matched_samples: Option<u32>,
}

/// Read-only local IPC view. Each endpoint supplies its own heartbeat RTT.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DisplayPerformance {
    #[serde(default)]
    pub latency: Option<InputLatency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timing: Option<TimingDiagnostics>,
    pub encoder: Option<EncoderSample>,
    pub viewer: Option<ViewerSample>,
    pub rtt_ms: Option<u32>,
}

/// The two identities sharing one slot in the input topology. Never stored
/// in a profile or sent over IPC as a user-editable screen assignment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayDock {
    pub session_id: String,
    pub source: DeviceId,
    pub source_display: String,
    pub viewer: DeviceId,
    pub viewer_display: String,
    pub visible: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct WindowSession {
    pub id: String,
    #[serde(with = "device_key")]
    pub peer: DeviceId,
    pub source_window: WindowInfo,
    pub geometry: WindowGeometry,
    pub direction: WindowDirection,
    pub state: WindowState,
    pub offer_sdp: Option<String>,
    pub error: Option<String>,
    /// The session shows the source Mac's extended display rather than one window.
    #[serde(default)]
    pub display: bool,
    /// Owned by this device for Source sessions, by `peer` for Viewer sessions.
    /// Only exposed while a dedicated display is ready and its binding is live.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_display_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<DisplayWorkspace>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowSurface {
    pub session_id: String,
    pub content_rect: WindowRect,
    pub geometry_revision: u64,
    pub focused: bool,
    pub visible: bool,
    pub media_ready: bool,
}
impl WindowSurface {
    pub fn valid(&self) -> bool {
        valid_session_id(&self.session_id) && self.content_rect.valid() && self.geometry_revision > 0
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WindowInput {
    pub session_id: String,
    pub sequence: u64,
    pub origin: Boot,
    pub geometry_revision: u64,
    pub event: WindowInputEvent,
}
/// Scroll quantities already normalized by the Oink source router.
/// `Lines` is distinct from native wheel notches; preserve the source's choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowScrollAmount {
    Pixels,
    Reference,
    Lines,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum WindowInputEvent {
    Pointer {
        u: f64,
        v: f64,
    },
    Key {
        code: KeyCode,
        pressed: bool,
    },
    Repeat {
        code: KeyCode,
        n: u32,
    },
    /// A source-resolved physical key (for example Caps tap/hold); do not map twice.
    ResolvedKey {
        physical: KeyCode,
        code: KeyCode,
        pressed: bool,
    },
    Button {
        button: MouseButton,
        pressed: bool,
    },
    Scroll {
        source: SourceKind,
        dx: f64,
        dy: f64,
        unit: WindowScrollAmount,
        phase: ScrollPhase,
        #[serde(default)]
        wheel_steps: Option<crate::Point>,
    },
    Gesture {
        source: SourceKind,
        gesture: Gesture,
    },
    Release,
}
impl WindowInput {
    pub fn valid(&self) -> bool {
        valid_session_id(&self.session_id)
            && self.sequence > 0
            && self.geometry_revision > 0
            && match &self.event {
                WindowInputEvent::Pointer { u, v } => {
                    u.is_finite() && v.is_finite() && (0.0..=1.0).contains(u) && (0.0..=1.0).contains(v)
                }
                WindowInputEvent::Key { code, .. } | WindowInputEvent::Repeat { code, .. } => {
                    code.page() == KeyCode::PAGE_KEYBOARD || code.page() == KeyCode::PAGE_CONSUMER
                }
                WindowInputEvent::ResolvedKey { physical, code, .. } => [physical, code]
                    .into_iter()
                    .all(|key| key.page() == KeyCode::PAGE_KEYBOARD || key.page() == KeyCode::PAGE_CONSUMER),
                WindowInputEvent::Scroll {
                    dx, dy, wheel_steps, ..
                } => {
                    [*dx, *dy]
                        .into_iter()
                        .all(|value| value.is_finite() && value.abs() <= 1_000_000.0)
                        && wheel_steps.is_none_or(|steps| {
                            [steps.x, steps.y]
                                .into_iter()
                                .all(|value| value.is_finite() && value.abs() <= 1_000_000.0)
                        })
                }
                WindowInputEvent::Gesture { gesture, .. } => match gesture {
                    Gesture::DockSwipe { progress, velocity, .. } => progress.is_finite() && velocity.is_finite(),
                    Gesture::Magnify { amount, .. } => amount.is_finite() && amount.abs() <= 1000.0,
                    Gesture::Rotate { degrees, .. } => degrees.is_finite() && degrees.abs() <= 36000.0,
                    Gesture::SmartMagnify => true,
                },
                WindowInputEvent::Button { .. } | WindowInputEvent::Release => true,
            }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn window_scene_names_allow_localized_labels_but_not_hidden_controls_or_truncation() {
        for name in ["研究 / 会议", "Research 2", &"财".repeat(32)] {
            assert!(valid_scene_name(name));
        }
        for name in [
            "",
            " ",
            "\u{200b}",
            "Before\nAfter",
            "foo\u{202e}bar",
            "a\u{2067}b",
            " 未裁剪",
            &"财".repeat(33),
        ] {
            assert!(!valid_scene_name(name));
        }
    }

    #[test]
    fn window_arrangements_do_not_accept_native_targets_or_unbounded_lists() {
        use serde_json::{from_value, json};
        let a = "1".repeat(32);
        let b = "2".repeat(32);
        for invalid in [
            json!({"kind":"candidates", "pid":17}),
            json!({"kind":"apply_by_app", "id":a, "app":"chosen"}),
            json!({"kind":"arrange", "layout":"halves", "tokens":[a,b], "x":12}),
            json!({"kind":"arrange", "layout":"primary", "tokens":[a,b,a,b,a]}),
            json!({"kind":"arrange", "layout":"grid", "tokens":[{"pid":17}]}),
        ] {
            assert!(from_value::<WindowSceneAction>(invalid).is_err());
        }
        let action = from_value::<WindowSceneAction>(json!({
            "kind":"arrange", "layout":"halves", "tokens":[b,a]
        }))
        .unwrap();
        assert_eq!(
            action,
            WindowSceneAction::Arrange {
                layout: WindowSceneLayout::Halves,
                tokens: vec![b, a],
            }
        );
        let old = json!({"available":true,"scenes":[],"can_undo":false,"applied":0,"adjusted":0,"skipped":0});
        let report = from_value::<WindowSceneReport>(old.clone()).unwrap();
        assert_eq!(serde_json::to_value(report).unwrap(), old);
    }

    #[test]
    fn desktop_presets_keep_native_pixels_and_choose_readable_hidpi_points() {
        use DisplayResolution::*;
        for (resolution, pixels, points, density) in [
            (Fixed800p, (1280, 800), (1280, 800), 1),
            (Fixed1000p, (1600, 1000), (1600, 1000), 1),
            (Fixed1200p, (1920, 1200), (1920, 1200), 1),
            (Fixed1600p, (2560, 1600), (1280, 800), 2),
            (Fixed1800p, (2880, 1800), (1440, 900), 2),
        ] {
            let size = resolution.fixed_size().unwrap();
            assert!(size.valid());
            assert_eq!(size.refresh_hz, 30);
            let mode = size.display_mode(true);
            assert_eq!((mode.pixels, mode.points, mode.density), (pixels, points, density));
            let command = DisplayCommand::Resolution { resolution };
            let wire = serde_json::to_value(command).unwrap();
            assert_eq!(wire["resolution"], format!("fixed_{}p", pixels.1));
            assert_eq!(serde_json::from_value::<DisplayCommand>(wire).unwrap(), command);
        }
        assert!(Follow.fixed_size().is_none());
        assert_eq!(serde_json::to_value(Follow).unwrap(), "follow");
    }

    #[test]
    fn normalized_scroll_units_and_optional_raw_steps_roundtrip_without_notch_conversion() {
        let event = WindowInputEvent::Scroll {
            source: SourceKind::Mouse,
            dx: 0.,
            dy: 3.,
            unit: WindowScrollAmount::Lines,
            phase: ScrollPhase::None,
            wheel_steps: Some(crate::Point { x: 0., y: 1. }),
        };
        let json = serde_json::to_value(&event).unwrap();
        assert_eq!(json["unit"], "lines");
        assert_eq!(serde_json::from_value::<WindowInputEvent>(json.clone()).unwrap(), event);
        let mut without_steps = json;
        without_steps.as_object_mut().unwrap().remove("wheel_steps");
        assert!(matches!(
            serde_json::from_value::<WindowInputEvent>(without_steps).unwrap(),
            WindowInputEvent::Scroll { wheel_steps: None, .. }
        ));
    }
    #[test]
    fn scroll_rejects_nonfinite_or_unbounded_raw_steps() {
        let mut input = WindowInput {
            session_id: "0123456789abcdef0123456789abcdef".into(),
            sequence: 1,
            origin: Boot {
                device_id: DeviceId([1; 32]),
                nonce: [1; 16],
            },
            geometry_revision: 1,
            event: WindowInputEvent::Scroll {
                source: SourceKind::Mouse,
                dx: 0.,
                dy: 3.,
                unit: WindowScrollAmount::Lines,
                phase: ScrollPhase::None,
                wheel_steps: Some(crate::Point { x: 0., y: 1. }),
            },
        };
        assert!(input.valid());
        if let WindowInputEvent::Scroll { wheel_steps, .. } = &mut input.event {
            *wheel_steps = Some(crate::Point { x: f64::NAN, y: 1. });
        }
        assert!(!input.valid());
        if let WindowInputEvent::Scroll { wheel_steps, .. } = &mut input.event {
            *wheel_steps = Some(crate::Point { x: 0., y: 1_000_001. });
        }
        assert!(!input.valid());
    }
    #[test]
    fn negotiated_rate_is_bounded_without_changing_the_viewer_pixels() {
        for (width, height, hz, fps) in [
            (1920, 1200, 0, 30),
            (1920, 1200, 30, 30),
            (2560, 1440, 0, 30),
            (2560, 1440, 60, 60),
            (2560, 1440, 75, 75),
            (2560, 1440, 90, 90),
            (2560, 1440, 120, 120),
            (2560, 1440, 144, 144),
            (2560, 1440, 165, 144),
            (1440, 2560, 165, 144),
            (1920, 1080, 165, 165),
            (1920, 1080, 240, 240),
            (3440, 1440, 144, 100),
            (3840, 2160, 120, 60),
            (2160, 3840, 144, 60),
            (1920, 1080, 50, 50),
        ] {
            let viewer = ViewerSize {
                width,
                height,
                scale: 1.25,
                refresh_hz: hz,
            };
            assert!(viewer.valid());
            let mode = viewer.display_mode(true);
            assert_eq!(mode.pixels, (width, height));
            assert_eq!(mode.video_fps(hz), fps);
            assert!(width.div_ceil(16) * height.div_ceil(16) * fps <= 2_073_600);
        }
    }

    #[test]
    fn delivery_distinguishes_unavailable_and_zero_and_counts_replacements_once() {
        let sample = ViewerSample {
            revision: 1,
            presented_fps_x10: 5,
            receive_to_present_us: Some(4_000),
            dropped: 2,
            ..Default::default()
        };
        let delivery = DeliverySample {
            receive_us: Some(0),
            queue_us: Some(0),
            queue_max_us: Some(0),
            superseded: 2,
            refresh_hz: Some(30),
        };
        let measured = |d| ViewerSample {
            delivery: Some(d),
            ..sample
        };
        assert!(measured(delivery).valid());
        assert!(measured(DeliverySample::default()).valid());
        assert!(
            measured(DeliverySample {
                queue_us: Some(4_000),
                queue_max_us: Some(60_000_000),
                refresh_hz: Some(240),
                ..delivery
            })
            .valid()
        );
        assert!(
            !ViewerSample {
                presented_fps_x10: 0,
                ..measured(delivery)
            }
            .valid()
        );
        for invalid in [
            DeliverySample {
                receive_us: Some(4_001),
                ..delivery
            },
            DeliverySample {
                queue_us: None,
                ..delivery
            },
            DeliverySample {
                queue_max_us: None,
                ..delivery
            },
            DeliverySample {
                queue_us: Some(1),
                ..delivery
            },
            DeliverySample {
                queue_max_us: Some(60_000_001),
                ..delivery
            },
            DeliverySample {
                superseded: 3,
                ..delivery
            },
            DeliverySample {
                refresh_hz: Some(29),
                ..delivery
            },
            DeliverySample {
                refresh_hz: Some(241),
                ..delivery
            },
        ] {
            assert!(!measured(invalid).valid(), "{invalid:?}");
        }
    }

    #[test]
    fn capture_means_require_fresh_evidence_and_a_possible_gap_distribution() {
        let idle = CaptureSample {
            repeat_fps_x10: 40,
            ..Default::default()
        };
        assert!(idle.valid());
        assert!(
            !CaptureSample {
                callback_us: Some(0),
                ..idle
            }
            .valid()
        );
        let live = CaptureSample {
            panel_hz: Some(60),
            fresh_fps_x10: 601,
            submitted_fps_x10: 595,
            callback_us: Some(0),
            ..Default::default()
        };
        assert!(live.valid(), "a first timestamp need not have a predecessor");
        let cadence = |intervals, gaps_over_25ms, interval_us| CaptureSample {
            intervals,
            gaps_over_25ms,
            interval_us,
            ..live
        };
        assert!(cadence(1, 0, Some(25_000)).valid());
        assert!(cadence(1, 1, Some(25_001)).valid());
        assert!(cadence(1, 1, Some(125_000)).valid());
        assert!(cadence(2, 1, Some(25_000)).valid());
        assert!(cadence(3, 1, Some(8_334)).valid());
        for invalid in [
            cadence(0, 0, Some(1)),
            cadence(1, 0, None),
            cadence(1, 0, Some(0)),
            cadence(1, 0, Some(25_001)),
            cadence(1, 1, Some(25_000)),
            cadence(1, 1, Some(125_001)),
            cadence(1, 2, Some(33_333)),
            cadence(2, 1, Some(75_001)),
            cadence(3, 1, Some(8_333)),
            cadence(u32::MAX, u32::MAX, Some(33_333)),
            CaptureSample {
                fresh_fps_x10: 0,
                callback_us: None,
                ..cadence(1, 0, Some(16_667))
            },
            CaptureSample {
                panel_hz: Some(0),
                ..live
            },
            CaptureSample {
                panel_hz: Some(MAX_VIDEO_FPS + 1),
                ..live
            },
            CaptureSample {
                fresh_fps_x10: u32::MAX,
                ..live
            },
            CaptureSample {
                submitted_fps_x10: u32::MAX,
                ..idle
            },
            CaptureSample {
                repeat_fps_x10: u32::MAX,
                ..live
            },
            CaptureSample {
                callback_us: Some(u32::MAX),
                ..live
            },
        ] {
            assert!(!invalid.valid(), "{invalid:?}");
        }
    }

    #[test]
    fn a_legacy_viewer_keeps_the_exact_original_wire_shape() {
        let legacy = serde_json::json!({"width":2560,"height":1440,"scale":1.25});
        let old = serde_json::from_value::<ViewerSize>(legacy.clone()).unwrap();
        assert_eq!(old.refresh_hz, 0);
        let modern = ViewerSize { refresh_hz: 144, ..old };
        assert_eq!(serde_json::to_value(modern.for_peer(false)).unwrap(), legacy);
        assert_eq!(serde_json::to_value(modern.for_peer(true)).unwrap()["refresh_hz"], 144);
        for refresh_hz in [1, 29, 241, u32::MAX] {
            assert!(!ViewerSize { refresh_hz, ..old }.valid());
        }
    }

    #[test]
    fn extended_display_is_never_scaled_by_a_fraction() {
        let viewer = |width, height, scale| ViewerSize {
            width,
            height,
            scale,
            refresh_hz: 0,
        };
        assert_eq!(screen_points(viewer(2560, 1440, 1.0)), (2560, 1440));
        // A 2K monitor at 125 %, full screen under the 44 px viewer toolbar.
        assert_eq!(screen_points(viewer(2560, 1385, 1.25)), (2560, 1384));
        assert_eq!(screen_points(viewer(2560, 1440, 1.5)), (1280, 720));
        assert_eq!(screen_points(viewer(3840, 2160, 1.5)), (1920, 1080));
        assert_eq!(screen_points(viewer(3840, 2160, 2.0)), (1920, 1080));
        assert_eq!(screen_points(viewer(5120, 2880, 2.5)), (1920, 1080));
        assert_eq!(screen_points(viewer(300, 200, 1.0)), (640, 427));
        assert_eq!(screen_points(viewer(8000, 5000, 1.0)), (3642, 2276));
        // Capture has the same dimensions as the chosen backing store.
        for (width, height, scale) in [
            (2560, 1385, 1.25),
            (1601, 901, 1.0),
            (3840, 2160, 1.75),
            (2879, 1619, 1.5),
        ] {
            let points = screen_points(viewer(width, height, scale));
            let encoded = encode_size(points, Some(viewer(width, height, scale)));
            let density = if scale >= 1.4 { 2 } else { 1 };
            assert_eq!(
                encoded,
                (points.0 * density, points.1 * density),
                "{width}×{height} at {scale}"
            );
        }
    }
    #[test]
    fn flexible_video_preserves_portrait_ultrawide_and_small_window_aspects() {
        let mode = |width, height, scale| {
            ViewerSize {
                width,
                height,
                scale,
                refresh_hz: 0,
            }
            .display_mode(true)
        };
        for (width, height, scale) in [
            (1920, 1080, 1.0),
            (2560, 1440, 1.25),
            (3440, 1440, 1.25),
            (2160, 3840, 2.0),
            (3840, 2160, 1.5),
            (4096, 1440, 1.0),
            (1080, 1920, 1.5),
        ] {
            let m = mode(width, height, scale);
            assert_eq!(m.pixels, (width, height));
            assert_eq!((m.points.0 * m.density, m.points.1 * m.density), m.pixels);
        }
        assert_eq!(mode(5120, 1440, 1.0).pixels, (4096, 1152));
        assert_eq!(mode(7680, 4320, 2.0).pixels, MAX_VIDEO);
        assert_eq!(mode(480, 270, 1.25).pixels, (480, 270));
        let portrait = ViewerSize {
            width: 2160,
            height: 3840,
            scale: 2.0,
            refresh_hz: 0,
        };
        assert_eq!(portrait.display_mode(false).pixels, (1214, 2160));
        for flexible in [true, false] {
            for width in [1, 31, 320, 639, 640, 1080, 1511, 2160, 3840, 4096, 5120, 16384] {
                for height in [1, 399, 400, 801, 1440, 2160, 3440, 4096, 16384] {
                    let m = ViewerSize {
                        width,
                        height,
                        scale: 1.75,
                        refresh_hz: 0,
                    }
                    .display_mode(flexible);
                    let (w, h) = m.pixels;
                    assert!(w >= 2 && h >= 2 && w % 2 == 0 && h % 2 == 0);
                    assert!(w <= MAX_VIDEO_EDGE && h <= MAX_VIDEO_EDGE && w * h <= MAX_VIDEO.0 * MAX_VIDEO.1);
                    assert!(flexible || (w <= MAX_VIDEO.0 && h <= MAX_VIDEO.1));
                    assert!(m.points.0 >= 640 && m.points.1 >= 400);
                    assert!(w <= width.max(2) && h <= height.max(2));
                }
            }
        }
    }
    #[test]
    fn encode_size_matches_viewer_pixels_and_stays_even_and_bounded() {
        let viewer = |width, height, scale| {
            Some(ViewerSize {
                width,
                height,
                scale,
                refresh_hz: 0,
            })
        };
        assert_eq!(encode_size((1600, 900), None), (1600, 900));
        assert_eq!(encode_size((1707, 960), viewer(2560, 1440, 1.5)), (2560, 1438));
        assert_eq!(encode_size((1920, 1080), viewer(3840, 2160, 2.0)), (3840, 2160));
        assert_eq!(encode_size((2560, 1440), viewer(5120, 2880, 1.0)), MAX_VIDEO);
        assert_eq!(encode_size((1920, 1080), viewer(1280, 720, 1.0)), (1280, 720));
        let (w, h) = encode_size((3840, 2160), viewer(7680, 4320, 2.0));
        assert!(w <= MAX_VIDEO.0 && h <= MAX_VIDEO.1 && w % 2 == 0 && h % 2 == 0);
        assert!(
            !ViewerSize {
                width: 0,
                height: 10,
                scale: 1.0,
                refresh_hz: 0,
            }
            .valid()
        );
        assert!(
            !ViewerSize {
                width: 10,
                height: 10,
                scale: f64::NAN,
                refresh_hz: 0,
            }
            .valid()
        );
        assert!(
            ViewerSize {
                width: 1920,
                height: 1080,
                scale: 1.25,
                refresh_hz: 0,
            }
            .valid()
        );
    }
    #[test]
    fn session_names_and_geometry_reject_unbounded_or_nonfinite_values() {
        assert!(valid_session_id("0123456789abcdef0123456789abcdef"));
        assert!(!valid_session_id("../0123456789abcdef0123456789ab"));
        let mut rect = WindowRect {
            x: -100.,
            y: 10.,
            width: 640.,
            height: 480.,
        };
        assert!(rect.valid());
        rect.width = f64::NAN;
        assert!(!rect.valid());
        rect.width = 0.;
        assert!(!rect.valid());
    }
}

mod device_key {
    use super::*;
    pub fn serialize<S: serde::Serializer>(id: &DeviceId, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&id.to_hex())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<DeviceId, D::Error> {
        let text = String::deserialize(deserializer)?;
        if text.len() != 64 {
            return Err(serde::de::Error::custom("invalid device key"));
        }
        let mut bytes = [0u8; 32];
        for (i, chunk) in text.as_bytes().as_chunks::<2>().0.iter().enumerate() {
            let value = std::str::from_utf8(chunk)
                .ok()
                .and_then(|s| u8::from_str_radix(s, 16).ok())
                .ok_or_else(|| serde::de::Error::custom("invalid device key"))?;
            bytes[i] = value;
        }
        Ok(DeviceId(bytes))
    }
}
