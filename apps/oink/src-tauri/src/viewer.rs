//! A native viewer owns exactly one remote session and a narrow IPC surface.
use crate::native_viewer::{self, NativeViewer};
use oink_agent::api::{AgentApi, ApiError};
use oink_foundation::window_share::{
    DisplayCommand, DisplayPerformance, DisplayResolution, MAX_VIDEO_FPS, PresentedPoint, ViewerSample, ViewerSize,
    WindowDirection, WindowRect, WindowSession, WindowState, WindowSurface,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Emitter, EventTarget, Manager, WebviewWindow};

#[derive(Default)]
pub(crate) struct Viewers {
    next: AtomicU64,
    entries: Mutex<HashMap<String, Entry>>,
    retired: Mutex<VecDeque<(oink_foundation::DeviceId, String)>>,
}

impl Viewers {
    /// Remove the entry and retire its offer in the same critical section
    /// as `update`, so a pending snapshot cannot recreate a closed viewer.
    fn retire(&self, label: &str) -> Option<Entry> {
        let mut entries = self.entries.lock().unwrap();
        let entry = entries.remove(label)?;
        self.remember(&entry.session);
        Some(entry)
    }

    /// Always called with the entries lock held, including when the terminal
    /// snapshot beat the first offer or a queued constructor.
    fn remember(&self, session: &WindowSession) {
        let mut retired = self.retired.lock().unwrap();
        retired.push_back((session.peer, session.id.clone()));
        if retired.len() > 128 {
            retired.pop_front();
        }
    }
}

/// A resize may supersede another resize, but a quick restore must not
/// swallow the release of any keys or buttons held when focus was lost.
#[derive(Default)]
struct SurfaceUpdates {
    sequence: u64,
    release_pending: bool,
}

impl SurfaceUpdates {
    fn schedule(&mut self, interactive: bool) -> u64 {
        self.sequence = self.sequence.wrapping_add(1);
        self.release_pending |= !interactive;
        self.sequence
    }

    fn claim(&mut self, sequence: u64) -> Option<bool> {
        (sequence == self.sequence).then(|| std::mem::take(&mut self.release_pending))
    }
}

/// One epoch per page attachment or source selection. Bounds from an older
/// page, or measured before a selection, cannot change the transport back.
#[derive(Default)]
struct Controls {
    attachment: u64,
    epoch: u64,
    sequence: u64,
    pending: Option<DisplayResolution>,
    /// Stored per-Mac preference, only until this attachment's first bounds.
    initial: Option<DisplayResolution>,
    revealed: bool,
    show: Option<bool>,
}

impl Controls {
    fn advance(&mut self) {
        self.epoch += 1;
        self.sequence = 0;
    }

    fn accept(&mut self, epoch: u64, sequence: u64) -> bool {
        if epoch != self.epoch || sequence <= self.sequence {
            return false;
        }
        self.sequence = sequence;
        self.pending = None;
        self.initial = None;
        true
    }
}

#[derive(Clone, Debug, Serialize)]
struct ResolutionRequest {
    session_id: String,
    generation: u32,
    epoch: u64,
    resolution: DisplayResolution,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DisplayReport {
    visible: bool,
    resolution: DisplayResolution,
    // Confirmation after the session becomes Ready must not be suppressed
    // by an identical report sent while the source was still connecting.
    state: WindowState,
    epoch: u64,
}

fn transport_epoch(session: &WindowSession) -> u32 {
    session
        .workspace
        .as_ref()
        .map_or(0, |workspace| workspace.transport_epoch)
}

struct Presentation {
    source: PlaybackSource,
    revision: u64,
    window: (Instant, u64),
    points: Vec<PresentedPoint>,
}

struct Entry {
    session: WindowSession,
    generation: u32,
    bounds: Option<ContentBounds>,
    last_rect: Option<WindowRect>,
    closing: bool,
    /// Withdraw input while the agent decides a transport failure, even before its next snapshot.
    interrupted: bool,
    surfaces: SurfaceUpdates,
    sending: Arc<Mutex<()>>,
    /// The picture-area size last reported to the source's extended display.
    sent_size: Option<ViewerSize>,
    controls: Controls,
    reported: Option<DisplayReport>,
    /// Only a measured, visible client can supply playback feedback. A
    /// hide/restore invalidates feedback still waiting for a blocking worker.
    visible_since: Option<Instant>,
    last_playback: Option<Instant>,
    playback_pending: bool,
    presenting: bool,
    presentations: VecDeque<Presentation>,
    /// Reported by the monitor hosting the viewer, independent of the picture size.
    refresh_hz: u32,
    #[cfg(windows)]
    display_watch: Option<tokio::sync::oneshot::Sender<()>>,
    /// Receives and presents the stream natively instead of the page.
    native: Option<NativeViewer>,
    /// A native start is in flight; a second attach must not start another.
    native_starting: bool,
    /// A retained native viewer can answer while WebView2 is minimized.
    resume_native: bool,
    language: Option<oink_agent::config::UiLanguage>,
    /// Dropping the sender stops edge detection on exit or window destruction.
    #[cfg(windows)]
    toolbar_watch: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Entry {
    fn new(session: WindowSession) -> Self {
        Self {
            session,
            generation: 0,
            bounds: None,
            last_rect: None,
            closing: false,
            interrupted: false,
            surfaces: SurfaceUpdates::default(),
            sending: Arc::new(Mutex::new(())),
            sent_size: None,
            controls: Controls::default(),
            reported: None,
            visible_since: None,
            last_playback: None,
            playback_pending: false,
            presenting: false,
            presentations: VecDeque::new(),
            refresh_hz: 0,
            #[cfg(windows)]
            display_watch: None,
            native: None,
            native_starting: false,
            resume_native: false,
            language: None,
            #[cfg(windows)]
            toolbar_watch: None,
        }
    }

    fn live(&self) -> bool {
        self.generation != 0
            && !self.closing
            && !matches!(self.session.state, WindowState::Closed | WindowState::Failed)
    }

    fn active(&self) -> bool {
        self.live() && !self.interrupted && self.session.state != WindowState::Reconnecting
    }

    fn owns_transport(&self, generation: u32, epoch: u32) -> bool {
        self.live()
            && self.generation == generation
            && transport_epoch(&self.session) == epoch
            && self.session.state != WindowState::Reconnecting
    }

    fn accepts_answer(&self, generation: u32, epoch: u32, native: bool) -> bool {
        self.owns_transport(generation, epoch)
            && !self.interrupted
            && self.session.state == WindowState::Connecting
            && self.session.offer_sdp.is_some()
            && (self.controls.attachment != 0 || (native && self.resume_native))
            && self.native.is_none()
            && self.native_starting == native
    }

    fn native_resume(&self) -> Option<(u32, u32)> {
        let epoch = transport_epoch(&self.session);
        (self.resume_native
            && self.active()
            && epoch > 1
            && self.session.state == WindowState::Connecting
            && self.session.offer_sdp.is_some()
            && self.controls.attachment == 0
            && !self.native_starting
            && self.native.is_none())
        .then_some((self.generation, epoch))
    }

    /// The window generation survives a link loss. The media epoch does not.
    /// A replayed offer or late snapshot cannot reopen a retired receiver.
    fn update(&mut self, next: &WindowSession) -> bool {
        use WindowState::{Closed, Connecting, Failed, Ready, Reconnecting};
        let epoch = transport_epoch(&self.session);
        let incoming = transport_epoch(next);
        let terminal = matches!(next.state, Closed | Failed);
        if next.id != self.session.id
            || next.peer != self.session.peer
            || next.direction != self.session.direction
            || matches!(self.session.state, Closed | Failed)
            || (incoming != 0 && incoming < epoch)
        {
            return false;
        }
        if !terminal
            && (self.closing
                || (epoch == 0) != (incoming == 0)
                || next.geometry.revision < self.session.geometry.revision)
        {
            return false;
        }
        let valid = match next.state {
            Reconnecting => incoming != 0 && (incoming > epoch || self.session.state == Reconnecting),
            Connecting if incoming > epoch || self.session.state == Reconnecting => {
                next.offer_sdp.is_some() && next.geometry.revision > self.session.geometry.revision
            }
            Connecting => self.session.state == Connecting && next.offer_sdp == self.session.offer_sdp,
            Ready => {
                incoming == epoch
                    && self.session.state != Reconnecting
                    // An unanchored snapshot queued before the seed cannot
                    // remove a later RTP anchor or replace it in place.
                    && (next.geometry.revision > self.session.geometry.revision
                        || self.session.geometry.rtp_timestamp.is_none()
                        || next.geometry == self.session.geometry)
            }
            Closed | Failed => true,
        };
        if !valid {
            return false;
        }
        if self.session.state == Reconnecting && next.state == Connecting {
            // A page may have loaded during retention with no receiver.
            self.controls.attachment = 0;
        }
        if terminal || incoming != epoch {
            // Keep the real HWND, toolbar, last client measurement and selected
            // resolution. Invalidate every authority derived from old media.
            self.controls.advance();
            self.controls.attachment = 0;
            self.controls.show = None;
            self.controls.pending = None;
            self.controls.initial = None;
            self.interrupted = false;
            self.surfaces.schedule(false);
            if let Some(bounds) = &mut self.bounds {
                bounds.media_ready = false;
            }
            self.reported = None;
            self.sent_size = None;
            self.visible_since = None;
            self.last_playback = None;
            self.presentations.clear();
            self.resume_native = !terminal && (self.native.is_some() || self.native_starting || self.resume_native);
            self.native_starting = false;
            if let Some(native) = self.native.take() {
                native.close();
            }
            #[cfg(windows)]
            {
                self.display_watch = None;
                if terminal {
                    self.toolbar_watch = None;
                }
            }
        }
        self.session = next.clone();
        true
    }

    fn controlled(&self) -> bool {
        self.active() && self.session.display && self.session.workspace.is_some()
    }

    fn enhanced(&self) -> bool {
        self.session.display
            && self
                .session
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.enhanced)
    }

    #[cfg(windows)]
    fn watches_monitor(&self) -> bool {
        // Native delivery statistics need the real monitor clock even for a
        // fixed 30 fps preset. Moving a window need not change its pixel size.
        self.active()
            && self.session.display
            && self
                .bounds
                .is_some_and(|bounds| bounds.transport == DisplayResolution::Follow || self.enhanced())
    }

    fn can_pin(&self, generation: u32, epoch: u32) -> bool {
        self.owns_transport(generation, epoch)
            && self.session.display
            && self.session.direction == WindowDirection::Viewer
            && self.controls.revealed
            && self.controls.attachment != 0
            && self.input_authorized()
    }

    fn performance_available(&self, generation: u32) -> bool {
        self.generation == generation
            && self.session.direction == WindowDirection::Viewer
            && self.enhanced()
            && self.input_authorized()
            && self.controls.revealed
            && self.controls.attachment != 0
            && !self.native_starting
            && self
                .session
                .workspace
                .as_ref()
                .is_some_and(|workspace| workspace.visible)
            && self.visible_since.is_some()
    }

    fn playback_window(&self, generation: u32, revision: u64, source: PlaybackSource) -> Option<(Instant, u64)> {
        let bounds = self.bounds?;
        let geometry = self.session.geometry;
        if !self.performance_available(generation)
            || geometry.rtp_timestamp.is_none()
            || geometry.revision != revision
            || bounds.geometry_revision != revision
            || bounds.control_epoch != self.controls.epoch
        {
            return None;
        }
        let matches = match (source, &self.native) {
            // The native swap chain, not a JS acknowledgement of its first
            // frame, is authoritative for timing. Never relax the input gate.
            (PlaybackSource::Native { epoch, since }, Some(native)) => {
                epoch == transport_epoch(&self.session) && native.presenting(epoch, since, revision)
            }
            (PlaybackSource::Page { epoch, width, height }, None) => {
                epoch == bounds.control_epoch
                    && (width, height) == (geometry.width, geometry.height)
                    && (bounds.media_ready || bounds.overlay_height > 0.)
            }
            _ => false,
        };
        matches.then_some((self.visible_since?, bounds.control_epoch))
    }

    fn startup_preference(&self, generation: u32, attachment: u64) -> Option<DisplayResolution> {
        (self.active()
            && self.enhanced()
            && self.generation == generation
            && self.session.state == WindowState::Connecting
            && self.session.offer_sdp.is_some()
            && !self.native_starting
            && self.native.is_none()
            && self.bounds.is_none()
            && self.controls.epoch == attachment
            && self.controls.pending.is_none())
        .then_some(self.controls.initial)
        .flatten()
    }

    fn display_report(&self, visible: bool) -> Option<DisplayReport> {
        if !self.active() || !self.session.display || !self.controls.revealed {
            return None;
        }
        let workspace = self.session.workspace.as_ref()?;
        // Initially wait for the viewer's stored selection. If Windows has
        // minimized the window before the first bounds, report that now and
        // allow a subsequent restore even while the page is still suspended.
        let (resolution, epoch) = match self.bounds {
            Some(bounds) => (bounds.transport, bounds.control_epoch),
            None if !visible || !workspace.visible || self.reported.is_some() => {
                (self.controls.initial.unwrap_or(workspace.resolution), 0)
            }
            None => return None,
        };
        Some(DisplayReport {
            visible,
            resolution,
            state: self.session.state,
            epoch,
        })
    }

    fn input_authorized(&self) -> bool {
        self.active()
            && self.session.state == WindowState::Ready
            && self.session.workspace.as_ref().is_none_or(|workspace| {
                workspace.visible
                    && self
                        .reported
                        .is_some_and(|sent| sent.visible && sent.state == WindowState::Ready)
            })
    }

    fn needs_report(&self, report: DisplayReport) -> bool {
        self.reported != Some(report) && self.display_report(report.visible) == Some(report)
    }

    fn resolution_request(&self) -> Option<ResolutionRequest> {
        self.controls
            .pending
            .filter(|_| self.controlled())
            .map(|resolution| ResolutionRequest {
                session_id: self.session.id.clone(),
                generation: self.generation,
                epoch: self.controls.epoch,
                resolution,
            })
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ContentBounds {
    rect: WindowRect,
    viewport_width: f64,
    viewport_height: f64,
    geometry_revision: u64,
    media_ready: bool,
    /// The video stage (the whole picture area) in CSS pixels.
    stage_width: f64,
    stage_height: f64,
    /// Full-screen controls overlaying the stage, in CSS pixels.
    #[serde(default)]
    overlay_height: f64,
    /// A page must explicitly opt in to changing the Mac's desktop as it resizes.
    #[serde(default)]
    transport: DisplayResolution,
    #[serde(default)]
    control_epoch: u64,
    #[serde(default)]
    sequence: u64,
}

/// Frames the viewer page actually presented in one sampling window.
#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PresentedRate {
    revision: u64,
    control_epoch: u64,
    window_ms: f64,
    presented_frames: u64,
    dropped_frames: u64,
    width: u32,
    height: u32,
}
impl PresentedRate {
    fn valid(self) -> bool {
        self.window_ms.is_finite()
            && (100.0..=600_000.0).contains(&self.window_ms)
            // No display presents faster than 1000 Hz; anything above is not a measurement.
            && self.presented_frames as f64 <= self.window_ms
            && self.dropped_frames <= 1_000_000
            && self.width <= 16_384
            && self.height <= 16_384
    }
    fn fps(self) -> f64 {
        self.presented_frames as f64 * 1000.0 / self.window_ms
    }

    fn sample(self) -> ViewerSample {
        // Frame callbacks cannot measure the native decode, swap-chain or
        // network stages. A low delivered rate alone isn't playback pressure.
        ViewerSample {
            revision: self.revision,
            presented_fps_x10: (self.fps() * 10.).round() as u32,
            dropped: self.dropped_frames as u32,
            ..ViewerSample::default()
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Attached {
    session: WindowSession,
    language: oink_agent::config::UiLanguage,
    pinned: bool,
    fullscreen: bool,
    /// Present when this window shows the stream natively and has answered the
    /// offer itself: the page must not open its own receiver.
    native: Option<native_viewer::Status>,
    control_epoch: u64,
    resolution_request: Option<ResolutionRequest>,
}

fn invalid(message: &str) -> ApiError {
    ApiError::InvalidState {
        message: message.into(),
    }
}
fn api(app: &AppHandle) -> Result<Arc<dyn AgentApi>, ApiError> {
    app.state::<crate::app::Backend>()
        .api
        .clone()
        .ok_or_else(|| ApiError::Unavailable {
            message: "backend unavailable".into(),
        })
}

pub(crate) fn registered(app: &AppHandle, label: &str) -> bool {
    app.state::<Viewers>().entries.lock().unwrap().contains_key(label)
}

pub(crate) fn allows_command(command: &str) -> bool {
    matches!(
        command,
        "viewer_attach"
            | "viewer_answer"
            | "viewer_interrupted"
            | "viewer_bounds"
            | "viewer_stop"
            | "viewer_fullscreen"
            | "viewer_pin"
            | "viewer_minimize"
            | "viewer_stats"
            | "viewer_performance"
            | "shell_ready"
            | "shell_close"
            | "frontend_error"
    )
}

fn session(app: &AppHandle, window: &WebviewWindow, generation: u32) -> Result<WindowSession, ApiError> {
    let registry = app.state::<Viewers>();
    let entries = registry.entries.lock().unwrap();
    let entry = entries
        .get(window.label())
        .ok_or_else(|| invalid("unknown viewer window"))?;
    if generation == 0 || entry.generation != generation {
        return Err(invalid("stale viewer generation"));
    }
    Ok(entry.session.clone())
}

pub(crate) fn preparing(app: &AppHandle, label: &str, generation: u32) -> Option<WindowSession> {
    let registry = app.state::<Viewers>();
    let mut entries = registry.entries.lock().unwrap();
    let entry = entries.get_mut(label)?;
    if matches!(entry.session.state, WindowState::Closed | WindowState::Failed) {
        // A terminal event won the race with the queued constructor. There
        // will not be a Destroyed callback to remove this entry.
        registry.remember(&entry.session);
        entries.remove(label);
        return None;
    }
    entry.generation = generation;
    Some(entry.session.clone())
}

pub(crate) fn creation_failed(app: &AppHandle, label: &str) {
    let entry = app.state::<Viewers>().retire(label);
    if let Some(mut entry) = entry
        && let Ok(api) = api(app)
    {
        if let Some(native) = entry.native.take() {
            native.close();
        }
        tauri::async_runtime::spawn_blocking(move || {
            let _ = api.window_share_stop(entry.session.id);
        });
    }
}

/// The owner's latest session includes its terminal state, until another
/// session takes the slot. A missed terminal event must not strand the old
/// receiver. Device lists and transient empty reads are not such a signal.
pub(crate) fn resync(app: &AppHandle, sessions: &[WindowSession]) {
    if sessions.is_empty() {
        return;
    }
    let retired: Vec<_> = app
        .state::<Viewers>()
        .entries
        .lock()
        .unwrap()
        .values()
        .filter(|entry| {
            !matches!(entry.session.state, WindowState::Closed | WindowState::Failed)
                && !sessions
                    .iter()
                    .any(|s| s.id == entry.session.id && s.peer == entry.session.peer)
        })
        .map(|entry| {
            let mut closed = entry.session.clone();
            closed.state = WindowState::Closed;
            closed.offer_sdp = None;
            closed.workspace = None;
            closed.source_display_key = None;
            closed
        })
        .collect();
    for session in retired.iter().chain(sessions) {
        update(app, session);
    }
}

pub(crate) fn update(app: &AppHandle, value: &WindowSession) {
    if value.direction != WindowDirection::Viewer || !oink_foundation::window_share::valid_session_id(&value.id) {
        return;
    }
    // The requesting display waits for the source's offer. A connecting
    // placeholder has no media and must not open a blank native viewer.
    if value.state == WindowState::Connecting && value.offer_sdp.is_none() {
        return;
    }
    let (label, create, native_geometry, resume) = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        if registry
            .retired
            .lock()
            .unwrap()
            .iter()
            .any(|(peer, id)| *peer == value.peer && id == &value.id)
        {
            return;
        }
        if let Some((label, entry)) = entries
            .iter_mut()
            .find(|(_, e)| e.session.id == value.id && e.session.peer == value.peer)
        {
            if !entry.update(value) {
                return;
            }
            (
                label.clone(),
                false,
                entry.native.as_ref().map(NativeViewer::geometry),
                entry.native_resume(),
            )
        } else {
            if matches!(value.state, WindowState::Closed | WindowState::Failed) {
                registry.remember(value);
                return;
            }
            // A ready session without its original offer cannot be attached
            // to a new receiver. Only the offer can create a new viewer.
            if value.state != WindowState::Connecting || transport_epoch(value) > 1 {
                return;
            }
            let label = format!("viewer-{}", registry.next.fetch_add(1, Ordering::Relaxed) + 1);
            entries.insert(label.clone(), Entry::new(value.clone()));
            (label, true, None, None)
        }
    };
    // Outside the registry's lock: a changed status refreshes the surface.
    if let Some(native) = native_geometry {
        native.changed(value.geometry);
    }
    if create {
        crate::shell::open_viewer(app, label.clone());
    }
    let _ = app.emit_to(EventTarget::webview_window(label.clone()), "viewer-session", value);
    let terminal = matches!(value.state, WindowState::Closed | WindowState::Failed);
    crate::app::on_main(app, move |app| {
        // A closed session can leave a status page in the same HWND.
        if terminal
            && let Some(window) = app.get_webview_window(&label)
            && let Err(error) = window.set_always_on_top(false)
        {
            tracing::warn!(%error, "could not unpin the ended viewer");
        }
        refresh_surface(app, &label);
        // Start only for a previously native session on this very window.
        // An earlier page attach owns the start instead, or joins it below.
        if let Some((generation, epoch)) = resume
            && let Some(window) = app.get_webview_window(&label)
        {
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                attach_native(&app, &window, generation, 0, epoch).await;
            });
        }
    });
}

/// The native answer can precede the first bounds. Prime only the saved
/// mode, never infer visibility from the not-yet-revealed viewer. Serialize
/// with real visibility reports so a queued minimize cannot be undone.
fn prime_resolution(
    app: &AppHandle,
    window: &WebviewWindow,
    api: &dyn AgentApi,
    generation: u32,
    attachment: u64,
    sending: Arc<Mutex<()>>,
) {
    let _serial = sending.lock().unwrap();
    let registry = app.state::<Viewers>();
    let (id, resolution, visible) = {
        let entries = registry.entries.lock().unwrap();
        let Some(entry) = entries.get(window.label()) else {
            return;
        };
        let Some(resolution) = entry.startup_preference(generation, attachment) else {
            return;
        };
        let visible = entry.reported.map_or_else(
            || {
                entry
                    .session
                    .workspace
                    .as_ref()
                    .is_some_and(|workspace| workspace.visible)
            },
            |report| report.visible,
        );
        (entry.session.id.clone(), resolution, visible)
    };
    if api.window_display_report(id.clone(), visible, resolution).is_err() {
        return;
    }
    #[cfg(windows)]
    let hz = native_parent(window).and_then(display_hz).unwrap_or(0);
    #[cfg(not(windows))]
    let hz = 0;
    // Follow needs the actual client area. Never send a stand-in fixed size.
    let Some(size) = resolution.fixed_request(hz, true) else {
        return;
    };
    {
        let mut entries = registry.entries.lock().unwrap();
        let Some(entry) = entries
            .get_mut(window.label())
            .filter(|entry| entry.startup_preference(generation, attachment) == Some(resolution))
        else {
            return;
        };
        entry.refresh_hz = hz;
    }
    if let Err(error) = api.window_share_viewer_size(id, size) {
        tracing::debug!(%error, "viewer startup size was not accepted");
    }
}

#[tauri::command]
pub(crate) async fn viewer_attach(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
    initial_resolution: Option<DisplayResolution>,
    transport_epoch: Option<u32>,
) -> Result<Attached, ApiError> {
    let (mut current, attachment, reloading, prime, language) = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let entry = entries
            .get_mut(window.label())
            .filter(|entry| generation != 0 && entry.generation == generation && !entry.closing)
            .ok_or_else(|| invalid("stale viewer generation"))?;
        if let Some(epoch) = transport_epoch
            && (!entry.owns_transport(generation, epoch) || epoch <= 1 || entry.controls.attachment != 0)
        {
            return Err(invalid("stale viewer offer"));
        }
        entry.controls.advance();
        entry.controls.attachment = entry.controls.epoch;
        if let Some(bounds) = &mut entry.bounds {
            bounds.media_ready = false;
            entry.surfaces.schedule(false);
        }
        entry.controls.initial = initial_resolution;
        entry.controls.initial = entry.startup_preference(generation, entry.controls.attachment);
        let prime = entry.controls.initial.map(|_| Arc::clone(&entry.sending));
        (
            entry.session.clone(),
            entry.controls.attachment,
            entry.bounds.is_some(),
            prime,
            entry.language,
        )
    };
    if reloading {
        let label = window.label().to_owned();
        crate::app::on_main(&app, move |app| refresh_surface(app, &label));
    }
    // A new media epoch does not require a second preferences round trip
    // or title change. In particular UI IPC is busy during resubscription.
    let language = if let (Some(_), Some(language)) = (transport_epoch, language) {
        language
    } else {
        let api = api(&app)?;
        let startup = prime.map(|sending| (app.clone(), window.clone(), sending));
        tauri::async_runtime::spawn_blocking(move || {
            if let Some((app, window, sending)) = startup {
                prime_resolution(&app, &window, api.as_ref(), generation, attachment, sending);
            }
            api.ui_preferences().map(|p| p.ui_language)
        })
        .await
        .map_err(|e| ApiError::Internal { message: e.to_string() })??
    };
    if transport_epoch.is_none()
        && current.display
        && let Err(error) = window.set_title(&crate::shell::extended_display_title(
            &current.source_window.app_name,
            language,
        ))
    {
        tracing::warn!(%error, "could not localize extended display title");
    }
    let native = if current.state == WindowState::Reconnecting {
        None
    } else {
        attach_native(&app, &window, generation, attachment, self::transport_epoch(&current)).await
    };
    // A page reload reattaches to the existing native window. Read its state
    // outside the registry lock; a replacement media epoch is not a new window.
    let fullscreen = window.is_fullscreen().unwrap_or(false);
    let pinned = !fullscreen && window.is_always_on_top().unwrap_or(false);
    let registry = app.state::<Viewers>();
    let mut entries = registry.entries.lock().unwrap();
    let entry = entries
        .get_mut(window.label())
        .filter(|entry| entry.generation == generation && !entry.closing)
        .ok_or_else(|| invalid("stale viewer generation"))?;
    // A queued newer session event may have overtaken the very first attach.
    // Return its original identity so the page can process that event, but
    // never pair the retired offer with the new receiver's controls.
    if entry.controls.attachment != attachment {
        if transport_epoch.is_some() || entry.controls.attachment != 0 {
            return Err(invalid("stale viewer attachment"));
        }
        current.offer_sdp = None;
        return Ok(Attached {
            session: current,
            language,
            pinned,
            fullscreen,
            native: None,
            control_epoch: attachment,
            resolution_request: None,
        });
    }
    if native.is_none() && entry.native_starting {
        // A timed-out join cannot grant the same offer to the page. Leave
        // the original start in charge and release this abandoned claim.
        entry.controls.attachment = 0;
        return Err(invalid("native viewer is still starting"));
    }
    entry.language = Some(language);
    if native.is_some() {
        // Ready may have arrived during negotiation, before JS could listen.
        current = entry.session.clone();
    } else if current.state != WindowState::Reconnecting {
        entry.resume_native = false;
    }
    Ok(Attached {
        session: current,
        language,
        pinned,
        fullscreen,
        native,
        control_epoch: entry.controls.epoch,
        resolution_request: entry.resolution_request(),
    })
}

#[cfg(windows)]
fn native_parent(window: &WebviewWindow) -> Option<isize> {
    window.hwnd().ok().map(|hwnd| hwnd.0 as isize)
}
#[cfg(not(windows))]
fn native_parent(_: &WebviewWindow) -> Option<isize> {
    None
}

/// Keep a driver's unknown/default distinct from a measured monitor. Only
/// the video request is capped at 60, not the native presentation clock.
#[cfg(any(windows, test))]
fn monitor_hz(frequency: u32) -> u32 {
    if frequency < 30 { 0 } else { frequency }
}

fn presentation_hz(frequency: u32) -> u32 {
    if (30..=MAX_VIDEO_FPS).contains(&frequency) {
        frequency
    } else {
        0
    }
}

#[cfg(windows)]
fn display_hz(hwnd: isize) -> Option<u32> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        DEVMODEW, DM_DISPLAYFREQUENCY, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
        MONITOR_DEFAULTTONEAREST, MONITORINFOEXW, MonitorFromWindow,
    };
    use windows::core::PCWSTR;
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    let mut mode = DEVMODEW {
        dmSize: size_of::<DEVMODEW>() as u16,
        ..Default::default()
    };
    // SAFETY: read-only queries. Both output structs have their required
    // sizes and live throughout the calls. The device name is owned by info.
    unsafe {
        let monitor = MonitorFromWindow(HWND(hwnd as _), MONITOR_DEFAULTTONEAREST);
        if !GetMonitorInfoW(monitor, std::ptr::from_mut(&mut info).cast()).as_bool()
            || !EnumDisplaySettingsW(PCWSTR(info.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut mode).as_bool()
        {
            return None;
        }
    }
    Some(if mode.dmFields.contains(DM_DISPLAYFREQUENCY) {
        monitor_hz(mode.dmDisplayFrequency)
    } else {
        0
    })
}

/// Moving between equally sized displays and changing refresh in Windows
/// need not cause a resize or DPI event. Sample outside the UI and media
/// threads, including when the page has taken over playback.
#[cfg(windows)]
fn watch_display(app: &AppHandle, label: &str, generation: u32, hwnd: isize) {
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let Some(entry) = entries
            .get_mut(label)
            .filter(|entry| entry.generation == generation && entry.watches_monitor() && entry.display_watch.is_none())
        else {
            return;
        };
        entry.display_watch = Some(stop);
    }
    let app = app.clone();
    let label = label.to_owned();
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(1));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = &mut stopped => return,
                _ = interval.tick() => {}
            }
            let sample = tauri::async_runtime::spawn_blocking(move || display_hz(hwnd)).await;
            {
                let registry = app.state::<Viewers>();
                let mut entries = registry.entries.lock().unwrap();
                let Some(entry) = entries.get_mut(&label).filter(|entry| {
                    entry.generation == generation && entry.display_watch.is_some() && entry.watches_monitor()
                }) else {
                    return;
                };
                // Retain the previous reading through transient monitor changes.
                let Ok(Some(hz)) = sample else { continue };
                if hz == entry.refresh_hz {
                    continue;
                }
                entry.refresh_hz = hz;
                tracing::info!(view = %label, refresh_hz = hz, "viewer monitor refresh changed");
            }
            let current = label.clone();
            crate::app::on_main(&app, move |app| refresh_surface(app, &current));
        }
    });
}

/// How long a second attach waits for a native start that is already in flight.
const NATIVE_START_PATIENCE: std::time::Duration = std::time::Duration::from_secs(20);

/// Starts native presentation for a session that is still waiting for its
/// answer, or reports the one already running. `None` leaves the stream to
/// the page; nothing has been answered natively in that case.
async fn attach_native(
    app: &AppHandle,
    window: &WebviewWindow,
    generation: u32,
    attachment: u64,
    epoch: u32,
) -> Option<native_viewer::Status> {
    let label = window.label().to_owned();
    let waiting_since = std::time::Instant::now();
    let mut joining = false;
    let session = loop {
        {
            let registry = app.state::<Viewers>();
            let mut entries = registry.entries.lock().unwrap();
            let entry = entries.get_mut(&label).filter(|entry| {
                entry.owns_transport(generation, epoch)
                    && entry.controls.attachment == attachment
                    && (attachment != 0 || entry.native_resume().is_some())
            })?;
            if let Some(native) = &entry.native {
                return Some(native.status());
            }
            if !entry.native_starting {
                if joining
                    || entry.interrupted
                    || !native_viewer::allowed()
                    || !entry.session.display
                    || entry.session.state != WindowState::Connecting
                    || entry.session.offer_sdp.is_none()
                {
                    return None;
                }
                entry.native_starting = true;
                break entry.session.clone();
            }
        }
        // The native owner or a reloaded page already started this receiver.
        // Share its result (including page fallback); never answer twice.
        joining = true;
        if waiting_since.elapsed() >= NATIVE_START_PATIENCE {
            return None;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    };
    let started = start_native(app, window, &label, generation, &session).await;
    let (status, installed) = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let entry = entries.get_mut(&label).filter(|entry| {
            entry.owns_transport(generation, transport_epoch(&session)) && entry.session.id == session.id
        });
        match (started, entry) {
            (Ok(native), Some(entry)) => {
                entry.native_starting = false;
                let follow = (native.geometry(), entry.session.geometry);
                let status = native.status();
                entry.native = Some(native);
                (Some(status), Some(follow))
            }
            (Ok(native), None) => {
                // The window or this transport ended while the pipeline started.
                native.close();
                (None, None)
            }
            (Err(error), entry) => {
                if let Some(entry) = entry {
                    entry.native_starting = false;
                    entry.resume_native = false;
                }
                tracing::info!(view = %label, error = %format!("{error:#}"),
                    "extended display is shown by the page; native presentation did not start");
                (None, None)
            }
        }
    };
    if let Some((native, geometry)) = installed {
        // The session may have moved on while the pipeline started, and the
        // page may have published its picture area before there was a picture.
        native.changed(geometry);
        native.armed();
        crate::app::on_main(app, move |app| refresh_surface(app, &label));
    }
    status
}

/// Creates the picture window and the pipeline, answers the offer natively
/// and delivers the answer. Any failure leaves the offer unanswered.
async fn start_native(
    app: &AppHandle,
    window: &WebviewWindow,
    label: &str,
    generation: u32,
    current: &WindowSession,
) -> anyhow::Result<NativeViewer> {
    use anyhow::Context;
    let parent = native_parent(window).context("the viewer has no native window")?;
    let offer = current.offer_sdp.as_deref().context("the session has no offer")?;
    // The picture window belongs to the viewer window's thread; everything
    // after it must run elsewhere so that thread keeps answering messages.
    let (created, picture) = tokio::sync::oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = created.send(oink_present::Window::create(parent));
    })?;
    let picture = picture.await.context("the viewer window closed")??;
    let epoch = transport_epoch(current);
    let (native, answer) = NativeViewer::start(app, label, generation, picture, current.geometry, offer, epoch).await?;
    if let Err(error) = deliver_answer(app.clone(), label.to_owned(), generation, epoch, true, answer).await {
        native.close();
        return Err(anyhow::anyhow!("the native answer could not be delivered: {error:?}"));
    }
    Ok(native)
}

async fn deliver_answer(
    app: AppHandle,
    label: String,
    generation: u32,
    epoch: u32,
    native: bool,
    sdp: String,
) -> Result<(), ApiError> {
    if sdp.len() > oink_foundation::window_share::MAX_SDP_BYTES {
        return Err(invalid("answer exceeds the session limit"));
    }
    tauri::async_runtime::spawn_blocking(move || {
        let id = app
            .state::<Viewers>()
            .entries
            .lock()
            .unwrap()
            .get(&label)
            .filter(|entry| entry.accepts_answer(generation, epoch, native))
            .map(|entry| entry.session.id.clone())
            .ok_or_else(|| invalid("stale viewer answer"))?;
        let api = api(&app)?;
        if epoch == 0 {
            api.window_share_answer(id, sdp)
        } else {
            api.window_share_resume_answer(id, epoch, sdp)
        }
    })
    .await
    .map_err(|e| ApiError::Internal { message: e.to_string() })?
}

#[tauri::command]
pub(crate) async fn viewer_answer(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
    transport_epoch: Option<u32>,
    sdp: String,
) -> Result<(), ApiError> {
    deliver_answer(
        app,
        window.label().to_owned(),
        generation,
        transport_epoch.unwrap_or(0),
        false,
        sdp,
    )
    .await
}

/// Only the owner of this receiver can report a transport failure. The
/// agent, not the renderer, decides whether the paired session can resume.
fn begin_interruption(
    app: &AppHandle,
    label: &str,
    generation: u32,
    epoch: u32,
    native: bool,
) -> Result<String, ApiError> {
    let id = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let entry = entries
            .get_mut(label)
            .filter(|entry| {
                epoch != 0
                    && entry.owns_transport(generation, epoch)
                    && !entry.interrupted
                    && (entry.controls.attachment != 0 || native)
                    && (entry.native.is_some() || entry.native_starting) == native
            })
            .ok_or_else(|| invalid("stale viewer interruption"))?;
        entry.interrupted = true;
        entry.surfaces.schedule(false);
        entry.session.id.clone()
    };
    let label = label.to_owned();
    crate::app::on_main(app, move |app| refresh_surface(app, &label));
    Ok(id)
}

pub(crate) fn interrupted(app: &AppHandle, label: &str, generation: u32, epoch: u32) {
    let Ok(id) = begin_interruption(app, label, generation, epoch, true) else {
        return;
    };
    let app = app.clone();
    let label = label.to_owned();
    tauri::async_runtime::spawn_blocking(move || {
        if let Err(error) = api(&app).and_then(|api| api.window_share_interrupted(id, epoch)) {
            let native = app
                .state::<Viewers>()
                .entries
                .lock()
                .unwrap()
                .get(&label)
                .filter(|entry| entry.owns_transport(generation, epoch))
                .and_then(|entry| entry.native.as_ref().map(NativeViewer::geometry));
            if let Some(native) = native {
                native.fail(error.to_string());
            }
        }
    });
}

#[tauri::command]
pub(crate) async fn viewer_interrupted(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
    transport_epoch: u32,
) -> Result<(), ApiError> {
    let id = match begin_interruption(&app, window.label(), generation, transport_epoch, false) {
        Ok(id) => id,
        Err(error) => {
            // The W0 event may have won the race into the registry while
            // WebView2 still has the old track's ended callback queued.
            let current = session(&app, &window, generation)?;
            if transport_epoch > 0 && self::transport_epoch(&current) > transport_epoch {
                return Ok(());
            }
            return Err(error);
        }
    };
    tauri::async_runtime::spawn_blocking(move || api(&app)?.window_share_interrupted(id, transport_epoch))
        .await
        .map_err(|e| ApiError::Internal { message: e.to_string() })?
}

#[tauri::command]
pub(crate) fn viewer_bounds(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
    bounds: ContentBounds,
) -> Result<(), ApiError> {
    if !valid_bounds(bounds) {
        return Err(invalid("invalid viewer content rectangle"));
    }
    {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let entry = entries
            .get_mut(window.label())
            .ok_or_else(|| invalid("viewer was closed"))?;
        if generation == 0 || entry.generation != generation {
            return Err(invalid("stale viewer generation"));
        }
        if !entry.active() || !entry.controls.accept(bounds.control_epoch, bounds.sequence) {
            return Err(invalid("stale viewer bounds"));
        }
        // The measurement queued below supersedes any enqueued send, but
        // never drop a withdrawal when a restore follows it immediately.
        entry
            .surfaces
            .schedule(bounds.media_ready && bounds.overlay_height == 0.);
        entry.bounds = Some(bounds);
    }
    let label = window.label().to_owned();
    crate::app::on_main(&app, move |app| refresh_surface(app, &label));
    Ok(())
}

#[tauri::command]
pub(crate) async fn viewer_stop(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
    close_window: bool,
    transport_epoch: Option<u32>,
) -> Result<(), ApiError> {
    let epoch = transport_epoch.unwrap_or(0);
    let id = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let entry = entries
            .get_mut(window.label())
            .filter(|entry| {
                generation != 0
                    && entry.generation == generation
                    && (close_window || entry.owns_transport(generation, epoch))
            })
            .ok_or_else(|| invalid("stale viewer stop"))?;
        // A user close is final. A renderer failure only retires its own
        // transport, even if the next offer has not reached this process yet.
        entry.closing = close_window || epoch == 0;
        entry.interrupted = true;
        entry.surfaces.schedule(false);
        entry.session.id.clone()
    };
    let label = window.label().to_owned();
    crate::app::on_main(&app, move |app| refresh_surface(app, &label));
    let api = api(&app)?;
    let result = tauri::async_runtime::spawn_blocking(move || {
        if close_window || epoch == 0 {
            api.window_share_stop(id)
        } else {
            api.window_share_stop_epoch(id, epoch)
        }
    })
    .await
    .map_err(|e| ApiError::Internal { message: e.to_string() })?;
    if close_window {
        crate::app::on_main(&app, move |_| {
            let _ = window.destroy();
        });
    }
    result
}

/// Backend controls can only address a live negotiated viewer. Resolve its
/// identity before queuing UI work, never against a later window or session.
pub(crate) fn control(app: &AppHandle, session_id: &str, command: &DisplayCommand) {
    let (label, generation, request) = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let mut matching = entries
            .iter_mut()
            .filter(|(_, entry)| entry.session.id == session_id && entry.controlled());
        let Some((label, entry)) = matching.next() else { return };
        if matching.next().is_some() {
            return;
        }
        let request = match command {
            DisplayCommand::Resolution { resolution } => {
                entry.controls.advance();
                entry.controls.pending = Some(*resolution);
                entry.resolution_request()
            }
            DisplayCommand::Show { visible } => {
                entry.controls.show = Some(*visible);
                if !entry.controls.revealed {
                    return;
                }
                None
            }
        };
        (label.clone(), entry.generation, request)
    };
    if let Some(request) = request {
        // If the listener hasn't attached yet, viewer_attach returns this
        // same request. React acknowledges its epoch in the next bounds.
        let _ = app.emit_to(EventTarget::webview_window(label), "viewer-resolution", request);
    } else {
        crate::app::on_main(app, move |app| {
            if let Some(window) = app.get_webview_window(&label) {
                apply_visibility(app, &window, generation);
            }
        });
    }
}

pub(crate) fn revealed(app: &AppHandle, window: &WebviewWindow) {
    let generation = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let Some(entry) = entries.get_mut(window.label()) else {
            return;
        };
        entry.controls.revealed = true;
        entry.generation
    };
    apply_visibility(app, window, generation);
    refresh_surface(app, window.label());
}

fn apply_visibility(app: &AppHandle, window: &WebviewWindow, generation: u32) {
    let visible = app
        .state::<Viewers>()
        .entries
        .lock()
        .unwrap()
        .get_mut(window.label())
        .filter(|entry| entry.generation == generation && entry.controlled())
        .and_then(|entry| entry.controls.show.take());
    let result = match visible {
        Some(true) => crate::shell::reveal_existing_viewer(app, window),
        Some(false) => minimize(app, window),
        None => return,
    };
    if let Err(error) = result {
        tracing::warn!(%error, "could not switch existing viewer");
        refresh_surface(app, window.label());
    }
}

/// Keep the media session alive and the taskbar button available. Minimize
/// the parent, never just its video child or page, even in borderless mode.
#[tauri::command]
pub(crate) fn viewer_minimize(app: AppHandle, window: WebviewWindow, generation: u32) -> Result<(), ApiError> {
    {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let entry = entries
            .get_mut(window.label())
            .filter(|entry| entry.generation == generation && entry.live())
            .ok_or_else(|| invalid("viewer is no longer available"))?;
        entry.controls.show = None;
    }
    minimize(&app, &window).map_err(|error| ApiError::Internal {
        message: error.to_string(),
    })
}

fn minimize(app: &AppHandle, window: &WebviewWindow) -> tauri::Result<()> {
    if !window.is_minimized()? {
        #[cfg(windows)]
        record_native_visibility(window)?;
        window.minimize()?;
    }
    if let Some(entry) = app.state::<Viewers>().entries.lock().unwrap().get_mut(window.label()) {
        entry.surfaces.schedule(false);
    }
    refresh_surface(app, window.label());
    Ok(())
}

/// Only the local main window may request foreground activation. It cannot
/// supply a native label, create a receiver or start media via this command.
#[tauri::command]
pub(crate) fn viewer_restore(app: AppHandle, window: WebviewWindow, session_id: String) -> Result<(), ApiError> {
    if window.label() != crate::shell_policy::View::Main.label() {
        return Err(invalid("only the main window can restore a viewer"));
    }
    let label = app
        .state::<Viewers>()
        .entries
        .lock()
        .unwrap()
        .iter_mut()
        .find(|(_, entry)| entry.session.id == session_id && entry.live())
        .map(|(label, entry)| {
            entry.controls.show = None;
            label.clone()
        })
        .ok_or_else(|| invalid("viewer is no longer available"))?;
    let viewer = app
        .get_webview_window(&label)
        .ok_or_else(|| invalid("viewer is not ready"))?;
    crate::shell::restore_viewer(&app, &viewer).map_err(|error| ApiError::Internal {
        message: error.to_string(),
    })
}

/// Local window chrome only. No caller-supplied HWND, peer or window label.
/// Like minimize, this is synchronous on the UI thread. Do not hold the
/// registry mutex while adjusting z-order: Windows may send window events.
#[tauri::command]
pub(crate) fn viewer_pin(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
    transport_epoch: u32,
    pinned: bool,
) -> Result<bool, ApiError> {
    if !app
        .state::<Viewers>()
        .entries
        .lock()
        .unwrap()
        .get(window.label())
        .is_some_and(|entry| entry.can_pin(generation, transport_epoch))
    {
        return Err(invalid("the viewer is no longer active"));
    }
    let failed = |error: tauri::Error| ApiError::Internal {
        message: error.to_string(),
    };
    if window.is_fullscreen().map_err(failed)?
        || window.is_minimized().map_err(failed)?
        || !window.is_visible().map_err(failed)?
    {
        return Err(invalid("pinning requires a visible windowed viewer"));
    }
    #[cfg(windows)]
    record_native_visibility(&window).map_err(failed)?;
    window.set_always_on_top(pinned).map_err(failed)?;
    window.is_always_on_top().map_err(failed)
}

/// Toggles native full screen without changing the selected transport.
#[tauri::command]
pub(crate) async fn viewer_fullscreen(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
    fullscreen: bool,
) -> Result<(), ApiError> {
    session(&app, &window, generation)?;
    let (done, result) = tokio::sync::oneshot::channel();
    let handle = app.clone();
    app.run_on_main_thread(move || {
        let change = || {
            session(&handle, &window, generation)?;
            #[cfg(windows)]
            if let Err(error) = record_native_visibility(&window) {
                tracing::warn!(%error, "viewer visibility could not be recorded before full screen");
            }
            // A full-screen topmost viewer would obscure the Windows desktop.
            // Pinning is opt-in per window, never a persistent global setting.
            let failed = |error: tauri::Error| ApiError::Internal {
                message: error.to_string(),
            };
            let unpin = fullscreen && window.is_always_on_top().map_err(failed)?;
            if unpin {
                window.set_always_on_top(false).map_err(failed)?;
            }
            if let Err(error) = window.set_fullscreen(fullscreen) {
                if unpin && let Err(undo) = window.set_always_on_top(true) {
                    tracing::warn!(%undo, "could not restore the viewer pin");
                }
                return Err(failed(error));
            }
            #[cfg(windows)]
            {
                let watch = fullscreen.then(|| watch_toolbar(&window)).flatten();
                if let Some(entry) = handle
                    .state::<Viewers>()
                    .entries
                    .lock()
                    .unwrap()
                    .get_mut(window.label())
                {
                    entry.toolbar_watch = watch;
                }
            }
            refresh_surface(&handle, window.label());
            Ok(())
        };
        let _ = done.send(change());
    })
    .map_err(|error| ApiError::Internal {
        message: error.to_string(),
    })?;
    result.await.map_err(|_| invalid("the viewer window closed"))?
}

/// Keep controls open across their full measured height. Page zoom changes
/// the mapping between client and CSS pixels independently of monitor DPI.
#[cfg(any(windows, test))]
fn toolbar_edge(inside: bool, bottom: f64, overlay: f64) -> Option<bool> {
    if !inside || bottom <= 0. || bottom > overlay.max(44.) + 8. {
        Some(false)
    } else if bottom <= 24. {
        Some(true)
    } else {
        None
    }
}

/// The video HWND sits above WebView2 and the remote desktop can own input.
/// Sample only in full screen and notify the page only on edge transitions.
#[cfg(windows)]
fn watch_toolbar(window: &WebviewWindow) -> Option<tokio::sync::oneshot::Sender<()>> {
    use windows::Win32::Foundation::{HWND, POINT, RECT};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetCursorPos, IsIconic, IsWindowVisible};
    let parent = native_parent(window)?;
    let app = window.app_handle().clone();
    let label = window.label().to_owned();
    let target = EventTarget::webview_window(label.clone());
    let (stop, mut stopped) = tokio::sync::oneshot::channel();
    tauri::async_runtime::spawn(async move {
        let mut last = None;
        loop {
            tokio::select! {
                _ = &mut stopped => return,
                _ = tokio::time::sleep(std::time::Duration::from_millis(90)) => {}
            }
            let hwnd = HWND(parent as _);
            let mut cursor = POINT::default();
            let mut area = RECT::default();
            // SAFETY: read-only queries with local out-pointers. A stale HWND fails the query.
            let dpi = unsafe {
                if GetClientRect(hwnd, &mut area).is_err() {
                    return;
                }
                if IsIconic(hwnd).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                    if last == Some(true) {
                        let _ = app.emit_to(target.clone(), "viewer-toolbar", false);
                    }
                    last = None;
                    continue;
                }
                if GetCursorPos(&mut cursor).is_err()
                    || !ScreenToClient(hwnd, &mut cursor).as_bool()
                    || GetAsyncKeyState(VK_LBUTTON.0.into()) < 0
                    || GetAsyncKeyState(VK_RBUTTON.0.into()) < 0
                {
                    continue;
                }
                GetDpiForWindow(hwnd).max(96)
            };
            let bounds = app
                .state::<Viewers>()
                .entries
                .lock()
                .unwrap()
                .get(&label)
                .and_then(|entry| entry.bounds);
            let scale = bounds
                .filter(|_| area.bottom > 0)
                .map_or(96. / f64::from(dpi), |b| b.viewport_height / f64::from(area.bottom));
            let bottom = f64::from(area.bottom - cursor.y) * scale;
            let inside = cursor.x >= 0 && cursor.x < area.right && cursor.y >= 0;
            let Some(show) = toolbar_edge(inside, bottom, bounds.map_or(0., |b| b.overlay_height)) else {
                continue;
            };
            if last != Some(show) {
                let _ = app.emit_to(target.clone(), "viewer-toolbar", show);
                last = Some(show);
            }
        }
    });
    Some(stop)
}

/// The page never supplies a session identifier. Resolve from the caller's
/// label again after IPC so a late result cannot outlive the viewer.
#[tauri::command]
pub(crate) async fn viewer_performance(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
) -> Result<DisplayPerformance, ApiError> {
    tauri::async_runtime::spawn_blocking(move || {
        let registry = app.state::<Viewers>();
        let (id, epoch, since) = registry
            .entries
            .lock()
            .unwrap()
            .get(window.label())
            .filter(|entry| entry.performance_available(generation))
            .map(|entry| {
                (
                    entry.session.id.clone(),
                    transport_epoch(&entry.session),
                    entry.visible_since,
                )
            })
            .ok_or_else(|| invalid("viewer performance unavailable"))?;
        let performance = api(&app)?.window_display_performance(id)?;
        let entries = registry.entries.lock().unwrap();
        let entry = entries
            .get(window.label())
            .filter(|entry| {
                entry.performance_available(generation)
                    && transport_epoch(&entry.session) == epoch
                    && entry.visible_since == since
            })
            .ok_or_else(|| invalid("viewer performance unavailable"))?;
        let revision = entry.session.geometry.revision;
        Ok(DisplayPerformance {
            encoder: performance.encoder.filter(|sample| sample.revision == revision),
            viewer: performance.viewer.filter(|sample| sample.revision == revision),
            latency: performance.latency.filter(|sample| sample.revision == revision),
            timing: performance.timing.filter(|sample| sample.revision == revision),
            ..performance
        })
    })
    .await
    .map_err(|e| ApiError::Internal { message: e.to_string() })?
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum PlaybackSource {
    Native { epoch: u32, since: Instant },
    Page { epoch: u64, width: u32, height: u32 },
}

/// At most one optional sample per viewer in flight, independent of the
/// surface queue: congestion must never delay input release or another frame.
pub(crate) fn playback(app: &AppHandle, label: &str, generation: u32, source: PlaybackSource, sample: ViewerSample) {
    if !sample.valid() {
        return;
    }
    let measured = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let Some(entry) = entries.get_mut(label) else { return };
        if entry.playback_pending
            || entry
                .last_playback
                .is_some_and(|at| at.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        let Some(measured) = entry.playback_window(generation, sample.revision, source) else {
            return;
        };
        entry.playback_pending = true;
        entry.last_playback = Some(Instant::now());
        measured
    };
    let app = app.clone();
    let label = label.to_owned();
    tauri::async_runtime::spawn_blocking(move || {
        let registry = app.state::<Viewers>();
        let id = registry
            .entries
            .lock()
            .unwrap()
            .get(&label)
            .filter(|entry| entry.playback_window(generation, sample.revision, source) == Some(measured))
            .map(|entry| entry.session.id.clone());
        if let Some(id) = id
            && let Ok(api) = api(&app)
            && let Err(error) = api.window_display_playback(id, sample)
        {
            tracing::debug!(%error, "viewer playback sample was not accepted");
        }
        if let Some(entry) = registry
            .entries
            .lock()
            .unwrap()
            .get_mut(&label)
            .filter(|entry| entry.generation == generation)
        {
            entry.playback_pending = false;
        }
    });
}

/// Preserve presentation order across blocking IPC without blocking the
/// presenter or the input-release queue. Discard stale batches on congestion.
pub(crate) fn presented(
    app: &AppHandle,
    label: &str,
    generation: u32,
    source: PlaybackSource,
    revision: u64,
    points: Vec<PresentedPoint>,
) {
    if points.is_empty() || !matches!(source, PlaybackSource::Native { .. }) {
        return;
    }
    {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let Some(entry) = entries
            .get_mut(label)
            .filter(|entry| transport_epoch(&entry.session) != 0)
        else {
            return;
        };
        let Some(window) = entry.playback_window(generation, revision, source) else {
            return;
        };
        if entry.presentations.len() == 4 {
            entry.presentations.pop_front();
        }
        entry.presentations.push_back(Presentation {
            source,
            revision,
            window,
            points,
        });
        if entry.presenting {
            return;
        }
        entry.presenting = true;
    }
    let app = app.clone();
    let label = label.to_owned();
    tauri::async_runtime::spawn_blocking(move || {
        let registry = app.state::<Viewers>();
        loop {
            let (id, batch) = {
                let mut entries = registry.entries.lock().unwrap();
                let Some(entry) = entries.get_mut(&label).filter(|entry| entry.generation == generation) else {
                    return;
                };
                let Some(batch) = entry.presentations.pop_front() else {
                    entry.presenting = false;
                    return;
                };
                if entry.playback_window(generation, batch.revision, batch.source) != Some(batch.window) {
                    continue;
                }
                (entry.session.id.clone(), batch)
            };
            if let Ok(api) = api(&app)
                && let Err(error) = api.window_display_presented(id, batch.revision, batch.points)
            {
                tracing::debug!(%error, "viewer presentation batch was not accepted");
            }
        }
    });
}

/// Logs the page's measured presentation rate (counts and sizes only).
#[tauri::command]
pub(crate) fn viewer_stats(
    app: AppHandle,
    window: WebviewWindow,
    generation: u32,
    rate: PresentedRate,
) -> Result<(), ApiError> {
    if !rate.valid() {
        return Err(invalid("invalid viewer presentation rate"));
    }
    {
        let registry = app.state::<Viewers>();
        let entries = registry.entries.lock().unwrap();
        let entry = entries
            .get(window.label())
            .filter(|entry| {
                entry.active() && entry.generation == generation && entry.native.is_none() && !entry.native_starting
            })
            .ok_or_else(|| invalid("page receiver unavailable"))?;
        tracing::info!(
        view = window.label(),
        session = &entry.session.id[..8],
        window_ms = rate.window_ms.round() as u64,
        presented_frames = rate.presented_frames,
        presented_fps = %format!("{:.1}", rate.fps()),
        dropped_frames = rate.dropped_frames,
        width = rate.width,
        height = rate.height,
        "viewer presented rate"
        );
    }
    playback(
        &app,
        window.label(),
        generation,
        PlaybackSource::Page {
            epoch: rate.control_epoch,
            width: rate.width,
            height: rate.height,
        },
        rate.sample(),
    );
    Ok(())
}

/// The viewer is revealed with a native `ShowWindow(SW_SHOWNOACTIVATE)` so a
/// remote share never steals focus, which leaves Tao's own visibility flag
/// unset. Changing full screen or minimizing through Tao with that flag unset
/// calls `SW_HIDE`, taking even the taskbar button with it. Record visibility
/// first, only in response to a local action on the viewer.
#[cfg(windows)]
fn record_native_visibility(window: &WebviewWindow) -> tauri::Result<()> {
    if window.is_visible()? {
        window.show()?;
    }
    Ok(())
}

/// The size this viewer asks the source to send. A fixed size is independent
/// of the window size, its DPI and full screen; the picture is letterboxed.
fn requested_size(
    bounds: ContentBounds,
    scale: f64,
    client: Option<(u32, u32)>,
    refresh_hz: u32,
    enhanced: bool,
) -> Option<ViewerSize> {
    bounds.transport.fixed_request(refresh_hz, enhanced).or_else(|| {
        stage_size(bounds, scale, client).map(|size| ViewerSize {
            refresh_hz: refresh_hz.min(60),
            ..size
        })
    })
}

/// The stage in physical pixels: what the source's extended display should match.
fn stage_size(bounds: ContentBounds, scale: f64, client: Option<(u32, u32)>) -> Option<ViewerSize> {
    // Use the physical client rectangle directly, even when the viewport is
    // rounded to a fractional CSS pixel. Full screen has a ratio of exactly one.
    let (width, height) = client.map_or_else(
        || (bounds.stage_width * scale, bounds.stage_height * scale),
        |(w, h)| {
            (
                f64::from(w) * (bounds.stage_width / bounds.viewport_width),
                f64::from(h) * (bounds.stage_height / bounds.viewport_height),
            )
        },
    );
    let size = ViewerSize {
        width: width.round() as u32,
        height: height.round() as u32,
        scale,
        refresh_hz: 0,
    };
    (bounds.stage_width.is_finite()
        && bounds.stage_height.is_finite()
        && bounds.stage_width <= bounds.viewport_width + 1.0
        && bounds.stage_height <= bounds.viewport_height + 1.0
        && size.valid())
    .then_some(size)
}

fn valid_bounds(bounds: ContentBounds) -> bool {
    let r = bounds.rect;
    r.valid()
        && bounds.geometry_revision > 0
        && bounds.viewport_width.is_finite()
        && bounds.viewport_height.is_finite()
        && bounds.viewport_width > 0.0
        && bounds.viewport_height > 0.0
        && bounds.viewport_width <= 32768.0
        && bounds.viewport_height <= 32768.0
        && bounds.overlay_height.is_finite()
        && (0.0..=bounds.viewport_height).contains(&bounds.overlay_height)
        && r.x >= 0.0
        && r.y >= 0.0
        && r.x + r.width <= bounds.viewport_width + 1.0
        && r.y + r.height <= bounds.viewport_height + 1.0
}

fn screen_rect(bounds: ContentBounds, origin: (f64, f64), size: (f64, f64)) -> Option<WindowRect> {
    if !valid_bounds(bounds) || size.0 <= 0.0 || size.1 <= 0.0 {
        return None;
    }
    let sx = size.0 / bounds.viewport_width;
    let sy = size.1 / bounds.viewport_height;
    let rect = WindowRect {
        x: origin.0 + bounds.rect.x * sx,
        y: origin.1 + bounds.rect.y * sy,
        width: bounds.rect.width * sx,
        height: bounds.rect.height * sy,
    };
    rect.valid().then_some(rect)
}

/// Called on the native event loop: browser geometry is never trusted as a screen coordinate.
pub(crate) fn refresh_surface(app: &AppHandle, label: &str) {
    let Some(window) = app.get_webview_window(label) else {
        return;
    };
    let visibility = window
        .is_visible()
        .and_then(|shown| window.is_minimized().map(|minimized| shown && !minimized))
        .ok();
    let visible = visibility == Some(true);
    #[cfg(windows)]
    let focused = visible
        && native_parent(&window).is_some_and(|parent| {
            // Keyboard focus belongs to WebView2's child, not necessarily Tao's
            // top-level HWND. Only the foreground viewer may forward input.
            // SAFETY: GetForegroundWindow returns a borrowed handle for comparison.
            let foreground = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() };
            foreground.0 as isize == parent
        });
    #[cfg(not(windows))]
    let focused = visible && window.is_focused().unwrap_or(false);
    // Minimized HWNDs can have a valid but off-screen origin or an empty
    // client area. Withdraw the last surface without resizing the source.
    let scale = window.scale_factor().unwrap_or(1.0);
    let client = visible.then(|| window.inner_size().ok()).flatten();
    let native_geometry = client
        .and_then(|size| window.inner_position().ok().map(|position| (position, size)))
        .map(|(position, size)| {
            let scale = if cfg!(target_os = "macos") { scale } else { 1.0 };
            (
                (position.x as f64 / scale, position.y as f64 / scale),
                (size.width as f64 / scale, size.height as f64 / scale),
            )
        });
    #[cfg(windows)]
    let start_watch;
    let (surface, sequence, sending, resize, report, generation, epoch, withdrawn) = {
        let registry = app.state::<Viewers>();
        let mut entries = registry.entries.lock().unwrap();
        let Some(entry) = entries.get_mut(label) else {
            return;
        };
        let report = visibility.and_then(|visible| entry.display_report(visible));
        let measured = entry
            .bounds
            .and_then(|bounds| native_geometry.and_then(|(origin, size)| screen_rect(bounds, origin, size)));
        if measured.is_some() {
            entry.visible_since.get_or_insert_with(Instant::now);
        } else {
            entry.visible_since = None;
        }
        #[cfg(windows)]
        {
            // Negotiation can complete after the first page bounds.
            let watch = entry.watches_monitor();
            start_watch = watch && entry.display_watch.is_none();
            if !watch && entry.bounds.is_some() {
                entry.display_watch = None;
                entry.refresh_hz = 0;
            }
        }
        let rect = measured.or(entry.last_rect);
        entry.last_rect = rect;
        let withdrawn = if let (Some(native), Some(bounds)) = (&entry.native, entry.bounds) {
            native.set_refresh_hz(presentation_hz(entry.refresh_hz));
            // The picture window covers exactly the picture, in client pixels,
            // from before its first picture; it is visible only with one.
            let shown = visible && entry.active();
            native.place(
                native_geometry
                    .and_then(|(_, size)| screen_rect(bounds, (0., 0.), size))
                    .map(|rect| oink_present::Rect {
                        x: rect.x.round() as i32,
                        y: rect.y.round() as i32,
                        width: rect.width.round() as i32,
                        height: rect.height.round() as i32,
                    }),
                shown,
                client.filter(|_| bounds.overlay_height > 0.).map(|size| {
                    (f64::from(size.height) * (1. - bounds.overlay_height / bounds.viewport_height)).round() as i32
                }),
            )
        } else {
            None
        };
        let ready = visible
            && measured.is_some()
            && entry.active()
            && entry.session.state == WindowState::Ready
            && entry.session.geometry.rtp_timestamp.is_some()
            && entry.bounds.is_some_and(|bounds| bounds.geometry_revision == entry.session.geometry.revision
                && bounds.control_epoch == entry.controls.epoch && bounds.media_ready && bounds.overlay_height == 0.)
            // The page relays the native picture's revision; trust only the picture itself.
            && entry
                .native
                .as_ref()
                .is_none_or(|native| {
                    let status = native.status();
                    status.error.is_none() && status.presented_revision == entry.session.geometry.revision
                });
        if rect.is_none() && report.is_none() {
            return;
        }
        let sequence = entry.surfaces.schedule(focused && ready);
        let resize = entry
            .bounds
            .filter(|bounds| entry.active() && entry.session.display && bounds.control_epoch == entry.controls.epoch)
            .and_then(|bounds| {
                if measured.is_some() {
                    requested_size(
                        bounds,
                        scale,
                        client.map(|size| (size.width, size.height)),
                        entry.refresh_hz,
                        entry.enhanced(),
                    )
                } else {
                    // Don't resize a following desktop to a minimized HWND.
                    // A fixed selection, however, needs no window measurement.
                    bounds.transport.fixed_request(entry.refresh_hz, entry.enhanced())
                }
            });
        let surface = rect.map(|content_rect| WindowSurface {
            session_id: entry.session.id.clone(),
            content_rect,
            geometry_revision: entry.session.geometry.revision,
            focused,
            visible,
            media_ready: ready,
        });
        (
            surface,
            sequence,
            entry.sending.clone(),
            resize,
            report,
            entry.generation,
            transport_epoch(&entry.session),
            withdrawn,
        )
    };
    if let Some(status) = withdrawn {
        let _ = app.emit_to(EventTarget::webview_window(label.to_owned()), "viewer-native", status);
    }
    #[cfg(windows)]
    if start_watch && let Some(hwnd) = native_parent(&window) {
        watch_display(app, label, generation, hwnd);
    }
    let Ok(api) = api(app) else {
        return;
    };
    let app = app.clone();
    let label = label.to_owned();
    tauri::async_runtime::spawn_blocking(move || {
        let _serial = sending.lock().unwrap();
        let registry = app.state::<Viewers>();
        // Re-check after every blocking call. Workers may arrive out of
        // order, and failed IPC must not suppress the next measurement.
        let latest =
            |entry: &&Entry| entry.active() && entry.generation == generation && entry.surfaces.sequence == sequence;
        let publish = |report: DisplayReport| {
            let id = registry
                .entries
                .lock()
                .unwrap()
                .get(&label)
                .filter(latest)
                .filter(|entry| entry.needs_report(report))
                .map(|entry| entry.session.id.clone());
            let Some(id) = id else { return };
            match api.window_display_report(id, report.visible, report.resolution) {
                Ok(()) => {
                    if let Some(entry) = registry
                        .entries
                        .lock()
                        .unwrap()
                        .get_mut(&label)
                        .filter(|entry| entry.owns_transport(generation, epoch))
                    {
                        entry.reported = Some(report);
                    }
                }
                Err(error) => tracing::debug!(%error, "viewer display report was not accepted"),
            }
        };
        // The backend gates input on acknowledged visibility. Restore
        // before claiming the surface: an echo may already have queued a
        // fresher one. On hide, withdraw held input before reporting it.
        if let Some(report) = report.filter(|report| report.visible) {
            publish(report);
        }
        if let Some(mut surface) = surface {
            let release = registry
                .entries
                .lock()
                .unwrap()
                .get_mut(&label)
                .filter(|entry| entry.generation == generation)
                .and_then(|entry| {
                    surface.media_ready &= entry.input_authorized();
                    entry.surfaces.claim(sequence)
                });
            let Some(release) = release else { return };
            let send = || {
                if release && surface.focused && surface.media_ready {
                    api.window_share_surface(WindowSurface {
                        media_ready: false,
                        ..surface.clone()
                    })?;
                }
                api.window_share_surface(surface)
            };
            if let Err(error) = send() {
                tracing::debug!(%error, "viewer surface was not accepted");
                if release
                    && let Some(entry) = registry
                        .entries
                        .lock()
                        .unwrap()
                        .get_mut(&label)
                        .filter(|entry| entry.generation == generation)
                {
                    entry.surfaces.release_pending = true;
                }
            }
        }
        if let Some(report) = report.filter(|report| !report.visible) {
            publish(report);
        }
        if let Some(size) = resize {
            let id = registry
                .entries
                .lock()
                .unwrap()
                .get(&label)
                .filter(latest)
                .filter(|entry| {
                    entry.sent_size != Some(size)
                        && entry.bounds.is_some_and(|b| b.control_epoch == entry.controls.epoch)
                })
                .map(|entry| entry.session.id.clone());
            if let Some(id) = id {
                match api.window_share_viewer_size(id, size) {
                    Ok(()) => {
                        if let Some(entry) = registry
                            .entries
                            .lock()
                            .unwrap()
                            .get_mut(&label)
                            .filter(|entry| entry.owns_transport(generation, epoch))
                        {
                            entry.sent_size = Some(size);
                        }
                    }
                    Err(error) => tracing::debug!(%error, "viewer size was not accepted"),
                }
            }
        }
    });
}

pub(crate) fn window_event(app: &AppHandle, label: &str, event: &tauri::WindowEvent) {
    if !label.starts_with("viewer-") {
        return;
    }
    if matches!(event, tauri::WindowEvent::Destroyed) {
        let mut entry = app.state::<Viewers>().retire(label);
        if let Some(native) = entry.as_mut().and_then(|entry| entry.native.take()) {
            native.close();
        }
        if let Some(entry) = entry
            && let Ok(api) = api(app)
        {
            tauri::async_runtime::spawn_blocking(move || {
                let _serial = entry.sending.lock().unwrap();
                let _ = api.window_share_stop(entry.session.id);
            });
        }
        return;
    }
    if matches!(
        event,
        tauri::WindowEvent::CloseRequested { .. } | tauri::WindowEvent::Focused(false)
    ) && let Some(entry) = app.state::<Viewers>().entries.lock().unwrap().get_mut(label)
    {
        entry.closing |= matches!(event, tauri::WindowEvent::CloseRequested { .. });
        // Focus may already be back by the time the UI queue samples it.
        entry.surfaces.schedule(false);
    }
    let label = label.to_owned();
    crate::app::on_main(app, move |app| refresh_surface(app, &label));
}

pub(crate) fn shutdown(app: &AppHandle) {
    let mut entries = std::mem::take(&mut *app.state::<Viewers>().entries.lock().unwrap());
    for native in entries.values_mut().filter_map(|entry| entry.native.take()) {
        native.close();
    }
    if let Ok(api) = api(app) {
        for entry in entries.into_values() {
            let _ = api.window_share_stop(entry.session.id);
        }
    }
}

/// Real Win32 windows through the same Tao 0.37.1 calls that Tauri makes for
/// `show()` (`set_visible(true)`) and `set_fullscreen`. Needs an interactive
/// desktop session, which Oink's Windows checks always have.
#[cfg(all(test, windows))]
mod full_screen_windows_tests {
    use tao::{
        event_loop::EventLoopBuilder,
        platform::windows::{EventLoopBuilderExtWindows, WindowExtWindows},
        window::{Fullscreen, Window, WindowBuilder},
    };
    use windows::Win32::{
        Foundation::HWND,
        UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GWL_STYLE, GetWindowLongW, IsWindowVisible, SW_SHOWNOACTIVATE, ShowWindow, WS_EX_TOPMOST,
            WS_VISIBLE,
        },
    };

    fn hwnd(window: &Window) -> HWND {
        HWND(window.hwnd() as _)
    }
    fn shown(window: &Window) -> bool {
        // SAFETY: the window is alive for the duration of the call.
        unsafe {
            IsWindowVisible(hwnd(window)).as_bool()
                && GetWindowLongW(hwnd(window), GWL_STYLE) as u32 & WS_VISIBLE.0 != 0
        }
    }
    /// The viewer's own reveal: created hidden, then shown natively without activation.
    fn revealed_viewer(event_loop: &tao::event_loop::EventLoop<()>) -> Window {
        let window = WindowBuilder::new()
            .with_visible(false)
            .with_focused(false)
            .build(event_loop)
            .expect("test window");
        // SAFETY: the HWND was just created on this thread.
        unsafe {
            let _ = ShowWindow(hwnd(&window), SW_SHOWNOACTIVATE);
        }
        assert!(shown(&window), "the native reveal must show the window");
        window
    }

    #[test]
    fn natively_revealed_viewer_stays_visible_through_full_screen_once_recorded() {
        let event_loop = EventLoopBuilder::new().with_any_thread(true).build();

        // Record native visibility before changing styles (record_native_visibility).
        let viewer = revealed_viewer(&event_loop);
        if viewer.is_visible() {
            viewer.set_visible(true);
        }
        assert!(shown(&viewer));
        for pinned in [true, false] {
            viewer.set_always_on_top(pinned);
            // SAFETY: the viewer owns this HWND for the whole test.
            let style = unsafe { GetWindowLongW(hwnd(&viewer), GWL_EXSTYLE) } as u32;
            assert_eq!(style & WS_EX_TOPMOST.0 != 0, pinned);
            assert_eq!(viewer.is_always_on_top(), pinned);
            assert!(shown(&viewer), "changing z-order must leave the viewer visible");
        }
        viewer.set_fullscreen(Some(Fullscreen::Borderless(None)));
        assert!(shown(&viewer), "the viewer must stay visible in full screen");
        viewer.set_minimized(true);
        assert!(viewer.is_minimized(), "the Windows desktop must be reachable");
        assert!(shown(&viewer), "minimize must not remove the viewer's taskbar button");
        viewer.set_minimized(false);
        assert!(
            shown(&viewer) && !viewer.is_minimized(),
            "restore must reveal the same viewer"
        );
        assert!(viewer.fullscreen().is_some(), "restore must retain full screen");
        viewer.set_fullscreen(None);
        assert!(shown(&viewer), "the viewer must stay visible after leaving full screen");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn immediate_restore_cannot_supersede_the_release_of_held_input() {
        let mut updates = SurfaceUpdates::default();
        let old = updates.schedule(true);
        let minimized = updates.schedule(false);
        let restored = updates.schedule(true);
        assert_eq!(updates.claim(old), None);
        assert_eq!(updates.claim(minimized), None);
        assert_eq!(updates.claim(restored), Some(true));
        let moved = updates.schedule(true);
        assert_eq!(updates.claim(moved), Some(false));
    }

    fn viewer_entry() -> Entry {
        use oink_foundation::window_share::{WindowGeometry, WindowInfo};
        let rect = bounds().rect;
        let mut entry = Entry::new(WindowSession {
            id: "a".repeat(32),
            peer: oink_foundation::DeviceId([1; 32]),
            direction: WindowDirection::Viewer,
            state: WindowState::Connecting,
            source_window: WindowInfo {
                id: 1,
                pid: 2,
                app_name: "Mac".into(),
                title: "Display".into(),
                rect,
            },
            geometry: WindowGeometry {
                revision: 1,
                rect,
                width: 600,
                height: 400,
                rtp_timestamp: None,
            },
            offer_sdp: Some("offer".into()),
            error: None,
            display: true,
            source_display_key: None,
            workspace: None,
        });
        entry.generation = 3;
        entry.controls.revealed = true;
        entry
    }

    #[test]
    fn pin_is_local_to_one_visible_attached_display_and_transport() {
        let mut entry = viewer_entry();
        entry.session.state = WindowState::Ready;
        entry.session.workspace = Some(oink_foundation::window_share::DisplayWorkspace {
            visible: true,
            transport_epoch: 2,
            ..Default::default()
        });
        entry.bounds = Some(bounds());
        entry.reported = entry.display_report(true);
        assert!(!entry.can_pin(3, 2));
        entry.controls.attachment = 2;
        assert!(entry.can_pin(3, 2));
        assert!(!entry.can_pin(0, 2) && !entry.can_pin(4, 2) && !entry.can_pin(3, 1));
        entry.reported = entry.display_report(false);
        assert!(!entry.can_pin(3, 2));
        entry.reported = entry.display_report(true);
        entry.session.display = false;
        assert!(!entry.can_pin(3, 2));
        entry.session.display = true;
        entry.interrupted = true;
        assert!(!entry.can_pin(3, 2));
        entry.interrupted = false;
        entry.session.state = WindowState::Reconnecting;
        assert!(!entry.can_pin(3, 2));
        entry.session.state = WindowState::Closed;
        assert!(!entry.can_pin(3, 2));
    }

    #[test]
    fn resume_withdraws_input_and_rejects_stale_answers_even_if_restore_overtakes_release() {
        let mut entry = viewer_entry();
        entry.session.workspace = Some(Default::default());
        entry.session.workspace.as_mut().unwrap().transport_epoch = 1;
        entry.controls.advance();
        entry.controls.attachment = entry.controls.epoch;
        entry.bounds = Some(bounds());
        assert!(entry.accepts_answer(3, 1, false));
        assert!(!entry.accepts_answer(3, 0, false));
        assert!(!entry.accepts_answer(2, 1, false));
        entry.session.state = WindowState::Ready;
        entry.reported = entry.display_report(true);
        assert!(entry.input_authorized());
        let old = entry.session.clone();
        let mut pending = old.clone();
        pending.state = WindowState::Reconnecting;
        pending.workspace.as_mut().unwrap().transport_epoch = 2;
        pending.offer_sdp = None;
        entry.controls.show = Some(true);
        assert!(entry.update(&pending));
        assert!(entry.live() && !entry.active() && !entry.input_authorized());
        assert!(entry.controls.show.is_none());
        assert!(!entry.bounds.unwrap().media_ready);
        assert!(!entry.update(&old));
        assert!(!entry.owns_transport(3, 1));
        assert!(!entry.owns_transport(3, 2));
        let mut offer = pending.clone();
        offer.state = WindowState::Connecting;
        offer.offer_sdp = Some("new offer".into());
        offer.geometry.revision += 1;
        assert!(entry.update(&offer));
        assert!(!entry.update(&pending));
        assert!(!entry.controls.accept(1, 9));
        assert_eq!(
            entry.display_report(false).unwrap().resolution,
            DisplayResolution::Follow
        );
        assert!(!entry.display_report(false).unwrap().visible);
        entry.controls.advance();
        entry.controls.attachment = entry.controls.epoch;
        assert!(!entry.accepts_answer(3, 1, false));
        assert!(entry.accepts_answer(3, 2, false));
        entry.native_starting = true;
        assert!(!entry.accepts_answer(3, 2, false));
        assert!(entry.accepts_answer(3, 2, true));
        let mut ready = offer.clone();
        ready.state = WindowState::Ready;
        ready.offer_sdp = None;
        assert!(entry.update(&ready));
        assert!(!entry.input_authorized());
        let restored = entry.surfaces.schedule(true);
        assert_eq!(entry.surfaces.claim(restored), Some(true));
        assert!(!entry.update(&offer));
        entry.closing = true;
        ready.workspace.as_mut().unwrap().transport_epoch = 3;
        ready.state = WindowState::Connecting;
        assert!(!entry.update(&ready));
        ready.state = WindowState::Closed;
        ready.workspace = None;
        assert!(entry.update(&ready));
        assert!(!entry.update(&offer));
    }

    #[test]
    fn a_retained_native_viewer_can_answer_once_before_the_minimized_page_wakes() {
        let mut entry = viewer_entry();
        entry.session.workspace = Some(Default::default());
        entry.session.workspace.as_mut().unwrap().transport_epoch = 1;
        entry.session.state = WindowState::Ready;
        entry.session.offer_sdp = None;
        entry.session.geometry.rtp_timestamp = Some(100);
        entry.resume_native = true;
        entry.bounds = Some(bounds());
        entry.controls.advance();
        entry.controls.attachment = 1;
        entry.interrupted = true;
        let old = entry.session.clone();
        let mut offer = old.clone();
        offer.workspace.as_mut().unwrap().transport_epoch = 2;
        offer.state = WindowState::Connecting;
        offer.geometry.rtp_timestamp = None;
        offer.offer_sdp = Some("replacement".into());
        assert!(!entry.update(&offer), "the retired geometry cannot be reoffered");
        offer.geometry.revision += 1;
        assert!(entry.update(&offer), "the lagged event stream skipped the hold");
        assert_eq!(entry.native_resume(), Some((3, 2)));
        assert!(!entry.input_authorized());
        assert!(!entry.display_report(false).unwrap().visible);
        entry.native_starting = true;
        assert_eq!(entry.native_resume(), None);
        assert!(entry.accepts_answer(3, 2, true));
        assert!(!entry.accepts_answer(3, 2, false));
        assert!(!entry.update(&old));
        let mut third = offer.clone();
        third.workspace.as_mut().unwrap().transport_epoch = 3;
        third.state = WindowState::Reconnecting;
        third.offer_sdp = None;
        assert!(entry.update(&third));
        assert!(!entry.accepts_answer(3, 2, true));
        assert!(!entry.update(&offer));
        assert_eq!(entry.native_resume(), None);
        third.state = WindowState::Connecting;
        third.offer_sdp = Some("fresh".into());
        third.geometry.revision += 1;
        assert!(entry.update(&third));
        assert_eq!(entry.native_resume(), Some((3, 3)));
        entry.closing = true;
        assert_eq!(entry.native_resume(), None);
        assert!(!entry.accepts_answer(3, 3, true));
    }

    #[test]
    fn late_ready_cannot_clear_or_reassign_the_anchor_after_event_resubscription() {
        let mut entry = viewer_entry();
        let mut ready = entry.session.clone();
        ready.offer_sdp = None;
        ready.state = WindowState::Ready;
        let before_anchor = ready.clone();
        ready.geometry.rtp_timestamp = Some(80);
        assert!(entry.update(&ready));
        assert!(!entry.update(&before_anchor));
        ready.geometry.rtp_timestamp = Some(81);
        assert!(!entry.update(&ready));
        assert_eq!(entry.session.geometry.rtp_timestamp, Some(80));
        ready.geometry.revision += 1;
        ready.geometry.rtp_timestamp = None;
        assert!(entry.update(&ready));
    }

    #[test]
    fn only_the_current_initial_attachment_primes_a_negotiated_mode() {
        let mut entry = viewer_entry();
        entry.controls.advance();
        entry.controls.attachment = entry.controls.epoch;
        entry.controls.initial = Some(DisplayResolution::Follow);
        entry.session.workspace = Some(Default::default());
        assert_eq!(entry.startup_preference(3, 1), None, "legacy workspace");
        entry.session.workspace.as_mut().unwrap().enhanced = true;
        assert_eq!(entry.startup_preference(3, 1), Some(DisplayResolution::Follow));
        assert_eq!(entry.startup_preference(2, 1), None, "stale native generation");
        let hidden = entry.display_report(false).unwrap();
        assert!(!hidden.visible);
        assert_eq!(hidden.resolution, DisplayResolution::Follow);
        entry.controls.advance();
        assert_eq!(entry.startup_preference(3, 1), None, "superseded attachment");
        entry.controls.pending = Some(DisplayResolution::Fixed1600p);
        assert_eq!(entry.startup_preference(3, 2), None, "newer explicit selection");
        entry.controls.pending = None;
        entry.session.state = WindowState::Ready;
        assert_eq!(entry.startup_preference(3, 2), None, "already answered");
    }

    #[test]
    fn playback_is_bound_to_the_visible_negotiated_receiver_and_attachment() {
        let mut entry = viewer_entry();
        entry.session.workspace = Some(Default::default());
        entry.session.state = WindowState::Ready;
        entry.session.geometry.rtp_timestamp = Some(3000);
        entry.controls.advance();
        entry.controls.attachment = entry.controls.epoch;
        entry.bounds = Some(bounds());
        entry.reported = entry.display_report(true);
        entry.visible_since = Some(Instant::now());
        let page = PlaybackSource::Page {
            epoch: 1,
            width: 600,
            height: 400,
        };
        assert!(!entry.performance_available(3), "v0.8 has no telemetry");
        entry.session.workspace.as_mut().unwrap().enhanced = true;
        assert!(entry.performance_available(3));
        let measured = entry.playback_window(3, 1, page).unwrap();
        assert_eq!(entry.playback_window(2, 1, page), None, "wrong generation");
        assert_eq!(entry.playback_window(3, 2, page), None, "wrong geometry");
        assert_eq!(
            entry.playback_window(
                3,
                1,
                PlaybackSource::Native {
                    epoch: 1,
                    since: measured.0
                }
            ),
            None
        );
        assert_eq!(
            entry.playback_window(
                3,
                1,
                PlaybackSource::Page {
                    epoch: 1,
                    width: 601,
                    height: 400
                }
            ),
            None
        );
        entry.bounds = Some(ContentBounds {
            overlay_height: 44.,
            media_ready: false,
            ..bounds()
        });
        assert_eq!(
            entry.playback_window(3, 1, page),
            Some(measured),
            "overlay only disables input"
        );
        entry.visible_since = None;
        assert_eq!(entry.playback_window(3, 1, page), None);
        entry.visible_since = Some(measured.0 + Duration::from_secs(1));
        assert_ne!(
            entry.playback_window(3, 1, page),
            Some(measured),
            "minimize retired the sample"
        );
        entry.controls.advance();
        entry.bounds.as_mut().unwrap().control_epoch = entry.controls.epoch;
        assert_eq!(entry.playback_window(3, 1, page), None, "page reattached");
        entry.closing = true;
        assert!(!entry.performance_available(3));
    }

    #[test]
    fn display_reports_follow_real_visibility_and_only_successful_sends_deduplicate() {
        use oink_foundation::window_share::DisplayWorkspace;
        let mut entry = viewer_entry();
        assert_eq!(entry.display_report(false), None, "legacy sessions never report");
        entry.session.workspace = Some(DisplayWorkspace::default());
        assert_eq!(entry.display_report(true), None, "wait for the stored preference");
        let hidden = entry.display_report(false).unwrap();
        assert!(entry.needs_report(hidden));
        entry.reported = Some(hidden);
        assert!(!entry.needs_report(hidden));
        assert!(
            entry.display_report(true).unwrap().visible,
            "restore while the page is suspended"
        );
        entry.bounds = Some(ContentBounds {
            media_ready: false,
            overlay_height: 44.,
            ..bounds()
        });
        let visible = entry.display_report(true).unwrap();
        assert!(visible.visible, "the overlay does not minimize a viewer");
        assert_eq!(visible.resolution, DisplayResolution::Follow);
        entry.reported = Some(visible);
        entry.session.state = WindowState::Ready;
        assert!(!entry.needs_report(visible), "discard the obsolete connecting report");
        let ready = entry.display_report(true).unwrap();
        assert!(entry.needs_report(ready), "confirm the live mode once ready");
        assert!(
            !entry.input_authorized(),
            "a connecting acknowledgement cannot restore input"
        );
        entry.reported = Some(ready);
        assert!(entry.input_authorized());
        entry.reported = entry.display_report(false);
        assert!(
            !entry.input_authorized(),
            "withhold input until restore is acknowledged"
        );
        assert!(entry.needs_report(ready));
        entry.closing = true;
        assert!(!entry.needs_report(ready));
        assert!(!entry.controlled());
    }

    fn bounds() -> ContentBounds {
        ContentBounds {
            rect: WindowRect {
                x: 20.,
                y: 50.,
                width: 600.,
                height: 400.,
            },
            viewport_width: 640.,
            viewport_height: 480.,
            geometry_revision: 1,
            media_ready: true,
            stage_width: 640.,
            stage_height: 436.,
            overlay_height: 0.,
            transport: DisplayResolution::Follow,
            control_epoch: 1,
            sequence: 1,
        }
    }
    /// What `refresh_surface` would send next: the requested size, once per change.
    fn next(sent: &mut Option<ViewerSize>, bounds: ContentBounds, scale: f64) -> Option<ViewerSize> {
        let size = requested_size(bounds, scale, None, 0, false).filter(|size| *sent != Some(*size))?;
        *sent = Some(size);
        Some(size)
    }
    fn stage(css_width: f64, css_height: f64, transport: DisplayResolution) -> ContentBounds {
        ContentBounds {
            viewport_width: css_width,
            viewport_height: css_height + 44.,
            stage_width: css_width,
            stage_height: css_height,
            transport,
            ..bounds()
        }
    }
    #[test]
    fn fixed_1200p_holds_through_full_screen_and_resizing_until_follow_resumes() {
        use DisplayResolution::{Fixed1200p, Follow};
        let mut sent = None;
        assert_eq!(
            next(&mut sent, stage(1600., 900., Fixed1200p), 1.0),
            Fixed1200p.fixed_size()
        );
        assert_eq!(next(&mut sent, stage(1706.67, 916., Fixed1200p), 1.5), None);
        assert_eq!(next(&mut sent, stage(800., 450., Fixed1200p), 1.25), None);
        // Back to follow in the same session: the current window size again.
        assert_eq!(
            next(&mut sent, stage(800., 450., Follow), 1.25),
            Some(ViewerSize {
                width: 1000,
                height: 563,
                scale: 1.25,
                refresh_hz: 0,
            })
        );
        assert_eq!(
            next(&mut sent, stage(800., 450., Fixed1200p), 1.25),
            Fixed1200p.fixed_size()
        );
    }
    #[test]
    fn pillarboxed_fixed_1200p_picture_maps_to_physical_pixels_in_full_screen() {
        // A 16:10 picture on a wider 16:9 monitor at 150% has 128px side bars.
        let css = (2560. / 1.5, 1440. / 1.5);
        let picture = ContentBounds {
            rect: WindowRect {
                x: (css.0 - 1536.) / 2.,
                y: 0.,
                width: 1536.,
                height: css.1,
            },
            viewport_width: css.0,
            viewport_height: css.1,
            stage_width: css.0,
            stage_height: css.1,
            transport: DisplayResolution::Fixed1200p,
            ..bounds()
        };
        let rect = screen_rect(picture, (0., 0.), (2560., 1440.)).unwrap();
        assert!((rect.x - 128.).abs() < 1e-6 && (rect.width - 2304.).abs() < 1e-6);
        assert!((rect.y - 0.).abs() < 1e-6 && (rect.height - 1440.).abs() < 1e-6);
        assert_eq!(
            requested_size(picture, 1.5, Some((2560, 1440)), 60, false),
            DisplayResolution::Fixed1200p.fixed_size()
        );
    }
    #[test]
    fn fixed_presets_ignore_window_zoom_and_monitor_rate_and_preserve_density() {
        use DisplayResolution::*;
        for (resolution, width, height, scale) in [
            (Fixed800p, 1280, 800, 1.0),
            (Fixed1000p, 1600, 1000, 1.0),
            (Fixed1200p, 1920, 1200, 1.0),
            (Fixed1600p, 2560, 1600, 2.0),
            (Fixed1800p, 2880, 1800, 2.0),
        ] {
            let size = requested_size(stage(800., 450., resolution), 1.25, Some((1680, 945)), 60, false).unwrap();
            assert_eq!(
                size,
                ViewerSize {
                    width,
                    height,
                    scale,
                    refresh_hz: 30
                }
            );
            assert_eq!(size.display_mode(true).pixels, (width, height));
            assert_eq!(size.display_mode(true).density, scale as u32);
        }
    }

    #[test]
    fn newer_page_or_remote_selection_supersedes_in_flight_measurements() {
        let mut controls = Controls::default();
        controls.advance();
        assert!(controls.accept(1, 3));
        assert!(!controls.accept(1, 2));
        controls.advance();
        controls.pending = Some(DisplayResolution::Fixed1800p);
        assert!(!controls.accept(1, 4));
        assert_eq!(controls.pending, Some(DisplayResolution::Fixed1800p));
        assert!(controls.accept(2, 1));
        assert_eq!(controls.pending, None);
        controls.advance();
        assert!(!controls.accept(2, 9));
        assert!(controls.accept(3, 1));
    }

    #[test]
    fn bottom_edge_has_a_wide_trigger_and_hysteresis_for_wrapped_controls() {
        assert_eq!(toolbar_edge(true, 24., 0.), Some(true));
        assert_eq!(toolbar_edge(true, 43., 44.), None);
        assert_eq!(toolbar_edge(true, 78., 84.), None);
        assert_eq!(toolbar_edge(true, 100., 84.), Some(false));
        assert_eq!(toolbar_edge(true, -1., 44.), Some(false));
        assert_eq!(toolbar_edge(false, 1., 44.), Some(false));
    }
    #[test]
    fn negotiated_hidpi_and_follow_cap_video_without_falsifying_the_monitor_rate() {
        for hz in [0, 1, 29, 30, 59, 60, 75, 90, 120, 144, 165, 240, 360] {
            let request =
                |transport| requested_size(stage(1600., 900., transport), 1.0, None, monitor_hz(hz), true).unwrap();
            assert_eq!(
                presentation_hz(monitor_hz(hz)),
                if (30..=240).contains(&hz) { hz } else { 0 }
            );
            for mode in [DisplayResolution::Fixed1600p, DisplayResolution::Fixed1800p] {
                let preset = mode.fixed_size().unwrap();
                let enhanced = ViewerSize {
                    refresh_hz: if hz < 30 { 60 } else { hz.min(60) },
                    ..preset
                };
                assert_eq!(request(mode), enhanced);
                assert_eq!(mode.fixed_request(monitor_hz(hz), true), Some(enhanced), "minimized");
                assert_eq!(mode.fixed_request(monitor_hz(hz), false), Some(preset));
            }
            assert_eq!(
                request(DisplayResolution::Fixed1200p),
                DisplayResolution::Fixed1200p.fixed_size().unwrap()
            );
            let size = request(DisplayResolution::Follow);
            assert!(size.valid());
            assert_eq!(size.refresh_hz, if hz < 30 { 0 } else { hz.min(60) });
        }
    }
    #[test]
    fn transport_defaults_to_fixed_1200p_and_rejects_unknown_modes() {
        let json = serde_json::json!({
            "rect": { "x": 0.0, "y": 0.0, "width": 640.0, "height": 360.0 },
            "viewport_width": 640.0, "viewport_height": 404.0, "geometry_revision": 1,
            "media_ready": true, "stage_width": 640.0, "stage_height": 360.0
        });
        let parsed: ContentBounds = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(parsed.transport, DisplayResolution::Fixed1200p);
        for (wire, expected) in [
            ("fixed_800p", DisplayResolution::Fixed800p),
            ("fixed_1000p", DisplayResolution::Fixed1000p),
            ("fixed_1200p", DisplayResolution::Fixed1200p),
            ("fixed_1600p", DisplayResolution::Fixed1600p),
            ("fixed_1800p", DisplayResolution::Fixed1800p),
            ("follow", DisplayResolution::Follow),
        ] {
            let mut value = json.clone();
            value["transport"] = wire.into();
            assert_eq!(
                serde_json::from_value::<ContentBounds>(value).unwrap().transport,
                expected
            );
        }
        let mut unknown = json;
        unknown["transport"] = "fixed_4k".into();
        assert!(serde_json::from_value::<ContentBounds>(unknown).is_err());
    }
    #[test]
    fn presented_rate_is_measured_frames_over_the_window_and_rejects_impossible_values() {
        let rate = |window_ms, presented_frames| PresentedRate {
            revision: 2,
            control_epoch: 4,
            window_ms,
            presented_frames,
            dropped_frames: 0,
            width: 1920,
            height: 1080,
        };
        assert!(rate(10_000., 600).valid());
        assert_eq!(rate(10_000., 600).fps(), 60.0);
        assert_eq!(rate(10_000., 0).fps(), 0.0);
        assert_eq!(
            PresentedRate {
                dropped_frames: 3,
                ..rate(2000., 119)
            }
            .sample(),
            ViewerSample {
                revision: 2,
                presented_fps_x10: 595,
                dropped: 3,
                ..ViewerSample::default()
            }
        );
        assert!(!rate(10_000., 10_001).valid());
        assert!(!rate(f64::NAN, 1).valid());
        assert!(!rate(50., 1).valid());
        assert!(
            serde_json::from_value::<PresentedRate>(serde_json::json!({
                "revision": 2, "control_epoch": 4,
                "window_ms": 10000.0, "presented_frames": 600, "dropped_frames": 0,
                "width": 1920, "height": 1080, "content": "x"
            }))
            .is_err()
        );
    }
    #[test]
    fn stage_size_reports_physical_pixels_and_scale_within_the_viewport() {
        assert_eq!(
            stage_size(bounds(), 1.5, Some((960, 720))),
            Some(ViewerSize {
                width: 960,
                height: 654,
                scale: 1.5,
                refresh_hz: 0,
            })
        );
        let mut value = bounds();
        value.stage_width = 700.;
        assert_eq!(stage_size(value, 1.0, None), None);
        value.stage_width = f64::NAN;
        assert_eq!(stage_size(value, 1.0, None), None);
    }
    #[test]
    fn fullscreen_follows_physical_pixels_even_when_the_toolbar_temporarily_overlays_it() {
        for (scale, css_width, css_height) in [(1.25, 2048., 1152.), (1.5, 1707., 960.)] {
            for overlay_height in [0., 44.] {
                let area = ContentBounds {
                    viewport_height: css_height,
                    overlay_height,
                    ..stage(css_width, css_height, DisplayResolution::Follow)
                };
                assert_eq!(
                    requested_size(area, scale, Some((2560, 1440)), 0, false),
                    Some(ViewerSize {
                        width: 2560,
                        height: 1440,
                        scale,
                        refresh_hz: 0,
                    })
                );
            }
        }
    }
    #[test]
    fn dpi_and_negative_monitor_origin_apply_to_content_only() {
        assert_eq!(
            screen_rect(bounds(), (-1920., 100.), (1280., 960.)),
            Some(WindowRect {
                x: -1880.,
                y: 200.,
                width: 1200.,
                height: 800.
            })
        );
    }
    #[test]
    fn client_cannot_publish_content_outside_its_native_viewport() {
        let mut value = bounds();
        value.rect.x = -1.;
        assert!(!valid_bounds(value));
        value = bounds();
        value.rect.width = 700.;
        assert!(!valid_bounds(value));
        value = bounds();
        value.viewport_width = f64::NAN;
        assert!(!valid_bounds(value));
    }
    #[test]
    fn viewer_cannot_invoke_general_device_or_shell_commands() {
        assert!(allows_command("viewer_answer"));
        assert!(allows_command("viewer_interrupted"));
        assert!(!allows_command("window_share_interrupted"));
        assert!(!allows_command("window_share_resume_answer"));
        assert!(!allows_command("window_share_stop_epoch"));
        assert!(!allows_command("window_display_presented"));
        assert!(allows_command("viewer_bounds"));
        assert!(allows_command("viewer_fullscreen"));
        assert!(allows_command("viewer_pin"));
        assert!(allows_command("viewer_minimize"));
        assert!(!allows_command("viewer_restore"));
        assert!(allows_command("viewer_stats"));
        assert!(allows_command("viewer_performance"));
        assert!(!allows_command("window_display_performance"));
        assert!(!allows_command("window_display_playback"));
        assert!(!allows_command("window_snap_active"));
        assert!(!allows_command("window_scenes"));
        assert!(!allows_command("api_call"));
        assert!(!allows_command("shell_quit"));
        assert!(!allows_command("shell_uninstall"));
        assert!(!allows_command("shell_open_url"));
    }
}
