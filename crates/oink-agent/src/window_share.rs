//! One owner for capture, paired signaling, viewer state and terminal input.
//! A Mac source shares one extended display per device: it starts empty, any
//! number of windows move on and off it, and only stopping the share ends it.
//! Windows accepts only an authenticated Mac extended-display offer. Legacy
//! single-window sharing is not a source or a viewer mode.
mod layout_restore;
mod media;
mod performance;
mod placement;
mod recovery;
mod request;
mod screen;
#[cfg(target_os = "macos")]
mod shuttle;
mod snapshot;
mod startup;
pub(crate) mod timing;
#[cfg(target_os = "macos")]
mod windows;
pub(crate) mod wire;
mod workspace;
use crate::{
    api::{ApiError, ApiEvent, ApiResult},
    node::{Node, lock},
    streams::{
        StreamModule,
        window_share::{LaneLoss, WindowStreams},
    },
    threads::input::InputCommand,
};
use layout_restore::LayoutGuard;
use oink_foundation::{DeviceId, input::MouseButton, session::Boot, window_share::*};
use oink_network::link::{ModuleEvent, ModulePort};
pub(crate) use request::recording;
use screen::ExtendedScreen;
use snapshot::Snapshot;
pub(crate) use startup::StartupMode;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use wire::Action;

/// Viewer sizes arrive continuously while a window is dragged; resize the
/// extended display once the size has settled.
const RESIZE_SETTLE: Duration = Duration::from_millis(300);

struct Prepared {
    media: media::Media,
    target_fps: u32,
    screen: Arc<Mutex<ExtendedScreen>>,
    layout: LayoutGuard,
    geometry: WindowGeometry,
    source_display_key: String,
}

impl Prepared {
    /// A stop can overtake the queued preparation result. Drain capture and
    /// retire the native display before attempting the old layout's cleanup.
    async fn discard(result: Result<Self, String>) {
        if let Ok(prepared) = result {
            prepared.media.sender.close().await;
            let _ = tokio::task::spawn_blocking(move || drop(prepared.screen)).await;
            drop(prepared.layout);
        }
    }
}

struct Resized {
    actual_hz: u32,
    rect: WindowRect,
    mode: DisplayMode,
    viewer: ViewerSize,
}

async fn verify_screen(screen: &Arc<Mutex<ExtendedScreen>>) -> Result<(), String> {
    let screen = Arc::clone(screen);
    tokio::task::spawn_blocking(move || lock(&screen).verify_binding())
        .await
        .map_err(|error| error.to_string())?
}

/// An answer acknowledgement often carries precisely the geometry in the
/// offer. It can establish a binding without changing the input revision.
fn accept_viewer_key(view: &mut WindowSession, key: Option<String>) -> Result<bool, &'static str> {
    if view.direction != WindowDirection::Viewer || view.state != WindowState::Ready || !view.display {
        return Ok(false);
    }
    if view.source_display_key == key {
        return Ok(false);
    }
    if view.source_display_key.is_some() || !key.as_deref().is_some_and(valid_source_display_key) {
        return Err(screen::IDENTITY_LOST);
    }
    view.source_display_key = key;
    Ok(true)
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::InvalidArgument {
        message: message.into(),
    }
}
fn unavailable(message: impl Into<String>) -> ApiError {
    ApiError::Unavailable {
        message: message.into(),
    }
}
fn state_error(message: impl Into<String>) -> ApiError {
    ApiError::InvalidState {
        message: message.into(),
    }
}
fn unsupported() -> ApiError {
    ApiError::Unsupported {
        message:
            "extended_display_unsupported: the paired device must update Oink-H to show this Mac's extended display"
                .into(),
    }
}

/// Describes the extended display in the offer's window slot: a viewer of the
/// first release never receives it, as those peers lack the display capability.
fn display_window(peer: DeviceId, name: &str, rect: WindowRect) -> WindowInfo {
    let mut app_name = if name.trim().is_empty() { "Mac" } else { name }.to_string();
    while app_name.len() > 1024 {
        app_name.pop();
    }
    WindowInfo {
        id: screen::display_serial(peer),
        pid: i32::try_from(std::process::id()).unwrap_or(i32::MAX),
        app_name,
        title: "Extended display".into(),
        rect,
    }
}
fn session_id() -> ApiResult<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|e| unavailable(e.to_string()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn placeholder(peer: DeviceId, id: String, name: &str, direction: WindowDirection) -> WindowSession {
    // Placeholder until the extended display exists; the offer carries its real rectangle.
    let (width, height) = encode_size(DEFAULT_SCREEN_POINTS, None);
    let placeholder = WindowRect {
        x: 0.,
        y: 0.,
        width: DEFAULT_SCREEN_POINTS.0 as f64,
        height: DEFAULT_SCREEN_POINTS.1 as f64,
    };
    let geometry = WindowGeometry {
        revision: 1,
        rtp_timestamp: None,
        rect: placeholder,
        width,
        height,
    };
    WindowSession {
        id,
        peer,
        source_window: display_window(peer, name, placeholder),
        geometry,
        direction,
        state: WindowState::Connecting,
        offer_sdp: None,
        error: None,
        display: true,
        source_display_key: None,
        workspace: None,
    }
}

type Reply<T> = std::sync::mpsc::SyncSender<ApiResult<T>>;
enum Command {
    RequestDisplay {
        peer: DeviceId,
        reply: Reply<WindowSession>,
    },
    Start {
        peer: DeviceId,
        dock: bool,
        reply: Reply<WindowSession>,
    },
    Control {
        id: String,
        command: DisplayCommand,
        reply: Reply<()>,
    },
    Report {
        id: String,
        visible: bool,
        resolution: DisplayResolution,
        reply: Reply<()>,
    },
    Performance {
        id: String,
        reply: Reply<DisplayPerformance>,
    },
    Playback {
        id: String,
        sample: ViewerSample,
        reply: Reply<()>,
    },
    #[cfg(target_os = "macos")]
    LocalWindow {
        ticket: shuttle::Ticket,
        job: shuttle::Job,
    },
    Answer {
        id: String,
        epoch: u32,
        sdp: String,
        reply: Reply<()>,
    },
    Interrupted {
        id: String,
        epoch: u32,
        reply: Reply<()>,
    },
    Reoffered {
        id: String,
        epoch: u32,
        result: Result<media::Media, String>,
    },
    Presented {
        id: String,
        revision: u64,
        points: Vec<PresentedPoint>,
        reply: Reply<()>,
    },
    Prepared {
        id: String,
        // Keep the layout guard out of every input and resize queue slot.
        result: Box<Result<Prepared, String>>,
    },
    /// Viewer side: the local picture area changed.
    ViewerSize {
        id: String,
        size: ViewerSize,
    },
    /// Source side: the extended display finished resizing.
    Resized {
        id: String,
        result: Result<Resized, String>,
    },
    Answered {
        id: String,
        epoch: u32,
        result: Result<(), String>,
    },
    Surface {
        surface: WindowSurface,
        generation: u64,
    },
}
#[derive(Clone, Debug)]
pub(crate) struct Handle {
    tx: mpsc::Sender<Command>,
    snapshot: Arc<Mutex<Snapshot>>,
    peers: Arc<Mutex<Vec<DeviceId>>>,
    sources: Arc<Mutex<Vec<DeviceId>>>,
    input: std::sync::Weak<crate::threads::input::InputThread>,
    surface_generation: Arc<std::sync::atomic::AtomicU64>,
    surface_gate: Arc<Mutex<()>>,
    wake: Arc<tokio::sync::Notify>,
}
impl Handle {
    pub fn sessions(&self) -> Vec<WindowSession> {
        if self.tx.is_closed() {
            return Vec::new();
        }
        lock(&self.snapshot).sessions()
    }
    fn request<T>(&self, make: impl FnOnce(Reply<T>) -> Command) -> ApiResult<T> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.tx
            .try_send(make(tx))
            .map_err(|_| unavailable("Window sharing is busy or stopped"))?;
        rx.recv_timeout(Duration::from_secs(30))
            .map_err(|_| unavailable("Window sharing timed out"))?
    }
    #[cfg(not(target_os = "macos"))]
    pub fn move_active(&self, id: String) -> ApiResult<WindowTransfer> {
        if !valid_session_id(&id) {
            return Err(invalid("Invalid display session"));
        }
        Err(ApiError::Unsupported {
            message: "Moving windows requires a Mac source".into(),
        })
    }
    /// Peers that can show this Mac's extended display.
    pub fn display_peers(&self) -> Vec<DeviceId> {
        lock(&self.peers).clone()
    }
    /// Opens an empty extended display shown on `peer`.
    pub fn start(&self, peer: DeviceId, dock: bool) -> ApiResult<WindowSession> {
        if !self.display_peers().contains(&peer) {
            return Err(unsupported());
        }
        self.request(|reply| Command::Start { peer, dock, reply })
    }
    pub fn answer(&self, id: String, sdp: String) -> ApiResult<()> {
        self.answer_at(id, 0, sdp)
    }
    pub fn answer_at(&self, id: String, epoch: u32, sdp: String) -> ApiResult<()> {
        if !valid_session_id(&id) || !wire::valid_sdp(&sdp) {
            return Err(invalid("Invalid window-share answer"));
        }
        self.request(|reply| Command::Answer { id, epoch, sdp, reply })
    }
    pub fn interrupted(&self, id: String, epoch: u32) -> ApiResult<()> {
        if !valid_session_id(&id) || epoch == 0 {
            return Err(invalid("Invalid media generation"));
        }
        self.request(|reply| Command::Interrupted { id, epoch, reply })
    }
    pub fn presented(&self, id: String, revision: u64, points: Vec<PresentedPoint>) -> ApiResult<()> {
        if !valid_session_id(&id) || revision == 0 || !(1..=256).contains(&points.len()) {
            return Err(invalid("Invalid presentation batch"));
        }
        self.request(|reply| Command::Presented {
            id,
            revision,
            points,
            reply,
        })
    }
    /// Reports the viewer's picture area so the source can match its extended display.
    pub fn viewer_size(&self, id: String, size: ViewerSize) -> ApiResult<()> {
        if !valid_session_id(&id) || !size.valid() {
            return Err(invalid("Invalid viewer size"));
        }
        self.tx
            .try_send(Command::ViewerSize { id, size })
            .map_err(|_| unavailable("Window sharing is busy or stopped"))
    }
    pub fn surface(&self, mut surface: WindowSurface) -> ApiResult<()> {
        if !valid_session_id(&surface.session_id) {
            return Err(invalid("Invalid viewer session"));
        }
        let session = self
            .sessions()
            .into_iter()
            .find(|s| {
                s.id == surface.session_id && s.direction == WindowDirection::Viewer && s.state == WindowState::Ready
            })
            .ok_or_else(|| state_error("Viewer is not ready"))?;
        if !surface.focused || !surface.visible || !surface.media_ready {
            // Withdrawal is authoritative even when a hidden webview has no layout
            // or its final DOM notification used the preceding frame geometry.
            surface.geometry_revision = session.geometry.revision;
            if !surface.content_rect.valid() {
                surface.content_rect = WindowRect {
                    x: 0.,
                    y: 0.,
                    width: 1.,
                    height: 1.,
                };
            }
        }
        if !surface.valid() {
            return Err(invalid("Invalid viewer bounds"));
        }
        let _surface_gate = lock(&self.surface_gate);
        let generation = self
            .surface_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel)
            + 1;
        if !surface.focused || !surface.visible || !surface.media_ready {
            if let Some(input) = self.input.upgrade() {
                input.send(InputCommand::WindowShareSurface {
                    peer: session.peer,
                    surface,
                });
            }
            return Ok(());
        }
        let session_id = surface.session_id.clone();
        self.tx.try_send(Command::Surface { surface, generation }).map_err(|_| {
            if let Some(input) = self.input.upgrade() {
                input.send(InputCommand::WindowShareRelease { session_id });
            }
            unavailable("Window sharing is busy or stopped")
        })
    }
    pub fn stop(&self, id: String) -> ApiResult<()> {
        self.stop_at(id, None)
    }
    pub fn stop_at(&self, id: String, epoch: Option<u32>) -> ApiResult<()> {
        if !valid_session_id(&id) {
            return Err(invalid("Invalid session"));
        }
        {
            let mut snapshot = lock(&self.snapshot);
            if epoch.is_some_and(|e| !snapshot.viewer_at(&id, e)) {
                return Err(state_error("Retired viewer generation"));
            }
            if !snapshot.stop(&id)? {
                return Ok(());
            }
        }
        let _surface_gate = lock(&self.surface_gate);
        self.surface_generation
            .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        if let Some(input) = self.input.upgrade() {
            input.send(InputCommand::WindowShareRelease { session_id: id.clone() });
        }
        self.wake.notify_one();
        Ok(())
    }
}

// Only adjacent absolute positions from one physical route can supersede
// each other. Keep the entire winning report, including its timing identity.
// The caller also checks the destination and excludes returned Mac input.
pub(crate) fn replaces_pointer(next: &WindowInput, previous: &WindowInput) -> bool {
    matches!(next.event, WindowInputEvent::Pointer { .. })
        && matches!(previous.event, WindowInputEvent::Pointer { .. })
        && next.sequence > previous.sequence
        && next.origin == previous.origin
        && next.geometry_revision == previous.geometry_revision
        && next.session_id == previous.session_id
        && next.valid()
        && previous.valid()
}

// A 1 kHz mouse can outpace serial drag event delivery on macOS. Keep only
// the newest absolute position between posts, without delaying the first move.
const DRAG_INTERVAL: Duration = Duration::from_millis(5);

struct Drag {
    origin: Boot,
    started: Instant,
    posted: Option<Instant>,
    next: Option<Instant>,
    pending: Option<WindowInput>,
    received: u64,
    moves: u64,
    max_gap: Duration,
}

#[derive(Default)]
struct DragPacer {
    active: Option<Drag>,
    source: bool,
}

impl DragPacer {
    fn deadline(&self) -> Option<Instant> {
        let drag = self.active.as_ref()?;
        drag.pending.as_ref()?;
        drag.next
    }

    fn flush(&mut self, now: Instant) -> Option<WindowInput> {
        let drag = self.active.as_mut()?;
        let point = drag.pending.take()?;
        // The viewer has already paced the drag. Allow one early arrival on
        // the Mac so a compressed network interval needn't wait for a second
        // timer. Charge it against the next slot; neither idle time nor a
        // forced flush before an edge can accumulate a burst of credits.
        drag.next = Some(if self.source {
            match drag.next {
                None => now,
                Some(due) if due <= now => (due + DRAG_INTERVAL).max(now),
                Some(_) => now + DRAG_INTERVAL,
            }
        } else {
            now + DRAG_INTERVAL
        });
        if let Some(last) = drag.posted.replace(now) {
            drag.max_gap = drag.max_gap.max(now.duration_since(last));
        }
        drag.moves += 1;
        Some(point)
    }

    /// Called only for authenticated, in-order input in this session and geometry.
    /// Non-motion events are ordering barriers, including the final button up.
    fn push(&mut self, peer: DeviceId, input: WindowInput, now: Instant) -> [Option<WindowInput>; 2] {
        if matches!(input.event, WindowInputEvent::Pointer { .. })
            && let Some(drag) = self.active.as_mut().filter(|d| d.origin == input.origin)
        {
            drag.received += 1;
            drag.pending = Some(input);
            if drag.next.is_some_and(|due| now < due) {
                return [None, None];
            }
            return [self.flush(now), None];
        }
        let tail = self.flush(now);
        if let WindowInputEvent::Button {
            button: MouseButton::Left,
            pressed,
        } = input.event
            && input.origin.device_id == peer
        {
            self.finish(now);
            if pressed {
                self.active = Some(Drag {
                    origin: input.origin,
                    started: now,
                    posted: None,
                    next: None,
                    pending: None,
                    received: 0,
                    moves: 0,
                    max_gap: Duration::ZERO,
                });
            }
        }
        [tail, Some(input)]
    }

    /// Closing, changing geometry or releasing the input route retires any tail.
    fn finish(&mut self, now: Instant) {
        if let Some(drag) = self.active.take().filter(|drag| drag.moves > 0) {
            tracing::info!(
                received_moves = drag.received,
                moves = drag.moves,
                duration_ms = now.duration_since(drag.started).as_millis() as u64,
                max_move_gap_us = drag.max_gap.as_micros() as u64,
                "extended display drag input"
            );
        }
    }
}

struct Session {
    viewer_initiated: bool,
    view: WindowSession,
    source_scope: Option<String>,
    viewer_reported: bool,
    metrics: performance::Measurements,
    timing: timing::Timing,
    recovery: recovery::Recovery,
    target_fps: u32,
    #[cfg(target_os = "macos")]
    local_windows: Option<shuttle::LocalWindows>,
    sender: Option<Arc<oink_video::Sender>>,
    /// Source only: the extended display.
    screen: Option<Arc<Mutex<ExtendedScreen>>>,
    /// Source only: restores the peer's layout position once the display is gone.
    layout: Option<LayoutGuard>,
    /// Source: the latest requested viewer size. Viewer: the last size sent.
    viewer: Option<ViewerSize>,
    resizing: bool,
    preparing: Option<tokio::task::JoinHandle<()>>,
    input_active: bool,
    last_input: u64,
    drag: DragPacer,
    opened: Instant,
}

impl Session {
    fn new(view: WindowSession, viewer_initiated: bool) -> Self {
        Self {
            viewer_initiated,
            drag: DragPacer {
                source: view.direction == WindowDirection::Source,
                active: None,
            },
            view,
            source_scope: None,
            viewer_reported: false,
            metrics: Default::default(),
            timing: Default::default(),
            recovery: Default::default(),
            target_fps: DEFAULT_VIDEO_FPS,
            #[cfg(target_os = "macos")]
            local_windows: None,
            sender: None,
            screen: None,
            layout: None,
            viewer: None,
            resizing: false,
            preparing: None,
            input_active: false,
            last_input: 0,
            opened: Instant::now(),
        }
    }

    /// Consume one run from the already-received, bounded batch. Never wait
    /// for a successor or carry hover over to another turn of the owner.
    fn next_viewer_input(
        &mut self,
        local: Boot,
        batch: &mut std::vec::Drain<'_, (DeviceId, WindowInput)>,
        now: Instant,
    ) -> Option<(DeviceId, [Option<WindowInput>; 2])> {
        let (peer, mut input) = batch.next()?;
        let mut skipped = 0;
        if input.origin == local && input.sequence > self.last_input {
            while let Some((target, next)) = batch.as_slice().first()
                && *target == peer
                && replaces_pointer(next, &input)
            {
                input = batch.next().unwrap().1;
                skipped += 1;
            }
        }
        let before = self.last_input;
        let events = self.viewer_input(local.device_id, peer, input, now);
        if skipped > 0
            && self.last_input > before
            && let Some(drag) = self.drag.active.as_mut().filter(|drag| drag.origin == local)
        {
            drag.received += skipped;
        }
        Some((peer, events))
    }

    /// Pace local Windows drags before serialization. An old pointer must
    /// never displace a newer pending one, even while changing displays.
    fn viewer_input(
        &mut self,
        local: DeviceId,
        peer: DeviceId,
        input: WindowInput,
        now: Instant,
    ) -> [Option<WindowInput>; 2] {
        if self.view.direction != WindowDirection::Viewer
            || self.view.state != WindowState::Ready
            || self.recovery.pending()
            || self.view.workspace.as_ref().is_some_and(|w| !w.visible)
            || self.view.peer != peer
            || self.view.id != input.session_id
            || self.view.geometry.revision != input.geometry_revision
            || self.last_input >= input.sequence
        {
            return [None, None];
        }
        self.last_input = input.sequence;
        let release = matches!(input.event, WindowInputEvent::Release);
        let events = self.drag.push(local, input, now);
        if release {
            self.drag.finish(now);
        }
        events
    }

    /// Source only. A native drag owns the pointer: forget viewer input up to
    /// `sequence` and keep the session. Returns whether the input thread still
    /// holds input for it.
    fn suspend_input(&mut self, sequence: u64, now: Instant) -> bool {
        self.drag.finish(now);
        self.last_input = sequence;
        std::mem::take(&mut self.input_active)
    }

    fn viewer_tail(&mut self, now: Instant) -> Option<WindowInput> {
        if self.view.direction != WindowDirection::Viewer
            || self.view.state != WindowState::Ready
            || self.drag.deadline()? > now
        {
            return None;
        }
        self.drag.flush(now).filter(|input| {
            self.view.id == input.session_id
                && self.view.geometry.revision == input.geometry_revision
                && input.sequence == self.last_input
        })
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(task) = self.preparing.take() {
            task.abort();
        }
    }
}
#[derive(Default)]
struct CaptureUpdate {
    geometry: Option<(String, WindowGeometry)>,
    error: Option<(String, String)>,
}
struct Owner {
    node: Node,
    streams: WindowStreams,
    handle: Handle,
    session: Option<Session>,
    retired: VecDeque<(DeviceId, String)>,
    updates: Arc<Mutex<CaptureUpdate>>,
    update_wake: Arc<tokio::sync::Notify>,
    resize_deadline: Option<tokio::time::Instant>,
}
// A local Stop may have had no working lane for Close. Answer the original
// peer's next recovery probe, never an unknown ID or another Close.
fn retired_close(retired: &VecDeque<(DeviceId, String)>, peer: DeviceId, action: Action) -> Option<Action> {
    let id = match action {
        Action::Rejoin { id, .. }
        | Action::RejoinAck { id, .. }
        | Action::Reoffer { id, .. }
        | Action::Reanswer { id, .. } => id,
        _ => return None,
    };
    retired
        .iter()
        .any(|(device, old)| *device == peer && *old == id)
        .then_some(Action::Close { id, reason: None })
}

impl Owner {
    async fn post_viewer_input(&mut self, peer: DeviceId, input: WindowInput) {
        // A drag tail and its edge share a batch. The first post may have
        // retired the lane, or Stop may have withdrawn the current surface.
        let posted = {
            let snapshot = lock(&self.handle.snapshot);
            if !snapshot.viewer_can_post(peer, &input) {
                return;
            }
            self.streams.send(peer, &Action::Input { input })
        };
        if posted.is_err() {
            self.transport_lost().await;
        }
    }

    fn publish(&mut self) {
        self.complete_recovery();
        let Some(session) = &self.session else {
            return;
        };
        let held = session.recovery.pending();
        // Local SDP completion is not proof of a restored desktop. Leave
        // both UIs and the native input gate on the last connecting snapshot
        // until the matching observation and (when visible) picture arrive.
        if held && session.view.state == WindowState::Ready {
            return;
        }
        let session = lock(&self.handle.snapshot).publish(&session.view, session.viewer_initiated);
        self.arm_timing();
        if !held && let Some(dock) = workspace::dock(&session, self.node.id()) {
            self.input(InputCommand::WindowShareDock(Some(dock)));
        }
        self.node.refresh_display_hotkey();
        self.node.emit(ApiEvent::WindowShare { session });
    }
    fn input(&self, command: InputCommand) {
        if let Ok(input) = self.node.input_thread() {
            input.send(command);
        }
    }
    fn send_geometry(&mut self, peer: DeviceId, id: String, geometry: WindowGeometry) -> bool {
        let Some(session) = self.session.as_ref().filter(|s| s.view.id == id && s.view.peer == peer) else {
            return false;
        };
        let negotiated = self.streams.display_key(peer);
        let key = lock(&self.handle.snapshot).outgoing_key(&session.view, negotiated);
        let action = Action::Geometry {
            id,
            geometry,
            source_display_key: key,
        };
        self.streams.send(peer, &action).is_ok()
    }
    async fn close(&mut self, error: Option<String>, notify: bool) {
        let Some(mut session) = self.session.take() else {
            return;
        };
        tracing::info!(
            reason = error.as_deref().unwrap_or("none"),
            notify_peer = notify,
            "extended display session closed"
        );
        lock(&self.handle.snapshot).revoke(&session.view.id);
        self.node.refresh_display_hotkey();
        let startup = StartupMode::confirmed(&session)
            .or(session.recovery.last_mode)
            .zip(session.source_scope.take());
        session.timing = Default::default();
        session.view.source_display_key = None;
        session.drag.finish(Instant::now());
        if let Some(task) = session.preparing.take() {
            task.abort();
        }
        self.input(InputCommand::WindowShareRelease {
            session_id: session.view.id.clone(),
        });
        session.view.workspace = None;
        self.input(InputCommand::WindowShareDock(None));
        if notify {
            let _ = self.streams.send(
                session.view.peer,
                &Action::Close {
                    id: session.view.id.clone(),
                    reason: error.clone(),
                },
            );
        }
        if let Some(sender) = session.sender.take() {
            sender.close().await;
        }
        if let Some(draining) = session.recovery.draining.take() {
            let _ = draining.await;
        }
        if let Some(screen) = session.screen.take() {
            // Close video and revoke input before native relocation. The final
            // display-drop sweep handles any windows that AX couldn't move.
            #[cfg(target_os = "macos")]
            if let Some(windows) = session.local_windows.take() {
                windows.retire(&screen, session.view.geometry.rect).await;
            }
            let node = self.node.clone();
            let peer = session.view.peer;
            let _ = tokio::task::spawn_blocking(move || {
                drop(screen);
                if let Some((mode, scope)) = startup {
                    mode.remember(&node, peer, scope);
                }
            })
            .await;
        }
        // Restores the peer's layout position once the display has left the layout.
        drop(session.layout.take());
        self.resize_deadline = None;
        session.view.state = if error.is_some() {
            WindowState::Failed
        } else {
            WindowState::Closed
        };
        session.view.error = error;
        session.view.offer_sdp = None;
        let closed = lock(&self.handle.snapshot).publish(&session.view, session.viewer_initiated);
        self.node.emit(ApiEvent::WindowShare { session: closed });
        self.retired
            .push_back((session.view.peer, std::mem::take(&mut session.view.id)));
        if self.retired.len() > 64 {
            self.retired.pop_front();
        }
    }
    async fn begin(&mut self, peer: DeviceId, request_id: Option<String>, dock: bool) -> ApiResult<WindowSession> {
        if !cfg!(target_os = "macos") || !self.node.inner.native_services {
            return Err(ApiError::Unsupported {
                message: "Extended displays require a native macOS session".into(),
            });
        }
        if request::source_paused(&self.node) {
            return Err(state_error(request::PAUSED));
        }
        if self.session.is_some() {
            return Err(state_error("Stop the active extended display first"));
        }
        if !self.streams.viewer_peer(peer) {
            return Err(unsupported());
        }
        let (link, media_peer_address) = self
            .node
            .links()?
            .links()
            .by_peer(peer)
            .filter(|link| {
                link.path == oink_network::link::LinkPath::Direct && link.state == oink_network::link::LinkState::Ready
            })
            .and_then(|link| link.remote_address.map(|address| (link.link, address)))
            .ok_or_else(|| unavailable("Window video requires a direct Oink-H connection"))?;
        let viewer_initiated = request_id.is_some();
        // Refuse before the extended display exists. Creating one rearranges
        // the Mac's screens, and its capture could not start anyway. A viewer's
        // request is checked after its grant, in the task below.
        if !viewer_initiated {
            tokio::task::spawn_blocking(request::verify_local_source)
                .await
                .map_err(|e| unavailable(e.to_string()))?
                .map_err(unavailable)?;
        }
        let id = match request_id {
            Some(id) => id,
            None => session_id()?,
        };
        let mut view = placeholder(
            peer,
            id.clone(),
            &self.node.device_name(self.node.id()),
            WindowDirection::Source,
        );
        view.workspace = self.streams.workspace_state(peer);
        let scope = view
            .workspace
            .as_ref()
            .and_then(|_| self.node.display_session_scope(peer));
        let startup = StartupMode::load(&self.node, scope.as_deref(), view.workspace.as_mut());
        let (mode, requested_hz) = startup.request(self.streams.flexible_video(peer));
        let (width, height) = mode.pixels;
        view.geometry.width = width;
        view.geometry.height = height;
        view.geometry.rect.width = f64::from(mode.points.0);
        view.geometry.rect.height = f64::from(mode.points.1);
        view.source_window.rect = view.geometry.rect;
        let dock = dock && view.workspace.is_some();
        let epoch = recovery::epoch(&view);
        let media = self.media_start(&id, epoch)?;
        let tx = self.handle.tx.clone();
        let mut layout = LayoutGuard::capture(&self.node, peer, &id);
        let start = request::SourceStart {
            node: self.node.clone(),
            peer,
            id: id.clone(),
            link,
            address: media_peer_address,
            epoch,
            viewer_initiated,
        };
        let mut session = Session::new(view.clone(), viewer_initiated);
        session.source_scope = scope;
        session.pin_transport(&self.node)?;
        self.input(InputCommand::WindowShareOpening);
        self.session = Some(session);
        self.publish();
        let task = tokio::spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(20), async {
                // A detached blocking open still drops (and so cleans up) its screen
                // if this task is cancelled or times out meanwhile.
                let (start, screen, rect, actual_hz) = tokio::task::spawn_blocking(move || {
                    if viewer_initiated {
                        request::verify_remote_source(&start.node, peer)?;
                    }
                    start.check()?;
                    let (screen, rect, actual_hz) = ExtendedScreen::open(&start.node, peer, mode, requested_hz, dock)?;
                    Ok::<_, String>((start, screen, rect, actual_hz))
                })
                .await
                .map_err(|e| e.to_string())??;
                let geometry = WindowGeometry {
                    revision: 1,
                    rtp_timestamp: None,
                    rect,
                    width,
                    height,
                };
                let display = screen.display_id();
                let source_display_key = screen.source_display_key().to_owned();
                let screen = Arc::new(Mutex::new(screen));
                // A rapid reopen can reuse a UUID before the previous layout
                // disappears. It remains this screen's native identity, even
                // when we cannot attribute a layout displacement to it.
                layout.opened(&source_display_key).await;
                if let Err(error) = verify_screen(&screen).await {
                    let _ = tokio::task::spawn_blocking(move || drop(screen)).await;
                    return Err(error);
                }
                if let Err(error) = start.check() {
                    let _ = tokio::task::spawn_blocking(move || drop(screen)).await;
                    return Err(error);
                }
                let target_fps = requested_hz.min(actual_hz);
                let media = match media
                    .open(display, geometry, target_fps, media_peer_address, true)
                    .await
                {
                    Ok(media) => media,
                    Err(error) => {
                        let _ = tokio::task::spawn_blocking(move || drop(screen)).await;
                        return Err(error);
                    }
                };
                tracing::info!(
                    width,
                    height,
                    requested_hz,
                    actual_hz,
                    target_fps,
                    "extended display initial mode"
                );
                Ok(Prepared {
                    media,
                    target_fps,
                    screen,
                    layout,
                    geometry,
                    source_display_key,
                })
            })
            .await
            .unwrap_or_else(|_| Err("Extended display preparation timed out".into()));
            if let Err(mpsc::error::SendError(Command::Prepared { result, .. })) = tx
                .send(Command::Prepared {
                    id,
                    result: Box::new(result),
                })
                .await
            {
                Prepared::discard(*result).await;
            }
        });
        self.session.as_mut().expect("published source session").preparing = Some(task);
        Ok(view)
    }
    async fn prepared(&mut self, id: String, result: Result<Prepared, String>) {
        if !self
            .session
            .as_ref()
            .is_some_and(|s| s.view.id == id && s.view.direction == WindowDirection::Source && s.preparing.is_some())
        {
            Prepared::discard(result).await;
            return;
        }
        let cancelled = lock(&self.handle.snapshot).stopping(&id);
        if cancelled {
            self.close(None, true).await;
            Prepared::discard(result).await;
            return;
        }
        let Prepared {
            media: media::Media { sender, sdp },
            target_fps,
            screen,
            layout,
            geometry,
            source_display_key,
        } = match result {
            Ok(value) => value,
            Err(error) => {
                self.close(Some(error), true).await;
                return;
            }
        };
        let latest = lock(&self.updates)
            .geometry
            .as_ref()
            .filter(|(session_id, geometry)| session_id == &id && geometry.valid())
            .map(|(_, geometry)| *geometry);
        let session = self.session.as_mut().expect("validated session");
        // The extended display replaces the placeholder; an RTP-anchored copy of
        // the same revision may already have arrived from the sender.
        session.view.geometry = geometry;
        session.view.source_display_key = Some(source_display_key);
        if let Some(workspace) = session.view.workspace.as_mut() {
            workspace.docked_to = lock(&screen).docked_to().map(str::to_owned);
        }
        session.view.source_window.rect = geometry.rect;
        if let Some(geometry) = latest
            && geometry_newer(session.view.geometry, geometry)
        {
            session.view.geometry = geometry;
        }
        session.preparing = None;
        session.target_fps = target_fps;
        session.sender = Some(sender);
        session.screen = Some(screen);
        session.layout = Some(layout);
        if session.viewer.is_some() {
            self.resize_deadline = Some(tokio::time::Instant::now());
        }
        if let Some(error) = self.access_failure() {
            self.close(Some(error.into()), true).await;
            return;
        }
        let session = self.session.as_mut().expect("validated session");
        let peer = session.view.peer;
        let action = Action::Offer {
            id,
            window: session.view.source_window.clone(),
            geometry: session.view.geometry,
            sdp,
        };
        if self.node.link_config().map(|g| g.applied().paused).unwrap_or(true)
            || !self.streams.viewer_peer(peer)
            || self.streams.send(peer, &action).is_err()
        {
            self.close(Some("The paired connection is unavailable".into()), false)
                .await;
        }
    }
    async fn command(&mut self, command: Command) {
        match command {
            Command::RequestDisplay { peer, reply } => {
                let result = self.request_display(peer);
                let started = result.is_ok();
                if reply.send(result).is_err() && started {
                    self.close(None, true).await;
                }
            }
            Command::Control { id, command, reply } => {
                let _ = reply.send(self.control(id, command));
            }
            Command::Report {
                id,
                visible,
                resolution,
                reply,
            } => {
                let _ = reply.send(self.report(&id, visible, resolution));
            }
            Command::Interrupted { id, epoch, reply } => {
                let _ = reply.send(self.interrupted(&id, epoch).await);
            }
            Command::Reoffered { id, epoch, result } => self.reoffered(id, epoch, result).await,
            Command::Presented {
                id,
                revision,
                points,
                reply,
            } => {
                let _ = reply.send(self.presented(&id, revision, points));
            }
            Command::Performance { id, reply } => {
                let _ = reply.send(self.performance(&id));
            }
            Command::Playback { id, sample, reply } => {
                let _ = reply.send(self.playback(id, sample));
            }
            #[cfg(target_os = "macos")]
            Command::LocalWindow { ticket, job } => self.local_window(ticket, job),
            Command::Start { peer, dock, reply } => {
                let result = self.begin(peer, None, dock).await;
                let started = result.is_ok();
                if reply.send(result).is_err() && started {
                    self.close(None, true).await;
                }
            }
            Command::Prepared { id, result } => self.prepared(id, *result).await,
            Command::ViewerSize { id, size } => {
                let Some(session) = self.session.as_mut().filter(|s| {
                    s.view.id == id
                        && s.view.direction == WindowDirection::Viewer
                        && !s.pending_offer()
                        && s.view.display
                        && matches!(s.view.state, WindowState::Connecting | WindowState::Ready)
                        && s.viewer != Some(size)
                }) else {
                    return;
                };
                let peer = session.view.peer;
                let wire_size = size.for_peer(self.streams.display_refresh(peer));
                if self
                    .streams
                    .send(peer, &Action::ViewerSize { id, size: wire_size })
                    .is_ok()
                {
                    session.viewer = Some(size);
                }
            }
            Command::Resized { id, result } => self.resized(id, result).await,
            Command::Answered { id, epoch, result } => {
                if !self.session.as_ref().is_some_and(|s| {
                    s.view.id == id
                        && s.epoch() == epoch
                        && s.view.direction == WindowDirection::Source
                        && s.view.state == WindowState::Connecting
                        && s.sender.is_some()
                }) {
                    return;
                }
                let cancelled = lock(&self.handle.snapshot).stopping(&id);
                if cancelled {
                    self.close(None, true).await;
                    return;
                }
                if let Err(error) = result {
                    if self.recovery_deadline().is_some() && media::transient(&error) {
                        self.transport_lost().await;
                    } else {
                        self.close(Some(error), true).await;
                    }
                    return;
                }
                if let Err(reason) = self.verify_answer_screen().await {
                    if reason == request::INTERRUPTED {
                        self.transport_lost().await;
                    } else {
                        self.close(Some(reason), true).await;
                    }
                    return;
                }
                if let Some(error) = self.access_failure() {
                    self.terminate_or_hold(error).await;
                    return;
                }
                if !self.can_confirm() || !lock(&self.handle.snapshot).transport_current(&id, epoch) {
                    self.transport_lost().await;
                    return;
                }
                let session = self.session.as_mut().expect("validated answer session");
                session.preparing = None;
                session.view.state = WindowState::Ready;
                #[cfg(target_os = "macos")]
                if session.local_windows.is_none()
                    && let (Some(scope), Some(screen)) = (&session.source_scope, &session.screen)
                {
                    session.local_windows = Some(shuttle::LocalWindows::new(
                        &self.node,
                        scope.clone(),
                        !session.viewer_initiated,
                        lock(screen).display_id(),
                    ));
                }
                let peer = session.view.peer;
                let geometry = session.view.geometry;
                if self.node.link_config().map(|g| g.applied().paused).unwrap_or(true) {
                    self.close(Some(request::PAUSED.into()), true).await;
                    return;
                }
                if !self.send_geometry(peer, id, geometry) || !self.announce_dock() {
                    self.transport_lost().await;
                    return;
                }
                self.publish();
            }
            Command::Answer { id, epoch, sdp, reply } => {
                if !lock(&self.handle.snapshot).transport_current(&id, epoch) {
                    let _ = reply.send(Err(state_error("The viewer offer has expired")));
                    return;
                }
                if !self.can_confirm() {
                    if self.session.as_ref().is_some_and(|s| {
                        s.view.direction == WindowDirection::Viewer && s.view.state == WindowState::Connecting
                    }) {
                        self.hold_desktop().await;
                    }
                    let _ = reply.send(Err(state_error("The viewer offer has expired")));
                    return;
                }
                let result = if let Some(session) = self.session.as_mut().filter(|s| {
                    s.view.id == id
                        && s.epoch() == epoch
                        && s.view.direction == WindowDirection::Viewer
                        && !s.pending_offer()
                        && s.view.state == WindowState::Connecting
                }) {
                    let answer = if epoch > 1 {
                        Action::Reanswer { id, epoch, sdp }
                    } else {
                        Action::Answer { id, sdp }
                    };
                    if self.streams.send(session.view.peer, &answer).is_ok() {
                        session.view.state = WindowState::Ready;
                        session.view.offer_sdp = None;
                        self.publish();
                        self.announce_viewer_state()
                    } else {
                        Err(unavailable("The paired connection is unavailable"))
                    }
                } else {
                    let _ = reply.send(Err(state_error("The viewer session is no longer waiting")));
                    return;
                };
                if result.is_err() {
                    self.transport_lost().await;
                }
                let _ = reply.send(result);
            }
            Command::Surface { surface, generation } => {
                let gate = self.handle.surface_gate.clone();
                let _surface_gate = lock(&gate);
                if generation
                    != self
                        .handle
                        .surface_generation
                        .load(std::sync::atomic::Ordering::Acquire)
                {
                    return;
                }
                if let Some(session) = &self.session
                    && session.view.id == surface.session_id
                    && session.view.direction == WindowDirection::Viewer
                    && session.view.state == WindowState::Ready
                    && !session.recovery.pending()
                    && session.view.workspace.as_ref().is_none_or(|w| w.visible)
                    && surface.geometry_revision == session.view.geometry.revision
                {
                    self.input(InputCommand::WindowShareSurface {
                        peer: session.view.peer,
                        surface,
                    });
                }
            }
        }
    }
    async fn receive(&mut self, peer: DeviceId, action: Action) {
        if let Action::RequestDisplay { id } = action {
            self.accept_request(peer, id).await;
            return;
        }
        if let Action::Offer {
            id,
            window,
            geometry,
            sdp,
        } = action
        {
            // An offer is not a request to share the recipient's desktop. Only
            // a Windows viewer may consume it, and only for its own virtual display.
            if !self.node.inner.native_services
                || !self.streams.source_peer(peer)
                || window.id != screen::display_serial(self.node.id())
                || self.retired.iter().any(|(_, old)| old == &id)
            {
                return;
            }
            if self
                .session
                .as_ref()
                .is_some_and(|s| s.view.id == id && s.view.peer == peer)
            {
                if self.streams.display_source(peer)
                    && !lock(&self.handle.snapshot).stopping(&id)
                    && let Some(session) = self.session.as_mut()
                    && session.accept_requested_offer(peer, &id, window, geometry, sdp)
                {
                    self.input(InputCommand::WindowShareOpening);
                    self.publish();
                }
                return;
            }
            if self.session.is_some() {
                let _ = self.streams.send(
                    peer,
                    &Action::Close {
                        id,
                        reason: Some("Another share is already open".into()),
                    },
                );
                return;
            }
            let view = WindowSession {
                id,
                peer,
                source_window: window,
                geometry,
                direction: WindowDirection::Viewer,
                state: WindowState::Connecting,
                offer_sdp: Some(sdp),
                error: None,
                display: true,
                source_display_key: None,
                workspace: self.streams.workspace_state(peer),
            };
            let mut incoming = Session::new(view, false);
            if incoming.pin_transport(&self.node).is_err() {
                return;
            }
            self.input(InputCommand::WindowShareOpening);
            self.session = Some(incoming);
            self.publish();
            return;
        }
        if !self.session.as_ref().is_some_and(|s| {
            s.view.peer == peer
                && s.view.id == action.id()
                && (!s.pending_offer() || matches!(action, Action::Close { .. }))
        }) {
            if let Some(close) = retired_close(&self.retired, peer, action) {
                let _ = self.streams.send(peer, &close);
            }
            return;
        }
        // No new input, geometry or visibility reports from the retired
        // transport may enter while waiting for a replacement offer.
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.view.state == WindowState::Reconnecting)
            && !matches!(
                action,
                Action::Close { .. } | Action::Rejoin { .. } | Action::RejoinAck { .. } | Action::Reoffer { .. }
            )
        {
            return;
        }
        match action {
            Action::Rejoin { epoch, .. } => self.peer_rejoin(peer, epoch).await,
            Action::RejoinAck { epoch, .. } => self.peer_receipt(peer, epoch),
            Action::Reoffer {
                epoch, geometry, sdp, ..
            } => self.accept_reoffer(epoch, geometry, sdp).await,
            Action::Trace { id, revision, trace } => self.receive_trace(&id, revision, trace),
            Action::Control { id, command } => self.receive_control(id, command),
            Action::Encoder { .. } | Action::Playback { .. } => self.observe_performance(action),
            Action::ViewerState {
                id,
                visible,
                resolution,
            } => {
                if let Err(error) = self.receive_viewer_state(&id, visible, resolution) {
                    self.close(Some(error), true).await;
                }
            }
            Action::Dock { id, viewer_display } => {
                if !self.accept_dock(&id, viewer_display) {
                    self.close(Some(screen::IDENTITY_LOST.into()), true).await;
                }
            }
            Action::ViewerSize { size, .. } => {
                let mut size = size.for_peer(self.streams.display_refresh(peer));
                // Monitor Hz is a preference, not authority to raise the Mac's capture budget.
                size.refresh_hz = size.refresh_hz.min(60);
                if let Some(session) = self
                    .session
                    .as_mut()
                    .filter(|s| s.view.direction == WindowDirection::Source && s.view.display)
                {
                    session.viewer = Some(size);
                    self.resize_deadline = Some(tokio::time::Instant::now() + RESIZE_SETTLE);
                }
            }
            Action::Answer { id, sdp } => self.accept_answer(id, None, sdp).await,
            Action::Reanswer { id, epoch, sdp } => self.accept_answer(id, Some(epoch), sdp).await,
            Action::Close { reason, .. } => self.close(reason, false).await,
            Action::Geometry {
                geometry,
                source_display_key,
                ..
            } => {
                let can_confirm = self.can_confirm();
                let Some(session) = self
                    .session
                    .as_mut()
                    .filter(|s| s.view.direction == WindowDirection::Viewer)
                else {
                    return;
                };
                if session.recovery.pending() {
                    if session.view.state != WindowState::Ready || geometry.revision != session.view.geometry.revision {
                        return;
                    }
                    if !can_confirm {
                        // The matching anchor is a one-shot record. If the
                        // link proof lapsed, request a new one, not a replay.
                        self.hold_desktop().await;
                        return;
                    }
                }
                let changed = geometry_newer(session.view.geometry, geometry);
                if !changed && session.view.geometry != geometry {
                    return;
                }
                let binding_changed = match accept_viewer_key(&mut session.view, source_display_key) {
                    Ok(changed) => changed,
                    Err(error) => {
                        self.close(Some(error.into()), true).await;
                        return;
                    }
                };
                let confirmed = session.recovery.confirm_source();
                if changed {
                    if session.view.geometry.revision != geometry.revision {
                        session.timing = Default::default();
                    }
                    session.drag.finish(Instant::now());
                    session.view.geometry = geometry;
                    session.view.source_window.rect = geometry.rect;
                    let id = session.view.id.clone();
                    self.input(InputCommand::WindowShareRelease { session_id: id });
                }
                if changed || binding_changed || confirmed {
                    self.publish();
                }
            }
            Action::Input { input } => self.receive_input(peer, input).await,
            Action::Offer { .. } | Action::RequestDisplay { .. } => {}
        }
    }
    async fn accept_answer(&mut self, id: String, replacement: Option<u32>, sdp: String) {
        let Some(session) = self.session.as_ref().filter(|s| {
            s.view.id == id
                && s.view.direction == WindowDirection::Source
                && s.view.state == WindowState::Connecting
                && s.preparing.is_none()
                && replacement == (s.epoch() > 1).then(|| s.epoch())
        }) else {
            return;
        };
        let epoch = session.epoch();
        if !lock(&self.handle.snapshot).transport_current(&id, epoch) {
            return;
        }
        if !self.can_confirm() {
            self.hold_desktop().await;
            return;
        }
        let Some(sender) = session.sender.clone() else { return };
        let tx = self.handle.tx.clone();
        self.session.as_mut().expect("current offer").preparing = Some(tokio::spawn(async move {
            let result = tokio::time::timeout(Duration::from_secs(10), sender.answer(sdp))
                .await
                .map_err(|_| "Video answer timed out".to_string())
                .and_then(|r| r.map_err(|e| e.to_string()));
            let _ = tx.send(Command::Answered { id, epoch, result }).await;
        }));
    }

    /// Starts resizing the extended display to the latest viewer size, if needed.
    fn apply_resize(&mut self) {
        self.resize_deadline = None;
        let Some(session) = self.session.as_mut().filter(|s| {
            s.view.direction == WindowDirection::Source
                && !matches!(s.view.state, WindowState::Closed | WindowState::Failed)
        }) else {
            return;
        };
        let (Some(viewer), Some(screen), false) = (session.viewer, session.screen.clone(), session.resizing) else {
            return;
        };
        if session.sender.is_none() || session.recovery.pending() {
            return;
        }
        #[cfg(target_os = "macos")]
        if session.local_windows.as_ref().is_some_and(shuttle::LocalWindows::busy) {
            // Do not change the coordinate space underneath a bounded AX operation.
            self.resize_deadline = Some(tokio::time::Instant::now() + RESIZE_SETTLE);
            return;
        }
        let mode = viewer.display_mode(self.streams.flexible_video(session.view.peer));
        let requested_hz = mode.video_fps(viewer.refresh_hz);
        if lock(&screen).matches(mode, requested_hz) {
            return;
        }
        session.resizing = true;
        session.timing = Default::default();
        let source = self.node.clone();
        let snapshot = self.handle.snapshot.clone();
        let tx = self.handle.tx.clone();
        let id = session.view.id.clone();
        let epoch = session.epoch();
        tokio::spawn(async move {
            let resize_id = id.clone();
            let result = tokio::task::spawn_blocking(move || {
                let _observation = lock(&source.inner.profiles.native.observation_gate);
                // A queued blocking worker can outlive a closed session.
                let active = || lock(&snapshot).transport_current(&resize_id, epoch);
                if !active() {
                    return Err("The extended display session has ended".to_owned());
                }
                let (rect, actual_hz) = lock(&screen).resize(&source, mode, requested_hz, active)?;
                Ok(Resized {
                    rect,
                    mode,
                    viewer,
                    actual_hz,
                })
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
            let _ = tx.send(Command::Resized { id, result }).await;
        });
    }
    async fn resized(&mut self, id: String, result: Result<Resized, String>) {
        let Some(session) = self
            .session
            .as_mut()
            .filter(|s| s.view.id == id && s.view.direction == WindowDirection::Source)
        else {
            return;
        };
        session.resizing = false;
        let resized = match result {
            Ok(resized) => resized,
            Err(error) if error == screen::IDENTITY_LOST || error == screen::NOT_DEDICATED => {
                self.close(Some(error), true).await;
                return;
            }
            Err(error) => {
                // The display keeps its previous size and the stream continues.
                tracing::warn!(%error, "extended display resize failed");
                return;
            }
        };
        let (width, height) = resized.mode.pixels;
        let target_fps = resized.mode.video_fps(resized.viewer.refresh_hz).min(resized.actual_hz);
        tracing::info!(
            monitor_hz = resized.viewer.refresh_hz, display_hz = resized.actual_hz, target_fps,
            viewer_width = resized.viewer.width, viewer_height = resized.viewer.height,
            scale = resized.viewer.scale, points = ?resized.mode.points,
            density = resized.mode.density, width, height, "extended display mode"
        );
        session.target_fps = target_fps;
        let Some(sender) = session.sender.clone() else {
            // The native worker may have completed during a loss. Preserve
            // its actual mode, but never start a sender from a resize result.
            if session.recovery.pending()
                && let Some(geometry) = changed_picture(session.view.geometry, resized.rect, (width, height))
            {
                session.view.geometry = geometry;
                session.view.source_window.rect = geometry.rect;
            }
            return;
        };
        if let Err(error) = sender.set_frame_rate(target_fps) {
            tracing::warn!(%error, target_fps, "extended display frame rate change failed");
        }
        // Refresh-only transitions preserve the current input coordinates,
        // cursor revision and RTP anchor, even on an idle desktop.
        if let Some(geometry) = changed_picture(session.view.geometry, resized.rect, (width, height)) {
            if let Err(error) = sender.resize(geometry) {
                self.close(Some(error.to_string()), true).await;
                return;
            }
            session.view.geometry = geometry;
            session.view.source_window.rect = geometry.rect;
            session.drag.finish(Instant::now());
            session.input_active = false;
            self.input(InputCommand::WindowShareRelease { session_id: id });
            self.publish();
        }
        // A newer size may have arrived while the display was resizing.
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.viewer.is_some_and(|v| v != resized.viewer))
        {
            self.resize_deadline = Some(tokio::time::Instant::now());
        }
    }
    /// macOS may rearrange the desktop after the viewer size has settled.
    /// The video is still the same display, but the cursor and all absolute
    /// input need the new desktop origin. Never inject into unverified bounds.
    async fn sync_display_bounds(&mut self) -> bool {
        let Some(session) = self.session.as_mut().filter(|s| {
            s.view.direction == WindowDirection::Source && s.view.state == WindowState::Ready && !s.recovery.pending()
        }) else {
            return false;
        };
        let Some(sender) = session.sender.as_ref() else {
            return false;
        };
        let current = session.view.geometry;
        let bounds = if session.resizing {
            None
        } else {
            sender.display_bounds()
        };
        if bounds == Some(current.rect) {
            return true;
        }
        if !session.resizing
            && let Some(screen) = session.screen.as_ref()
            && let Err(error) = verify_screen(screen).await
        {
            self.close(Some(error), true).await;
            return false;
        }

        let id = session.view.id.clone();
        let peer = session.view.peer;
        session.drag.finish(Instant::now());
        let active = std::mem::take(&mut session.input_active);
        let next = bounds.and_then(|rect| relocated_geometry(current, rect));
        if let Some(next) = next {
            if let Err(error) = sender.resize(next) {
                self.close(Some(error.to_string()), true).await;
                return false;
            }
            session.timing = Default::default();
            session.view.geometry = next;
            session.view.source_window.rect = next.rect;
        }
        if active {
            self.input(InputCommand::WindowShareRelease { session_id: id.clone() });
        }
        if let Some(geometry) = next {
            tracing::info!(previous = ?current.rect, actual = ?geometry.rect,
                revision = geometry.revision, "extended display bounds synchronized");
            if !self.send_geometry(peer, id, geometry) {
                self.transport_lost().await;
            } else {
                self.publish();
            }
        }
        false
    }

    fn origin_current(&self, peer: DeviceId, origin: Boot) -> bool {
        if origin.device_id == self.node.id() {
            origin == self.node.inner.boot
        } else {
            self.node.links().ok().is_some_and(|links| {
                links.links().links.iter().any(|entry| {
                    entry.peer == peer
                        && entry.peer_boot == origin
                        && entry.state == oink_network::link::LinkState::Ready
                })
            })
        }
    }

    fn flush_drag_due(&mut self) {
        let Some(session) = self.session.as_mut() else { return };
        let Some(due) = session.drag.deadline() else { return };
        let now = Instant::now();
        if now < due {
            return;
        }
        let Some(input) = session.drag.flush(now) else { return };
        let peer = session.view.peer;
        if session.input_active
            && session.last_input == input.sequence
            && session.view.geometry.revision == input.geometry_revision
            && self.origin_current(peer, input.origin)
        {
            let snapshot = lock(&self.handle.snapshot);
            if !snapshot.input_blocked(&input.session_id) {
                self.input(InputCommand::WindowShareInput(input));
            }
        }
    }

    async fn receive_input(&mut self, peer: DeviceId, input: WindowInput) {
        let cancelled = lock(&self.handle.snapshot).stopping(&input.session_id);
        if cancelled {
            self.close(None, true).await;
            return;
        }
        let Some(session) = self.session.as_ref().filter(|session| {
            !session.recovery.pending()
                && input_admitted(&session.view, session.last_input, self.node.id(), peer, &input)
        }) else {
            return;
        };
        if !self.origin_current(peer, input.origin) {
            return;
        }
        if matches!(input.event, WindowInputEvent::Release) {
            self.input(InputCommand::WindowShareRelease {
                session_id: input.session_id.clone(),
            });
            if let Some(s) = self.session.as_mut() {
                s.drag.finish(Instant::now());
                s.input_active = false;
                s.last_input = input.sequence;
            }
            return;
        }
        let releasing = release_only(&input.event);
        let dnd_active = self.node.input_thread().is_ok_and(|thread| thread.status().dnd_active);
        if drag_blocks_input(dnd_active, &input.event) {
            // A cross-device drag owns the pointer and can cross the viewer on
            // its way. Withdraw viewer input until the drag ends. The extended
            // display stays open.
            let (session_id, sequence) = (input.session_id.clone(), input.sequence);
            if self
                .session
                .as_mut()
                .is_some_and(|session| session.suspend_input(sequence, Instant::now()))
            {
                self.input(InputCommand::WindowShareRelease { session_id });
            }
            return;
        }
        if !session.input_active && releasing {
            self.input(InputCommand::WindowShareRelease {
                session_id: input.session_id.clone(),
            });
            if let Some(session) = self.session.as_mut() {
                session.last_input = input.sequence;
            }
            return;
        }
        // Serialize admission through the synchronous queue pushes. Otherwise
        // withdrawal could enqueue Release before this event reopens the source.
        // No native work or async suspension occurs under the snapshot lock.
        let snapshot = lock(&self.handle.snapshot);
        if snapshot.input_blocked(&input.session_id) {
            return;
        }
        // The extended display behaves like any monitor: macOS focuses whatever
        // the injected pointer clicks, so input needs no window activation.
        if !session.input_active {
            let (session_id, geometry) = (session.view.id.clone(), session.view.geometry);
            self.input(InputCommand::WindowShareSource {
                session_id,
                peer,
                geometry,
            });
        }
        let session = self.session.as_mut().expect("validated input session");
        session.input_active = true;
        session.last_input = input.sequence;
        for event in session.drag.push(peer, input, Instant::now()).into_iter().flatten() {
            self.input(InputCommand::WindowShareInput(event));
        }
    }
    async fn captured(&mut self) {
        if let Some(reason) = self.access_failure() {
            self.terminate_or_hold(reason).await;
            return;
        }
        if self
            .session
            .as_ref()
            .is_some_and(|s| lock(&self.handle.snapshot).stopping(&s.view.id))
        {
            self.close(None, true).await;
            return;
        }
        let (geometry, error) = {
            let mut update = lock(&self.updates);
            (update.geometry.take(), update.error.take())
        };
        if let Some((id, error)) = error
            && self.session.as_ref().is_some_and(|s| s.view.id == id)
        {
            if media::transient(&error) {
                self.transport_lost().await;
            } else {
                self.close(Some(error), true).await;
            }
            return;
        }
        if let Some((id, geometry)) = geometry
            && geometry.valid()
            && let Some(session) = self.session.as_mut().filter(|s| {
                s.view.id == id
                    && s.view.direction == WindowDirection::Source
                    && geometry_newer(s.view.geometry, geometry)
            })
        {
            session.view.geometry = geometry;
            session.drag.finish(Instant::now());
            session.input_active = false;
            if session.preparing.is_some() {
                self.publish();
                return;
            }
            let peer = session.view.peer;
            self.input(InputCommand::WindowShareRelease { session_id: id.clone() });
            if !self.send_geometry(peer, id, geometry) {
                self.transport_lost().await;
            } else {
                self.publish();
            }
        }
    }
}

const VIEWER_INPUT_BATCH: usize = 32;

// Another select branch can win with input ready, or more reports can arrive
// while we reconcile transport and geometry. Serve them in this turn too,
// without waiting to fill a batch or extending its original work limit.
fn take_ready_inputs(inputs: &mut mpsc::Receiver<(DeviceId, WindowInput)>, batch: &mut Vec<(DeviceId, WindowInput)>) {
    if !inputs.is_empty() {
        while batch.len() < VIEWER_INPUT_BATCH
            && let Ok(item) = inputs.try_recv()
        {
            batch.push(item);
        }
    }
}

pub(crate) fn start(node: Node, mut port: ModulePort) -> anyhow::Result<(Handle, tokio::task::JoinHandle<()>)> {
    let group = node.link_config()?;
    let input = node.input_thread()?;
    let streams = WindowStreams::new(node.links()?, group.clone());
    let wake = streams.wake();
    let (tx, mut commands) = mpsc::channel(64);
    let (out, mut inputs) = mpsc::channel(256);
    input.send(InputCommand::WindowShareOutput(out));
    let update_wake = Arc::new(tokio::sync::Notify::new());
    let handle = Handle {
        tx,
        snapshot: Default::default(),
        peers: Default::default(),
        sources: Default::default(),
        input: Arc::downgrade(&input),
        surface_generation: Default::default(),
        surface_gate: Default::default(),
        wake: update_wake.clone(),
    };
    let mut changes = group.subscribe();
    let mut stop = node.stop_receiver();
    let mut owner = Owner {
        node,
        streams,
        handle: handle.clone(),
        session: None,
        retired: VecDeque::new(),
        updates: Default::default(),
        update_wake: update_wake.clone(),
        resize_deadline: None,
    };
    let task = tokio::spawn(async move {
        // Drain already-queued reports in bounded batches, never wait to fill one.
        let mut viewer_inputs = Vec::with_capacity(VIEWER_INPUT_BATCH);
        let mut bounds_check = tokio::time::interval(Duration::from_millis(200));
        bounds_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let resize_at = owner.resize_deadline;
            let drag_at = owner.session.as_ref().and_then(|s| s.drag.deadline());
            let watch_display = owner
                .session
                .as_ref()
                .is_some_and(|s| s.sender.is_some() && s.view.state == WindowState::Ready);
            let deadline = owner.recovery_wake();
            let mut check_bounds = false;
            let mut refresh_peers = false;
            let mut check_dock = false;
            let mut sample = false;
            let mut terminal_loss = false;
            tokio::select! {
                _=stop.changed()=>break,
                _=tokio::time::sleep_until(deadline.unwrap_or_else(tokio::time::Instant::now)), if deadline.is_some()=>{},
                _=bounds_check.tick(), if watch_display => check_bounds = true,
                _=tokio::time::sleep_until(drag_at.unwrap_or_else(Instant::now).into()), if drag_at.is_some()=>{},
                _=tokio::time::sleep_until(resize_at.unwrap_or_else(tokio::time::Instant::now)), if resize_at.is_some()=>owner.apply_resize(),
                _=wake.notified()=>{},
                _=update_wake.notified()=>owner.captured().await,
                _=timer.tick(), if owner.session.is_some() => {
                    check_dock = true;
                    sample = true;
                    if owner.session.as_ref().is_some_and(|s| s.view.state == WindowState::Connecting && !s.recovery.pending()
                        && s.opened.elapsed() > Duration::from_secs(30)) {
                        owner.close(Some(request::TIMEOUT.into()), true).await;
                    }
                },
                command=commands.recv()=>match command{Some(command)=>owner.command(command).await,None=>break},
                count=inputs.recv_many(&mut viewer_inputs,VIEWER_INPUT_BATCH)=>{
                    if count == 0 {
                        owner.close(Some("Window input queue overflowed".into()),true).await;
                        let (tx,rx)=mpsc::channel(256);
                        inputs=rx;
                        input_thread_output(&owner.node,tx);
                    }
                },
                change = changes.next() => {
                    refresh_peers = true;
                    check_dock = true;
                    match change {
                        Some(crate::config_module::ConfigChange::Facts { device, capabilities_changed }) =>
                            owner.streams.facts_changed(device, capabilities_changed),
                        Some(_) => {},
                        None => break,
                    }
                },
                event = port.next() => {
                    refresh_peers = true;
                    match event {
                        Some(ModuleEvent::LinkReady { link, peer }) => owner.streams.link_ready(link, peer),
                        Some(ModuleEvent::LinkLost { link, peer, reason }) => {
                            if owner.streams.active_link(peer) == Some(link) && owner.session.as_ref().is_some_and(|s| s.view.peer == peer) {
                                terminal_loss = !recovery::recoverable_link_loss(reason);
                            }
                            owner.streams.link_lost(link, peer, reason);
                        },
                        Some(ModuleEvent::Inbound(s)) => owner.streams.inbound(s),
                        Some(ModuleEvent::InboundLow(op)) => owner.streams.inbound_low(*op),
                        Some(ModuleEvent::StreamClosed { stream, reason }) => owner.streams.stream_closed(stream,reason),
                        Some(_) => {},
                        None => break,
                    }
                }
            }
            let state = group.applied();
            let paused = state.paused || state.emergency;
            // A source pause is a deliberate shutdown. Signal the reason before
            // suspending the W0 lane, while the peer can still receive Close.
            if paused {
                owner.close(Some(request::PAUSED.into()), true).await;
            }
            owner.streams.pause_changed(paused);
            if refresh_peers {
                *lock(&owner.handle.peers) = owner.streams.display_peers();
                *lock(&owner.handle.sources) = owner.streams.display_sources();
            }
            let actions = owner.streams.poll();
            let loss = owner.streams.take_loss(owner.session.as_ref().map(|s| s.view.peer));
            owner.reconcile_transport(check_dock, loss, terminal_loss).await;
            if check_bounds && owner.recovery_deadline().is_none() {
                owner.observe_network();
            }
            // Input and a pending drag tail must not outrun the periodic
            // check. The native query reads a snapshot, never waits on AppKit.
            let check_bounds = check_bounds
                || (watch_display && drag_at.is_some_and(|due| due <= Instant::now()))
                || actions.iter().any(|(_, action)| matches!(action, Action::Input { .. }));
            let input_ready = !check_bounds || owner.sync_display_bounds().await;
            for (peer, action) in actions {
                if input_ready || !matches!(action, Action::Input { .. }) {
                    owner.receive(peer, action).await;
                }
            }
            // A matching peer acknowledgement may be the only event before
            // the next heartbeat. Resume immediately, never on stale facts.
            if owner.recovery_deadline().is_some() {
                owner.continue_recovery().await;
            }
            // Retire old geometry before posting the batch. Flush the final
            // position even when the user holds still with the button down.
            take_ready_inputs(&mut inputs, &mut viewer_inputs);
            let mut batch = viewer_inputs.drain(..);
            while let Some(session) = owner.session.as_mut()
                && let Some((peer, events)) =
                    session.next_viewer_input(owner.node.inner.boot, &mut batch, Instant::now())
            {
                for event in events.into_iter().flatten() {
                    owner.post_viewer_input(peer, event).await;
                    if owner.session.is_none() {
                        break;
                    }
                }
            }
            if inputs.is_empty()
                && let Some(session) = owner.session.as_mut()
                && let Some(input) = session.viewer_tail(Instant::now())
            {
                let peer = session.view.peer;
                owner.post_viewer_input(peer, input).await;
            }
            // A deadline crossed during unrelated work requires a fresh
            // bounds check on the next turn, never an unchecked injection.
            if watch_display && check_bounds && input_ready {
                owner.flush_drag_due();
            }
            if sample && owner.recovery_deadline().is_none() {
                owner.tick_timing();
                if watch_display {
                    owner.measure_source();
                    #[cfg(target_os = "macos")]
                    owner.restore_windows();
                }
                owner.sample_doctor();
            }
        }
        owner.close(None, true).await;
        lock(&owner.handle.peers).clear();
        lock(&owner.handle.sources).clear();
    });
    Ok((handle, task))
}

fn input_thread_output(node: &Node, tx: mpsc::Sender<(DeviceId, WindowInput)>) {
    if let Ok(input) = node.input_thread() {
        input.send(InputCommand::WindowShareOutput(tx));
    }
}

fn input_admitted(
    session: &WindowSession,
    last_sequence: u64,
    local: DeviceId,
    peer: DeviceId,
    input: &WindowInput,
) -> bool {
    session.direction == WindowDirection::Source
        && session.state == WindowState::Ready
        && session.workspace.as_ref().is_none_or(|w| w.visible)
        && session.geometry.rtp_timestamp.is_some()
        && session.peer == peer
        && session.id == input.session_id
        && session.geometry.revision == input.geometry_revision
        && input.sequence > last_sequence
        && (input.origin.device_id == peer || input.origin.device_id == local)
        && input.valid()
}

fn changed_picture(current: WindowGeometry, rect: WindowRect, (width, height): (u32, u32)) -> Option<WindowGeometry> {
    if current.rect == rect && (current.width, current.height) == (width, height) {
        return None;
    }
    Some(WindowGeometry {
        revision: current.revision + 1,
        rtp_timestamp: None,
        rect,
        width,
        height,
    })
}

/// A pure translation does not change a single pixel. Its previous picture
/// is already a valid anchor, even if the desktop remains completely idle.
/// A change of logical size must wait for a newly anchored picture.
fn relocated_geometry(current: WindowGeometry, rect: WindowRect) -> Option<WindowGeometry> {
    if !rect.valid() || current.rect == rect {
        return None;
    }
    let translation = current.rect.width == rect.width && current.rect.height == rect.height;
    Some(WindowGeometry {
        revision: current.revision + 1,
        rect,
        rtp_timestamp: if translation { current.rtp_timestamp } else { None },
        ..current
    })
}

fn geometry_newer(current: WindowGeometry, incoming: WindowGeometry) -> bool {
    incoming.valid()
        && (incoming.revision > current.revision
            || (incoming.revision == current.revision
                && current.rtp_timestamp.is_none()
                && incoming.rtp_timestamp.is_some()))
}

fn release_only(event: &WindowInputEvent) -> bool {
    use oink_foundation::input::ScrollPhase;
    match event {
        WindowInputEvent::Key { pressed: false, .. }
        | WindowInputEvent::ResolvedKey { pressed: false, .. }
        | WindowInputEvent::Button { pressed: false, .. }
        | WindowInputEvent::Release => true,
        WindowInputEvent::Scroll { phase, .. } => matches!(
            phase,
            ScrollPhase::Ended | ScrollPhase::Cancelled | ScrollPhase::MomentumEnded
        ),
        WindowInputEvent::Gesture { gesture, .. } => gesture.phase().is_some_and(|phase| phase.is_end()),
        _ => false,
    }
}

fn drag_blocks_input(dnd_active: bool, event: &WindowInputEvent) -> bool {
    dnd_active && !release_only(event)
}

#[cfg(test)]
mod tests {
    use super::*;
    pub(super) fn fixture() -> (WindowSession, WindowInput) {
        let id = "0123456789abcdef0123456789abcdef".to_string();
        let rect = WindowRect {
            x: 100.,
            y: 50.,
            width: 640.,
            height: 480.,
        };
        let session = WindowSession {
            id: id.clone(),
            peer: DeviceId([2; 32]),
            source_window: WindowInfo {
                id: 42,
                pid: 7,
                app_name: "Notes".into(),
                title: "Note".into(),
                rect,
            },
            geometry: WindowGeometry {
                revision: 2,
                rtp_timestamp: Some(3000),
                rect,
                width: 640,
                height: 480,
            },
            direction: WindowDirection::Source,
            state: WindowState::Ready,
            offer_sdp: None,
            error: None,
            display: true,
            source_display_key: None,
            workspace: None,
        };
        let input = WindowInput {
            session_id: id,
            sequence: 3,
            origin: Boot {
                device_id: DeviceId([2; 32]),
                nonce: [1; 16],
            },
            geometry_revision: 2,
            event: WindowInputEvent::Pointer { u: 0.2, v: 0.3 },
        };
        (session, input)
    }

    fn drag_input(sequence: u64, event: WindowInputEvent) -> WindowInput {
        WindowInput {
            sequence,
            event,
            ..fixture().1
        }
    }

    fn drag_point(sequence: u64) -> WindowInput {
        drag_input(sequence, WindowInputEvent::Pointer { u: 0.5, v: 0.3 })
    }

    fn left(sequence: u64, pressed: bool) -> WindowInput {
        drag_input(
            sequence,
            WindowInputEvent::Button {
                button: MouseButton::Left,
                pressed,
            },
        )
    }

    fn viewer_session() -> Session {
        let mut view = fixture().0;
        view.direction = WindowDirection::Viewer;
        view.peer = DeviceId([7; 32]);
        Session::new(view, false)
    }

    pub(super) const DISPLAY_KEY: &str = "12345678-90AB-CDEF-0123-456789ABCDEF";

    #[test]
    fn workspace_binding_identifies_both_endpoints_and_dies_with_its_session() {
        let mut source = fixture().0;
        let local = DeviceId([1; 32]);
        let peer = source.peer;
        let id = source.id.clone();
        let mut snapshot = Snapshot::default();
        let mut session = Session::new(source.clone(), false);
        assert!(!session.accepts_workspace(&id, true), "legacy viewer");
        source.source_display_key = Some(DISPLAY_KEY.into());
        source.workspace = Some(DisplayWorkspace::default());
        assert!(workspace::dock(&source, local).is_none(), "separate positioning");
        source.workspace.as_mut().unwrap().docked_to = Some("panel".into());
        source.state = WindowState::Connecting;
        assert!(workspace::dock(&snapshot.publish(&source, false), local).is_none());
        assert!(!snapshot.docked());
        source.state = WindowState::Ready;
        let binding = workspace::dock(&snapshot.publish(&source, false), local).unwrap();
        assert!(snapshot.docked());
        assert_eq!((binding.source, binding.viewer), (local, peer));
        assert_eq!(binding.viewer_display, "panel");
        let mut viewer = source.clone();
        viewer.peer = local;
        viewer.direction = WindowDirection::Viewer;
        assert_eq!(workspace::dock(&viewer, peer).unwrap(), binding);
        session.view = viewer;
        assert!(session.accepts_workspace(&id, true));
        assert!(!session.accepts_workspace(&"a".repeat(32), true));
        assert!(session.observe_viewer(false, DisplayResolution::Fixed1800p));
        assert!(!workspace::dock(&session.view, peer).unwrap().visible);
        assert!(!session.observe_viewer(false, DisplayResolution::Fixed1800p));
        assert!(snapshot.stop(&id).unwrap());
        assert!(!snapshot.docked());
        assert!(snapshot.publish(&source, false).workspace.is_none());
        assert!(snapshot.input_blocked(&id));
    }

    #[test]
    fn minimizing_quarantines_late_presses_and_restore_keeps_the_sequence_fence() {
        let (mut source, input) = fixture();
        let local = DeviceId([1; 32]);
        let peer = source.peer;
        source.workspace = Some(DisplayWorkspace::default());
        let mut session = Session::new(source, false);
        session.input_active = true;
        session.last_input = input.sequence - 1;
        assert!(input_admitted(&session.view, session.last_input, local, peer, &input));
        session.observe_viewer(false, DisplayResolution::Follow);
        assert!(!session.input_active);
        assert!(!input_admitted(&session.view, session.last_input, local, peer, &input));
        session.observe_viewer(true, DisplayResolution::Follow);
        assert!(input_admitted(&session.view, session.last_input, local, peer, &input));
        assert!(!input_admitted(&session.view, input.sequence, local, peer, &input));
        session.view.direction = WindowDirection::Viewer;
        session.observe_viewer(false, DisplayResolution::Follow);
        assert_eq!(session.viewer_input(local, peer, input, Instant::now()), [None, None]);
    }

    #[test]
    fn binding_visible_only_when_ready_and_revoked_synchronously_on_stop_or_fault() {
        let mut snapshot = Snapshot::default();
        let mut source = fixture().0;
        let legacy = serde_json::to_value(&source).unwrap();
        assert!(legacy.get("source_display_key").is_none());
        assert_eq!(serde_json::from_value::<WindowSession>(legacy).unwrap(), source);
        source.source_display_key = Some(DISPLAY_KEY.into());
        source.state = WindowState::Connecting;
        assert_eq!(snapshot.publish(&source, false).source_display_key, None);
        assert_eq!(snapshot.outgoing_key(&source, true), None);
        source.state = WindowState::Ready;
        assert_eq!(snapshot.publish(&source, false), source);
        assert_eq!(snapshot.outgoing_key(&source, false), None);
        assert_eq!(snapshot.outgoing_key(&source, true).as_deref(), Some(DISPLAY_KEY));
        let old = source.id.clone();
        assert!(snapshot.stop(&old).unwrap());
        assert_eq!(snapshot.sessions()[0].source_display_key, None);
        assert_eq!(snapshot.publish(&source, false).source_display_key, None);
        assert_eq!(snapshot.outgoing_key(&source, true), None);
        assert!(!snapshot.stop(&old).unwrap());
        source.id = "a".repeat(32);
        assert_eq!(snapshot.publish(&source, false), source);
        snapshot.revoke(&old);
        assert!(snapshot.stop(&old).is_err());
        assert_eq!(snapshot.sessions(), vec![source.clone()]);
        snapshot.revoke(&source.id);
        assert_eq!(snapshot.publish(&source, false).source_display_key, None);
        for state in [WindowState::Closed, WindowState::Failed] {
            source.state = state;
            assert_eq!(Snapshot::default().publish(&source, false).source_display_key, None);
        }
    }

    #[test]
    fn viewer_binds_only_its_source_after_answer_and_never_retargets_or_echoes_the_key() {
        let mut viewer = viewer_session().view.clone();
        let geometry = viewer.geometry;
        viewer.state = WindowState::Connecting;
        assert!(!accept_viewer_key(&mut viewer, Some(DISPLAY_KEY.into())).unwrap());
        viewer.state = WindowState::Ready;
        assert!(accept_viewer_key(&mut viewer, Some(DISPLAY_KEY.into())).unwrap());
        assert_eq!(viewer.geometry, geometry);
        assert!(!accept_viewer_key(&mut viewer, Some(DISPLAY_KEY.into())).unwrap());
        assert!(accept_viewer_key(&mut viewer, Some("11111111-1111-1111-1111-111111111111".into())).is_err());
        let mut snapshot = Snapshot::default();
        assert_eq!(snapshot.publish(&viewer, true), viewer);
        assert_eq!(snapshot.outgoing_key(&viewer, true), None);
        let mut source = fixture().0;
        assert!(!accept_viewer_key(&mut source, Some(DISPLAY_KEY.into())).unwrap());
        assert_eq!(source.source_display_key, None);
    }

    fn point(sequence: u64) -> WindowInput {
        drag_input(
            sequence,
            WindowInputEvent::Pointer {
                u: (sequence % 64) as f64 / 64.,
                v: (sequence % 32) as f64 / 32.,
            },
        )
    }

    fn queued_viewer(viewer: &mut Session, inputs: Vec<WindowInput>, now: Instant) -> Vec<WindowInput> {
        let local = fixture().1.origin;
        let peer = viewer.view.peer;
        let mut queue: Vec<_> = inputs.into_iter().map(|input| (peer, input)).collect();
        let mut batch = queue.drain(..);
        let mut wire = Vec::new();
        while let Some((target, events)) = viewer.next_viewer_input(local, &mut batch, now) {
            assert_eq!(target, peer);
            wire.extend(events.into_iter().flatten());
        }
        wire
    }

    #[test]
    fn ready_input_behind_other_owner_work_uses_one_bounded_batch_and_no_timer() {
        let mut viewer = viewer_session();
        let peer = viewer.view.peer;
        let local = fixture().1.origin;
        let now = Instant::now();
        let (tx, mut rx) = mpsc::channel(64);
        let mut batch = vec![(peer, point(1))];
        for seq in 2..=32 {
            tx.try_send((peer, point(seq))).unwrap();
        }
        tx.try_send((peer, left(33, true))).unwrap();
        take_ready_inputs(&mut rx, &mut batch);
        assert_eq!(batch.len(), VIEWER_INPUT_BATCH);
        {
            let mut received = batch.drain(..);
            assert_eq!(
                viewer.next_viewer_input(local, &mut received, now),
                Some((peer, [None, Some(point(32))]))
            );
            assert!(viewer.next_viewer_input(local, &mut received, now).is_none());
        }
        take_ready_inputs(&mut rx, &mut batch);
        assert_eq!(
            viewer.next_viewer_input(local, &mut batch.drain(..), now),
            Some((peer, [None, Some(left(33, true))]))
        );
        assert!(viewer.drag.deadline().is_none());
    }

    #[test]
    fn queued_viewer_keeps_actual_last_position_at_each_edge_and_never_waits_for_hover() {
        use oink_foundation::input::{KeyCode, ScrollPhase, SourceKind};
        let mut viewer = viewer_session();
        let now = Instant::now();
        let wheel = drag_input(
            17,
            WindowInputEvent::Scroll {
                source: SourceKind::Mouse,
                dx: 0.,
                dy: -3.,
                unit: WindowScrollAmount::Lines,
                phase: ScrollPhase::None,
                wheel_steps: Some(oink_foundation::Point::new(0., -1.)),
            },
        );
        let key = drag_input(
            31,
            WindowInputEvent::Key {
                code: KeyCode::LEFT_CTRL,
                pressed: true,
            },
        );
        let mut inputs: Vec<_> = (1..=16).map(point).collect();
        inputs.push(wheel.clone());
        inputs.extend((18..=24).map(point));
        inputs.push(left(25, true));
        inputs.extend((26..=30).map(point));
        inputs.extend([key.clone(), point(32)]);
        assert_eq!(
            queued_viewer(&mut viewer, inputs, now),
            [point(16), wheel, point(24), left(25, true), point(30), key]
        );
        let drag = viewer.drag.active.as_ref().unwrap();
        assert_eq!((drag.received, drag.moves), (6, 1));
        let release = drag_input(36, WindowInputEvent::Release);
        assert_eq!(
            queued_viewer(
                &mut viewer,
                vec![point(33), point(34), left(35, false), release.clone(), point(37)],
                now
            ),
            [point(34), left(35, false), release, point(37)]
        );
        assert_eq!(queued_viewer(&mut viewer, vec![point(38)], now), [point(38)]);
        assert!(viewer.viewer_tail(now + DRAG_INTERVAL).is_none());
    }

    #[test]
    fn queued_viewer_never_combines_scroll_gesture_or_momentum_samples() {
        use oink_foundation::input::{Gesture, GesturePhase, ScrollPhase, SourceKind};
        let mut viewer = viewer_session();
        let now = Instant::now();
        let scrolls = [
            ScrollPhase::Began,
            ScrollPhase::Changed,
            ScrollPhase::Changed,
            ScrollPhase::Ended,
            ScrollPhase::MomentumBegan,
            ScrollPhase::Momentum,
            ScrollPhase::MomentumEnded,
            ScrollPhase::Began,
            ScrollPhase::Cancelled,
        ]
        .map(|phase| WindowInputEvent::Scroll {
            source: SourceKind::Touchpad,
            dx: 1.,
            dy: -2.,
            unit: WindowScrollAmount::Pixels,
            phase,
            wheel_steps: None,
        });
        let gestures = [GesturePhase::Began, GesturePhase::Changed, GesturePhase::Cancelled].map(|phase| {
            WindowInputEvent::Gesture {
                source: SourceKind::Touchpad,
                gesture: Gesture::Magnify { phase, amount: 0.25 },
            }
        });
        assert_eq!(
            queued_viewer(&mut viewer, vec![left(1, true), point(2)], now),
            [left(1, true), point(2)]
        );
        let mut inputs = Vec::new();
        for event in scrolls.into_iter().chain(gestures) {
            let seq = inputs.len() as u64 + 3;
            inputs.extend([point(seq), drag_input(seq + 1, event)]);
        }
        inputs.push(left(27, false));
        assert_eq!(queued_viewer(&mut viewer, inputs.clone(), now), inputs);
        assert!(viewer.drag.deadline().is_none());
    }

    #[test]
    fn queued_positions_cannot_replace_another_route_or_a_newer_sample() {
        let mut viewer = viewer_session();
        let now = Instant::now();
        let local = fixture().1.origin;
        let peer = viewer.view.peer;
        let mut returned = point(2);
        returned.origin.device_id = peer;
        let mut second = returned.clone();
        second.sequence = 3;
        let mut old_boot = point(5);
        old_boot.origin.nonce[0] ^= 1;
        let expected = vec![point(1), returned, second, point(4), old_boot, point(6)];
        assert_eq!(queued_viewer(&mut viewer, expected.clone(), now), expected);
        let mut stale = point(9);
        stale.geometry_revision -= 1;
        let mut different = point(10);
        different.session_id = "a".repeat(32);
        let mut invalid = point(11);
        invalid.event = WindowInputEvent::Pointer { u: 1.1, v: 0. };
        assert!(!replaces_pointer(&invalid, &point(7)));
        let mut queue = vec![
            (peer, point(7)),
            (local.device_id, point(8)),
            (peer, point(8)),
            (peer, stale),
            (peer, different),
            (peer, point(11)),
            (peer, point(10)),
        ];
        let mut batch = queue.drain(..);
        let mut wire = Vec::new();
        while let Some((_, events)) = viewer.next_viewer_input(local, &mut batch, now) {
            wire.extend(events.into_iter().flatten());
        }
        assert_eq!(wire, [point(7), point(8), point(11)]);
    }

    #[test]
    fn source_absorbs_one_early_drag_arrival_not_a_second_pacing_delay_or_an_unbounded_burst() {
        let view = fixture().0;
        let peer = view.peer;
        let mut source = Session::new(view, false);
        let now = Instant::now();
        let ms = |n| now + Duration::from_millis(n);
        source.drag.push(peer, left(1, true), now);
        // A 5 ms viewer cadence arrives with one millisecond of jitter.
        for (seq, time) in [(2, 0), (3, 4), (4, 9), (5, 15)] {
            assert_eq!(source.drag.push(peer, point(seq), ms(time)), [Some(point(seq)), None]);
            assert!(source.drag.deadline().is_none());
        }
        // One credit, not a bank of credits after an idle interval.
        assert_eq!(source.drag.push(peer, point(6), ms(100)), [Some(point(6)), None]);
        assert_eq!(source.drag.push(peer, point(7), ms(101)), [Some(point(7)), None]);
        for seq in 8..=40 {
            assert_eq!(source.drag.push(peer, point(seq), ms(102)), [None, None]);
        }
        assert_eq!(source.drag.deadline(), Some(ms(105)));
        assert_eq!(source.drag.flush(ms(105)), Some(point(40)));
        let drag = source.drag.active.as_ref().unwrap();
        assert_eq!(
            (drag.received, drag.moves, drag.max_gap),
            (39, 7, Duration::from_millis(85))
        );
        source.drag.push(peer, point(41), ms(106));
        assert_eq!(
            source.drag.push(peer, left(42, false), ms(106)),
            [Some(point(41)), Some(left(42, false))]
        );
        assert!(source.drag.deadline().is_none());
        assert_eq!(source.drag.push(peer, point(43), ms(106)), [None, Some(point(43))]);
    }

    #[test]
    fn viewer_paces_a_kilohertz_mouse_before_sending_and_preserves_both_edges() {
        let mut viewer = viewer_session();
        let local = fixture().1.origin.device_id;
        let peer = viewer.view.peer;
        let at = Instant::now();
        let mut wire = Vec::new();
        let mut push = |input, ms| {
            let sent = viewer.viewer_input(local, peer, input, at + Duration::from_millis(ms));
            wire.extend(sent.into_iter().flatten().map(|item| item.sequence));
        };
        push(left(1, true), 0);
        for ms in 1..=1000 {
            push(drag_point(ms + 1), ms);
        }
        push(left(1002, false), 1000);
        assert_eq!(wire.len(), 203);
        assert_eq!(wire[..3], [1, 2, 7]);
        assert_eq!(wire[201..], [1001, 1002]);
        assert!(wire.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(viewer.drag.deadline().is_none());
    }

    #[test]
    fn viewer_does_not_mix_pending_positions_across_sources_or_revisions() {
        let mut viewer = viewer_session();
        let local = fixture().1.origin.device_id;
        let peer = viewer.view.peer;
        let at = Instant::now();
        viewer.viewer_input(local, peer, left(1, true), at);
        viewer.viewer_input(local, peer, drag_point(2), at);
        viewer.viewer_input(local, peer, drag_point(3), at);
        let mut other_session = drag_point(4);
        other_session.session_id = "a".repeat(32);
        let mut old = drag_point(4);
        old.geometry_revision -= 1;
        for (target, input) in [
            (local, drag_point(4)),
            (peer, other_session),
            (peer, old),
            (peer, drag_point(2)),
        ] {
            assert_eq!(viewer.viewer_input(local, target, input, at), [None, None]);
        }
        assert!(viewer.viewer_tail(at).is_none());
        assert_eq!(viewer.viewer_tail(at + DRAG_INTERVAL), Some(drag_point(3)));
        let later = at + DRAG_INTERVAL;
        viewer.viewer_input(local, peer, drag_point(4), later);
        let mut returned = drag_point(5);
        returned.origin.device_id = peer;
        assert_eq!(
            viewer.viewer_input(local, peer, returned.clone(), later),
            [Some(drag_point(4)), Some(returned)]
        );
        viewer.viewer_input(local, peer, drag_point(6), later);
        viewer.view.geometry.revision += 1;
        assert!(viewer.viewer_tail(later + DRAG_INTERVAL).is_none());
    }

    #[test]
    fn viewer_blur_releases_the_drag_and_stops_throttling_hover() {
        let mut viewer = viewer_session();
        let local = fixture().1.origin.device_id;
        let peer = viewer.view.peer;
        let at = Instant::now();
        viewer.viewer_input(local, peer, left(1, true), at);
        viewer.viewer_input(local, peer, drag_point(2), at);
        viewer.viewer_input(local, peer, drag_point(3), at);
        let release = drag_input(4, WindowInputEvent::Release);
        assert_eq!(
            viewer.viewer_input(local, peer, release.clone(), at),
            [Some(drag_point(3)), Some(release)]
        );
        for seq in 5..10 {
            assert_eq!(
                viewer.viewer_input(local, peer, drag_point(seq), at),
                [None, Some(drag_point(seq))]
            );
        }
        assert!(viewer.viewer_tail(at + DRAG_INTERVAL).is_none());
    }

    #[test]
    fn drag_paces_across_reads_and_flushes_the_latest_idle_tail() {
        let peer = fixture().0.peer;
        let mut drag = DragPacer::default();
        let at = Instant::now();
        let ms = |n| at + Duration::from_millis(n);
        assert_eq!(drag.push(peer, left(1, true), at), [None, Some(left(1, true))]);
        assert_eq!(drag.push(peer, drag_point(2), ms(1)), [Some(drag_point(2)), None]);
        for n in 2..6 {
            assert_eq!(drag.push(peer, drag_point(n + 1), ms(n)), [None, None]);
            assert_eq!(drag.deadline(), Some(ms(6)));
        }
        assert_eq!(drag.push(peer, drag_point(7), ms(6)), [Some(drag_point(7)), None]);
        assert_eq!(drag.deadline(), None);
        drag.push(peer, drag_point(8), ms(7));
        drag.push(peer, drag_point(9), ms(8));
        assert_eq!(drag.deadline(), Some(ms(11)));
        assert_eq!(drag.flush(ms(11)), Some(drag_point(9)));
        assert_eq!(drag.deadline(), None);
        let sample = drag.active.as_ref().unwrap();
        assert_eq!((sample.received, sample.moves, sample.max_gap), (8, 3, DRAG_INTERVAL));
    }

    #[test]
    fn drag_orders_tail_before_key_and_button_and_forgets_old_geometry() {
        let peer = fixture().0.peer;
        let mut drag = DragPacer::default();
        let at = Instant::now();
        let key = drag_input(
            4,
            WindowInputEvent::Key {
                code: oink_foundation::input::KeyCode::LEFT_CTRL,
                pressed: true,
            },
        );
        drag.push(peer, left(1, true), at);
        drag.push(peer, drag_point(2), at);
        drag.push(peer, drag_point(3), at);
        assert_eq!(drag.push(peer, key.clone(), at), [Some(drag_point(3)), Some(key)]);
        drag.push(peer, drag_point(5), at);
        assert_eq!(
            drag.push(peer, left(6, false), at),
            [Some(drag_point(5)), Some(left(6, false))]
        );
        assert_eq!(drag.push(peer, drag_point(7), at), [None, Some(drag_point(7))]);
        drag.push(peer, left(8, true), at);
        drag.push(peer, drag_point(9), at);
        drag.push(peer, drag_point(10), at);
        drag.finish(at);
        assert_eq!(drag.deadline(), None);
        assert_eq!(drag.flush(at + DRAG_INTERVAL), None);
    }

    #[test]
    fn ordinary_motion_and_returned_mac_drags_are_never_paced() {
        let mut drag = DragPacer::default();
        let now = Instant::now();
        let peer = fixture().0.peer;
        for seq in 1..5 {
            assert_eq!(drag.push(peer, drag_point(seq), now), [None, Some(drag_point(seq))]);
        }
        let other = DeviceId([3; 32]);
        drag.push(other, left(5, true), now);
        for seq in 6..9 {
            assert_eq!(drag.push(other, drag_point(seq), now), [None, Some(drag_point(seq))]);
        }
        assert_eq!(drag.deadline(), None);
    }

    #[test]
    fn rate_only_switches_keep_the_picture_anchor_and_input_revision() {
        let (view, input) = fixture();
        let g = view.geometry;
        assert!(g.rtp_timestamp.is_some());
        assert!(changed_picture(g, g.rect, (g.width, g.height)).is_none());
        assert!(input_admitted(&view, 0, DeviceId([1; 32]), view.peer, &input));
        let next = changed_picture(g, g.rect, (g.width * 2, g.height * 2)).unwrap();
        assert_eq!(next.revision, g.revision + 1);
        assert_eq!(next.rtp_timestamp, None);
    }

    #[test]
    fn rearranging_a_live_display_retires_the_old_input_without_waiting_for_motion() {
        let (mut view, mut input) = fixture();
        let local = DeviceId([1; 32]);
        let rect = WindowRect {
            x: 1470.,
            y: 956.,
            width: 2560.,
            height: 1440.,
        };
        view.geometry = WindowGeometry {
            rect,
            width: 2560,
            height: 1440,
            ..view.geometry
        };
        assert!(input_admitted(&view, 0, local, view.peer, &input));
        for (x, y) in [(0., 956.), (-2560., -80.), (0., -1440.)] {
            let moved = relocated_geometry(view.geometry, WindowRect { x, y, ..rect }).unwrap();
            assert_eq!(moved.rtp_timestamp, view.geometry.rtp_timestamp);
            assert_eq!((moved.width, moved.height), (2560, 1440));
            assert!(geometry_newer(view.geometry, moved));
            assert!(!geometry_newer(moved, view.geometry));
            view.geometry = moved;
            assert!(!input_admitted(&view, 0, local, view.peer, &input));
            input.geometry_revision = moved.revision;
            assert!(input_admitted(&view, 0, local, view.peer, &input));
            assert_eq!(relocated_geometry(moved, moved.rect), None);
        }
        assert!(relocated_geometry(view.geometry, WindowRect { x: f64::NAN, ..rect }).is_none());
        let resized = relocated_geometry(
            view.geometry,
            WindowRect {
                width: 1280.,
                height: 720.,
                ..rect
            },
        )
        .unwrap();
        assert_eq!(resized.rtp_timestamp, None);
    }

    #[test]
    fn initial_frame_anchor_can_arrive_after_offer_but_cannot_retarget_an_anchored_revision() {
        let (session, _) = fixture();
        let anchored = session.geometry;
        let initial = WindowGeometry {
            rtp_timestamp: None,
            ..anchored
        };
        assert!(geometry_newer(initial, anchored));
        assert!(!geometry_newer(anchored, initial));
        let mut changed = anchored;
        changed.rect.x += 100.;
        assert!(!geometry_newer(anchored, changed));
        changed.revision += 1;
        assert!(geometry_newer(anchored, changed));
    }
    #[test]
    fn the_offer_describes_the_extended_display_as_a_valid_window_slot() {
        let rect = WindowRect {
            x: 1470.,
            y: 0.,
            width: 1600.,
            height: 900.,
        };
        let peer = DeviceId([9; 32]);
        let window = display_window(peer, "Studio Mac", rect);
        assert!(window.valid());
        assert_eq!(window.app_name, "Studio Mac");
        assert_eq!(window.id, screen::display_serial(peer));
        assert_eq!(display_window(peer, " ", rect).app_name, "Mac");
        let long = display_window(peer, &"名".repeat(400), rect);
        assert!(long.valid() && long.app_name.len() <= 1024);
    }
    #[test]
    fn releases_are_recognized_as_cleanup_only() {
        use oink_foundation::input::{KeyCode, MouseButton};
        assert!(!release_only(&WindowInputEvent::Key {
            code: KeyCode::LEFT_CTRL,
            pressed: true
        }));
        assert!(release_only(&WindowInputEvent::Key {
            code: KeyCode::LEFT_CTRL,
            pressed: false
        }));
        assert!(release_only(&WindowInputEvent::Button {
            button: MouseButton::Left,
            pressed: false
        }));
        assert!(!release_only(&WindowInputEvent::Pointer { u: 0.5, v: 0.5 }));
    }
    #[test]
    fn native_drag_blocks_new_window_input_but_preserves_cleanup() {
        use oink_foundation::{
            input::{Gesture, GesturePhase, KeyCode, MouseButton, ScrollPhase, SourceKind},
            window_share::WindowScrollAmount,
        };
        for event in [
            WindowInputEvent::Pointer { u: 0.5, v: 0.5 },
            WindowInputEvent::Key {
                code: KeyCode::LEFT_CTRL,
                pressed: true,
            },
            WindowInputEvent::Repeat {
                code: KeyCode::LEFT_CTRL,
                n: 2,
            },
            WindowInputEvent::Button {
                button: MouseButton::Left,
                pressed: true,
            },
        ] {
            assert!(drag_blocks_input(true, &event));
            assert!(!drag_blocks_input(false, &event));
        }
        for event in [
            WindowInputEvent::Key {
                code: KeyCode::LEFT_CTRL,
                pressed: false,
            },
            WindowInputEvent::Button {
                button: MouseButton::Left,
                pressed: false,
            },
            WindowInputEvent::Scroll {
                source: SourceKind::Touchpad,
                dx: 0.,
                dy: 0.,
                unit: WindowScrollAmount::Pixels,
                phase: ScrollPhase::Cancelled,
                wheel_steps: None,
            },
            WindowInputEvent::Gesture {
                source: SourceKind::Touchpad,
                gesture: Gesture::Magnify {
                    phase: GesturePhase::Cancelled,
                    amount: 0.,
                },
            },
            WindowInputEvent::Release,
        ] {
            assert!(!drag_blocks_input(true, &event));
        }
    }
    #[test]
    fn native_drag_suspends_viewer_input_without_ending_the_session() {
        let (view, mut input) = fixture();
        let (local, peer) = (DeviceId([1; 32]), view.peer);
        let mut session = Session::new(view, false);
        session.input_active = true;
        // The dragged pointer crosses the viewer while the native drag is active.
        assert!(drag_blocks_input(true, &input.event));
        assert!(session.suspend_input(input.sequence, Instant::now()));
        assert!(!session.input_active);
        assert!(session.view.state == WindowState::Ready);
        // Nothing is held any more, so further blocked input releases nothing.
        input.sequence += 1;
        assert!(!session.suspend_input(input.sequence, Instant::now()));
        // After the drop the same session admits newer input and rejects replays.
        assert!(!input_admitted(&session.view, session.last_input, local, peer, &input));
        input.sequence += 1;
        assert!(input_admitted(&session.view, session.last_input, local, peer, &input));
    }
    #[test]
    fn input_requires_current_peer_geometry_sequence_and_session() {
        let (session, mut input) = fixture();
        let local = DeviceId([1; 32]);
        let peer = session.peer;
        assert!(input_admitted(&session, 2, local, peer, &input));
        assert!(!input_admitted(&session, 3, local, peer, &input));
        assert!(!input_admitted(&session, 2, local, DeviceId([3; 32]), &input));
        input.geometry_revision = 1;
        assert!(!input_admitted(&session, 2, local, peer, &input));
        input.geometry_revision = 2;
        input.session_id = "abcdef0123456789abcdef0123456789".into();
        assert!(!input_admitted(&session, 2, local, peer, &input));
    }
    #[test]
    fn returning_mac_input_preserves_original_source_without_reentering_global_routing() {
        let (session, mut input) = fixture();
        let local = DeviceId([1; 32]);
        let peer = session.peer;
        input.origin.device_id = local;
        assert!(input_admitted(&session, 0, local, peer, &input));
        input.origin.device_id = DeviceId([3; 32]);
        assert!(!input_admitted(&session, 0, local, peer, &input));
        let mut closed = session;
        closed.state = WindowState::Closed;
        input.origin.device_id = peer;
        assert!(!input_admitted(&closed, 0, local, peer, &input));
    }
}
