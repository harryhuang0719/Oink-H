//! Shows an extended display without the page's video element: frames go from
//! the network receiver straight to the GPU decoder and a picture window on
//! top of the page. Nothing buffers them on the way. Windows only; elsewhere,
//! and whenever this cannot start, the page's own WebRTC receiver shows the stream.

use oink_foundation::window_share::{DeliverySample, MAX_VIDEO_FPS, PresentedPoint, ViewerSample, WindowGeometry};
use oink_present::{CursorBitmap, CursorOverlay, Event, Frame, Presentation, Presenter, Rect, Stats, Window};
use oink_video::cursor::{CursorBitmap as SourceBitmap, CursorSample};
use oink_video::receiver::{ErrorCallback, FrameCallback, ReceivedFrame, Receiver, ReceiverCounters, ReceiverError};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, EventTarget};

/// Measured rates and delays are logged once per window.
const REPORT_WINDOW: Duration = Duration::from_secs(2);
/// Keep sparse input responsive without shortening the playback-pressure window.
const POINT_WINDOW: Duration = Duration::from_secs(1);
const POINT_LIMIT: usize = 256;

/// Set when native presentation failed in a running session: later sessions
/// of this process use the page's receiver, which worked before this existed.
static UNAVAILABLE: AtomicBool = AtomicBool::new(false);

/// Whether a new session may try native presentation.
/// `OINK_VIEWER_NATIVE=0` keeps every session on the page's receiver.
pub(crate) fn allowed() -> bool {
    cfg!(windows)
        && !UNAVAILABLE.load(Ordering::Relaxed)
        && std::env::var_os("OINK_VIEWER_NATIVE").is_none_or(|value| value != "0")
}

/// What the viewer page needs to know about the native picture.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(crate) struct Status {
    /// Sequence numbers restart with the receiver, never across this epoch.
    pub transport_epoch: u32,
    /// Only a negotiated RTC interruption is handled without ending the viewer.
    pub transport_error: bool,
    /// Counts the changes; the page ignores a status older than one it has.
    pub sequence: u64,
    /// A picture has been presented.
    pub playing: bool,
    /// The geometry revision the presented picture belongs to, 0 if none.
    pub presented_revision: u64,
    /// Why presentation ended.
    pub error: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Picture {
    width: u32,
    height: u32,
    rtp_timestamp: u32,
}

/// RTP's 32-bit clock wraps; an older picture must not unlock a newer geometry.
fn picture_matches(geometry: WindowGeometry, picture: Picture) -> bool {
    geometry.rtp_timestamp.is_some_and(|anchor| {
        picture.width == geometry.width
            && picture.height == geometry.height
            && picture.rtp_timestamp.wrapping_sub(anchor) < 0x8000_0000
    })
}

struct State {
    geometry: WindowGeometry,
    picture: Option<Picture>,
    /// Hidden/occluded output can unlock placement, never input or timing.
    visible_swap: bool,
    /// A replacement receiver always starts with a fresh State.
    error: Option<ReceiverError>,
    cursor: CursorState,
    /// What the page was last told.
    status: Status,
    visible_since: Option<Instant>,
    points: VecDeque<PresentedPoint>,
    /// A single statistics window cannot describe two geometries or a
    /// minimize/restore cycle, even if the final picture has the same size.
    interrupted: bool,
    /// No callback may affect the viewer until it owns this receiver.
    armed: bool,
    closed: bool,
}

#[derive(Default)]
struct CursorState {
    latest: Option<(u64, CursorOverlay)>,
    /// Reuse the same drawing bitmap for every movement of a given shape.
    bitmap: Option<(Arc<SourceBitmap>, Arc<CursorBitmap>)>,
}

impl CursorState {
    fn update(&mut self, sample: Option<(u64, CursorSample)>) {
        self.latest = sample.and_then(|(revision, sample)| {
            let CursorSample::Visible { x, y, bitmap } = sample else {
                return None;
            };
            if self
                .bitmap
                .as_ref()
                .is_none_or(|(source, _)| !Arc::ptr_eq(source, &bitmap))
            {
                let converted = Arc::new(CursorBitmap {
                    width: bitmap.width,
                    height: bitmap.height,
                    hot_x: bitmap.hot_x,
                    hot_y: bitmap.hot_y,
                    bgra: Arc::clone(&bitmap.bgra),
                });
                self.bitmap = Some((bitmap, converted));
            }
            let (_, bitmap) = self.bitmap.as_ref()?;
            Some((
                revision,
                CursorOverlay {
                    x,
                    y,
                    bitmap: Arc::clone(bitmap),
                },
            ))
        });
    }

    fn visible(&self, status: &Status) -> Option<CursorOverlay> {
        let (revision, cursor) = self.latest.as_ref()?;
        (*revision == status.presented_revision && status.error.is_none()).then(|| cursor.clone())
    }
}

impl State {
    fn new(geometry: WindowGeometry, transport_epoch: u32) -> Self {
        Self {
            geometry,
            picture: None,
            visible_swap: false,
            error: None,
            cursor: CursorState::default(),
            status: Status {
                transport_epoch,
                ..Status::default()
            },
            visible_since: None,
            points: VecDeque::with_capacity(if transport_epoch == 0 { 0 } else { POINT_LIMIT }),
            interrupted: false,
            armed: false,
            closed: false,
        }
    }

    fn set_visible(&mut self, visible: bool) {
        if visible == self.visible_since.is_some() {
            return;
        }
        self.visible_since = visible.then(Instant::now);
        if !visible {
            self.visible_swap = false;
            self.interrupted = true;
            self.points.clear();
        }
    }

    fn geometry_changed(&mut self, geometry: WindowGeometry) {
        // A snapshot taken before installation can arrive after a newer update.
        if geometry.revision < self.geometry.revision
            || (geometry.revision == self.geometry.revision && self.geometry.rtp_timestamp.is_some())
        {
            return;
        }
        if self.geometry != geometry {
            self.points.clear();
            self.geometry = geometry;
        }
    }

    fn presented(&mut self, picture: Picture, stamp: Option<Presentation>) {
        if self.closed || self.error.is_some() {
            return;
        }
        if self.status.transport_epoch != 0
            && self
                .picture
                .is_some_and(|last| !matches!(picture.rtp_timestamp.wrapping_sub(last.rtp_timestamp), 1..0x8000_0000))
        {
            return;
        }
        self.picture = Some(picture);
        // Only a successful swap from this continuous visible interval
        // authorizes a negotiated receiver, even at the very same size.
        let swap = stamp.filter(|stamp| self.visible_since.is_some_and(|since| stamp.instant >= since));
        self.visible_swap = swap.is_some();
        let Some(stamp) = swap else { return };
        if self.status.transport_epoch == 0 || !picture_matches(self.geometry, picture) {
            return;
        }
        if self.points.len() == POINT_LIMIT {
            self.points.pop_front();
        }
        self.points.push_back(PresentedPoint {
            rtp_timestamp: picture.rtp_timestamp,
            at_us: stamp.at_us,
        });
    }

    /// Drain independently of aggregate playback statistics: a single point
    /// is tied to one revision, even just after a resize or a restore.
    fn take_points(&mut self) -> Option<(u64, Vec<PresentedPoint>)> {
        if self.points.is_empty() || self.closed || self.status.presented_revision == 0 {
            return None;
        }
        let points = std::mem::replace(&mut self.points, VecDeque::with_capacity(POINT_LIMIT));
        Some((self.status.presented_revision, points.into()))
    }

    fn fail(&mut self, error: ReceiverError) {
        if self.error.is_none() {
            self.error = Some(error);
            self.set_visible(false);
            self.picture = None;
        }
    }

    fn update(&mut self, change: impl FnOnce(&mut Self)) -> bool {
        if self.closed {
            return false;
        }
        let was_armed = self.armed;
        change(self);
        let changed = self.refresh();
        // Catch failures between answering and installation, including one
        // that raced the status snapshot taken under the registry lock.
        self.armed && (changed || (!was_armed && self.status.sequence != 0))
    }

    /// Recomputes the status; `true` if it changed.
    fn refresh(&mut self) -> bool {
        let status = Status {
            transport_epoch: self.status.transport_epoch,
            transport_error: self.status.transport_epoch != 0
                && matches!(self.error, Some(ReceiverError::Interrupted(_))),
            sequence: self.status.sequence,
            playing: self.picture.is_some(),
            presented_revision: self
                .picture
                .filter(|_| self.status.transport_epoch == 0 || self.visible_swap)
                .filter(|picture| picture_matches(self.geometry, *picture))
                .map_or(0, |_| self.geometry.revision),
            error: self.error.as_ref().map(ToString::to_string),
        };
        if status == self.status {
            return false;
        }
        if self.status.presented_revision != 0 && self.status.presented_revision != status.presented_revision {
            self.interrupted = true;
            self.points.clear();
        }
        self.status = Status {
            sequence: status.sequence + 1,
            ..status
        };
        true
    }

    fn presenting(&self, epoch: u32, since: Instant, revision: u64) -> bool {
        self.armed
            && !self.closed
            && self.error.is_none()
            && self.status.transport_epoch == epoch
            && self.visible_since == Some(since)
            && self.status.presented_revision == revision
    }

    fn take_revision(&mut self, stats: &Stats) -> Option<u64> {
        let interrupted = std::mem::take(&mut self.interrupted);
        (self.visible_since.is_some()
            && !interrupted
            && self.status.error.is_none()
            && self.status.presented_revision != 0
            && (stats.presented == 0 || stats.picture == (self.geometry.width, self.geometry.height)))
            .then_some(self.status.presented_revision)
    }
}

/// Shared with presentation and receive threads. Release the native lock
/// before dispatching any work that can call back into the viewer registry.
struct Shared {
    app: AppHandle,
    label: String,
    generation: u32,
    state: Mutex<State>,
    cursor_presenter: OnceLock<Weak<Presenter>>,
}

impl Shared {
    /// Applies `change`, then tells the page and the input surface if the status changed.
    fn update(&self, change: impl FnOnce(&mut State)) -> bool {
        let status = {
            let mut state = lock(&self.state);
            if !state.update(change) {
                return false;
            }
            self.refresh_cursor(&state);
            state.status.clone()
        };
        let _ = self.app.emit_to(
            EventTarget::webview_window(self.label.clone()),
            "viewer-native",
            &status,
        );
        if status.transport_error {
            crate::viewer::interrupted(&self.app, &self.label, self.generation, status.transport_epoch);
        } else {
            let label = self.label.clone();
            crate::app::on_main(&self.app, move |app| crate::viewer::refresh_surface(app, &label));
        }
        true
    }

    fn update_cursor(&self, sample: Option<(u64, CursorSample)>) {
        let mut state = lock(&self.state);
        if state.closed
            || state.error.is_some()
            || sample
                .as_ref()
                .is_some_and(|(revision, _)| *revision < state.geometry.revision)
        {
            return;
        }
        state.cursor.update(sample);
        self.refresh_cursor(&state);
    }

    fn refresh_cursor(&self, state: &State) {
        if let Some(presenter) = self.cursor_presenter.get().and_then(Weak::upgrade) {
            presenter.set_cursor(state.cursor.visible(&state.status));
        }
    }
}

/// Tells a session's native picture about the source's geometry. Call it
/// without holding the viewer registry's lock: a change refreshes the input
/// surface, which takes that lock on the window's thread.
#[derive(Clone)]
pub(crate) struct GeometrySink(Arc<Shared>);

impl GeometrySink {
    /// A picture of the previous geometry no longer counts.
    pub fn changed(&self, geometry: WindowGeometry) {
        self.0.update(|state| state.geometry_changed(geometry));
    }

    /// Called after installation, outside the registry lock.
    pub fn armed(&self) {
        self.0.update(|state| state.armed = true);
    }

    /// The agent rejected recovery of this receiver's transport.
    pub fn fail(&self, error: String) {
        self.0.update(|state| {
            if state.status.transport_error {
                state.error = Some(ReceiverError::Fatal(error));
            }
        });
    }
}

/// One session's receiver and presenter.
pub(crate) struct NativeViewer {
    shared: Arc<Shared>,
    presenter: Arc<Presenter>,
    receiver: Arc<Receiver>,
}

impl NativeViewer {
    /// Starts presenting into `window`, answers `offer`, and returns the
    /// answer for the source. Fails without side effects when this machine
    /// cannot present natively. Must not run on the window's own thread.
    pub async fn start(
        app: &AppHandle,
        label: &str,
        generation: u32,
        window: Window,
        geometry: WindowGeometry,
        offer: &str,
        transport_epoch: u32,
    ) -> anyhow::Result<(Self, String)> {
        let shared = Arc::new(Shared {
            app: app.clone(),
            label: label.to_owned(),
            generation,
            state: Mutex::new(State::new(geometry, transport_epoch)),
            cursor_presenter: OnceLock::new(),
        });
        let keyframes: Arc<OnceLock<Weak<Receiver>>> = Arc::new(OnceLock::new());
        let events = Arc::clone(&shared);
        let wanted = Arc::clone(&keyframes);
        let started = tauri::async_runtime::spawn_blocking(move || {
            Presenter::start(
                window,
                Arc::new(move |event| match event {
                    Event::Presented {
                        width,
                        height,
                        rtp_timestamp,
                        stamp,
                    } => {
                        events.update(|state| {
                            state.presented(
                                Picture {
                                    width,
                                    height,
                                    rtp_timestamp,
                                },
                                stamp,
                            );
                        });
                    }
                    Event::KeyframeNeeded => {
                        if let Some(receiver) = wanted.get().and_then(Weak::upgrade) {
                            receiver.request_keyframe();
                        }
                    }
                    Event::Failed(error) => {
                        // A late event on a retired pipeline must not disable its replacement.
                        if events.update(|state| state.fail(ReceiverError::Fatal(error))) {
                            UNAVAILABLE.store(true, Ordering::Relaxed);
                            tracing::warn!(view = %events.label,
                                "native extended display presentation failed; later sessions use the page's receiver");
                        }
                    }
                }),
                (transport_epoch != 0).then_some(oink_agent::display_clock_us),
            )
        })
        .await?;
        let presenter = match started {
            Ok(presenter) => Arc::new(presenter),
            Err(error) => {
                // No hardware decoder, no device, or a start that timed out:
                // do not make every later session wait for the same answer.
                UNAVAILABLE.store(true, Ordering::Relaxed);
                return Err(error.context("this machine cannot present natively"));
            }
        };
        let frames = Arc::downgrade(&presenter);
        let failed = Arc::clone(&shared);
        let on_frame: FrameCallback = Arc::new(move |frame: ReceivedFrame| {
            if let Some(presenter) = frames.upgrade() {
                presenter.submit(Frame {
                    data: frame.data,
                    rtp_timestamp: frame.rtp_timestamp,
                    keyframe: frame.keyframe,
                    width: frame.width,
                    height: frame.height,
                    first_packet: frame.first_packet,
                    completed: frame.completed,
                });
            }
        });
        let on_error: ErrorCallback = Arc::new(move |error| {
            failed.update(|state| state.fail(error));
        });
        let (receiver, answer) = if presenter.cursor_available() {
            let _ = shared.cursor_presenter.set(Arc::downgrade(&presenter));
            let cursor = Arc::clone(&shared);
            Receiver::answer_with_cursor(
                offer,
                on_frame,
                on_error,
                Arc::new(move |sample| cursor.update_cursor(sample)),
            )
            .await?
        } else {
            Receiver::answer(offer, on_frame, on_error).await?
        };
        let receiver = Arc::new(receiver);
        let _ = keyframes.set(Arc::downgrade(&receiver));
        tauri::async_runtime::spawn(report(
            generation,
            if transport_epoch == 0 {
                REPORT_WINDOW
            } else {
                POINT_WINDOW
            },
            Arc::downgrade(&shared),
            Arc::downgrade(&presenter),
            Arc::downgrade(&receiver),
        ));
        tracing::info!(view = label, "extended display is presented natively");
        Ok((
            Self {
                shared,
                presenter,
                receiver,
            },
            answer,
        ))
    }

    pub fn status(&self) -> Status {
        lock(&self.shared.state).status.clone()
    }

    pub fn presenting(&self, epoch: u32, since: Instant, revision: u64) -> bool {
        lock(&self.shared.state).presenting(epoch, since, revision)
    }

    pub fn geometry(&self) -> GeometrySink {
        GeometrySink(Arc::clone(&self.shared))
    }

    pub fn set_refresh_hz(&self, hz: u32) {
        self.presenter.set_refresh_hz(hz);
    }

    /// Keeps the picture window on `rect` of the viewer's client area, and
    /// visible there if `shown` and a picture exists; hidden, the page's own
    /// status shows through. Without a rectangle it is only hidden.
    /// Return any withdrawal for delivery outside the registry lock.
    pub fn place(&self, rect: Option<Rect>, shown: bool, toolbar_top: Option<i32>) -> Option<Status> {
        let (visible, withdrawn) = {
            let mut state = lock(&self.shared.state);
            let visible = rect.is_some_and(|rect| rect.width > 0 && rect.height > 0)
                && shown
                && state.status.playing
                && state.status.error.is_none();
            let withdrawn =
                visible != state.visible_since.is_some() && state.update(|state| state.set_visible(visible));
            if withdrawn {
                self.shared.refresh_cursor(&state);
            }
            (visible, withdrawn.then(|| state.status.clone()))
        };
        match rect {
            Some(rect) => {
                self.presenter.place(rect, visible);
                let height = toolbar_top
                    .map(|top| (top - rect.y).max(0))
                    .filter(|h| *h < rect.height);
                self.presenter.clip_height(height);
            }
            None => self.presenter.hide(),
        }
        withdrawn
    }

    /// Stops receiving and presenting. Nothing is reported afterwards.
    pub fn close(self) {
        {
            let mut state = lock(&self.shared.state);
            state.closed = true;
            state.set_visible(false);
        }
        self.presenter.hide();
        drop(self.presenter);
        tauri::async_runtime::spawn(async move {
            self.receiver.close().await;
        });
    }
}

/// The monitor's peak rate isn't the offered workload. A source sending 60
/// pictures/s to a 144 Hz panel still gives the decoder 16.7 ms per picture.
/// A single late packet or a resize can supersede pictures without a slow GPU.
fn playback_pressure(stats: &Stats, received: u64, seconds: f64, visible: bool) -> bool {
    if !visible || stats.presented == 0 || stats.decoded < 12 || (received as f64) < seconds * 20.0 {
        return false;
    }
    let budget = seconds * 1000.0 / received as f64;
    let decode = stats.decode.mean_ms(stats.decoded);
    let present = stats.present.mean_ms(stats.presented);
    let queue = stats.queue.mean_ms(stats.presented);
    let replaced = stats.superseded as f64 / stats.decoded as f64;
    decode + present >= budget
        || (queue >= budget && replaced >= 0.05)
        || (replaced >= 0.15 && (queue >= budget * 0.5 || decode + present >= budget * 0.7))
}

fn measured_sample(stats: &Stats, revision: u64, seconds: f64, overloaded: bool, refresh_hz: u32) -> ViewerSample {
    let mean = |total: u64, count: u64| {
        total
            .saturating_add(count / 2)
            .checked_div(count)
            .and_then(|us| u32::try_from(us).ok())
    };
    let presented_fps_x10 = (stats.presented as f64 * 10. / seconds).round() as u32;
    ViewerSample {
        revision,
        presented_fps_x10,
        decode_us: mean(stats.decode.total_us, stats.decoded),
        present_us: mean(stats.present.total_us, stats.presented),
        receive_to_present_us: mean(stats.total.total_us, stats.presented),
        // Disjoint counters: waiting for a keyframe vs decoded but replaced.
        dropped: stats.dropped.saturating_add(stats.superseded).min(u64::from(u32::MAX)) as u32,
        overloaded,
        delivery: (presented_fps_x10 != 0).then(|| DeliverySample {
            receive_us: mean(stats.receive.total_us, stats.presented),
            queue_us: mean(stats.queue.total_us, stats.presented),
            queue_max_us: u32::try_from(stats.queue.max_us).ok(),
            superseded: stats.superseded.min(u64::from(u32::MAX)) as u32,
            refresh_hz: (30..=MAX_VIDEO_FPS).contains(&refresh_hz).then_some(refresh_hz),
        }),
    }
}

/// Logs measured rates and per-stage delays once per window while the session lives.
async fn report(
    generation: u32,
    interval: Duration,
    shared: Weak<Shared>,
    presenter: Weak<Presenter>,
    receiver: Weak<Receiver>,
) {
    let mut previous = (Instant::now(), ReceiverCounters::default());
    loop {
        tokio::time::sleep(interval).await;
        let (Some(shared), Some(presenter), Some(receiver)) =
            (shared.upgrade(), presenter.upgrade(), receiver.upgrade())
        else {
            return;
        };
        let (window, points, epoch, since) = {
            let mut state = lock(&shared.state);
            if state.closed || state.error.is_some() {
                return;
            }
            let window = (previous.0.elapsed() >= REPORT_WINDOW).then(|| {
                let stats = presenter.take_stats();
                let revision = state.take_revision(&stats);
                (stats, state.visible_since.is_some(), revision)
            });
            (
                window,
                state.take_points(),
                state.status.transport_epoch,
                state.visible_since,
            )
        };
        let source = since.map(|since| crate::viewer::PlaybackSource::Native { epoch, since });
        if let (Some((revision, points)), Some(source)) = (points, source) {
            crate::viewer::presented(&shared.app, &shared.label, generation, source, revision, points);
        }
        let Some((stats, visible, revision)) = window else {
            continue;
        };
        let current = (Instant::now(), receiver.counters());
        let seconds = current.0.duration_since(previous.0).as_secs_f64().max(0.001);
        let (a, b) = (previous.1, current.1);
        let received = b.assembly.frames.saturating_sub(a.assembly.frames);
        let overloaded = playback_pressure(&stats, received, seconds, revision.is_some());
        receiver.set_playback_pressure(overloaded);
        let refresh_hz = presenter.refresh_hz();
        if let (Some(revision), Some(source)) = (revision, source) {
            let sample = measured_sample(&stats, revision, seconds, overloaded, refresh_hz);
            let fps = (stats.presented as f64 / seconds).round() as u32;
            let _ = shared.app.emit_to(
                EventTarget::webview_window(shared.label.clone()),
                "viewer-rate",
                (revision, fps, epoch),
            );
            crate::viewer::playback(&shared.app, &shared.label, generation, source, sample);
        }
        let pair = |mean: f64, max: f64| format!("{mean:.1}/{max:.1}");
        tracing::info!(
            view = %shared.label,
            refresh_hz,
            visible,
            overloaded,
            window_ms = (seconds * 1000.0).round() as u64,
            presented_fps = %format!("{:.1}", stats.presented as f64 / seconds),
            received_fps = %format!("{:.1}", received as f64 / seconds),
            picture_px = ?stats.picture,
            client_px = ?stats.client,
            destination_px = ?stats.destination,
            scaled_frames = stats.scaled,
            mbit_per_s = %format!("{:.2}", (b.bytes - a.bytes) as f64 * 8.0 / seconds / 1e6),
            presented = stats.presented,
            decoded = stats.decoded,
            superseded = stats.superseded,
            dropped = stats.dropped,
            decoder_held_max = stats.decoder_held_max,
            // Mean/maximum milliseconds per presented picture.
            receive_ms = %pair(stats.receive.mean_ms(stats.presented), stats.receive.max_ms()),
            queue_ms = %pair(stats.queue.mean_ms(stats.presented), stats.queue.max_ms()),
            decode_ms = %pair(stats.decode.mean_ms(stats.decoded), stats.decode.max_ms()),
            present_ms = %pair(stats.present.mean_ms(stats.presented), stats.present.max_ms()),
            first_packet_to_present_ms = %pair(stats.total.mean_ms(stats.presented), stats.total.max_ms()),
            keyframes = b.assembly.keyframes - a.assembly.keyframes,
            retransmit_requests = b.assembly.retransmit_requests - a.assembly.retransmit_requests,
            recovered_packets = b.assembly.recovered_packets - a.assembly.recovered_packets,
            restarts = b.assembly.restarts - a.assembly.restarts,
            keyframe_requests = b.keyframe_requests - a.keyframe_requests,
            "viewer native rate"
        );
        previous = current;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oink_foundation::window_share::WindowRect;

    #[test]
    fn sampling_uses_presented_pictures_and_each_stages_own_denominator() {
        let mut stats = Stats {
            presented: 93,
            decoded: 100,
            dropped: 2,
            superseded: 7,
            ..Stats::default()
        };
        stats.decode.total_us = 100 * 3_200;
        stats.present.total_us = 93 * 1_311;
        stats.total.total_us = 93 * 10_000 + 60;
        stats.receive.total_us = 93 * 2_500 + 47;
        stats.queue.total_us = 93 * 120;
        stats.queue.max_us = 7_000;
        let sample = measured_sample(&stats, 4, 2., true, 144);
        assert!(sample.valid());
        assert_eq!(
            sample,
            ViewerSample {
                revision: 4,
                presented_fps_x10: 465,
                decode_us: Some(3_200),
                present_us: Some(1_311),
                receive_to_present_us: Some(10_001),
                dropped: 9,
                overloaded: true,
                delivery: Some(DeliverySample {
                    receive_us: Some(2_501),
                    queue_us: Some(120),
                    queue_max_us: Some(7_000),
                    superseded: 7,
                    refresh_hz: Some(144),
                }),
            }
        );
        assert_eq!(
            measured_sample(&Stats::default(), 4, 2., false, 60),
            ViewerSample {
                revision: 4,
                ..ViewerSample::default()
            }
        );
        stats.presented = 0;
        let stalled = measured_sample(&stats, 4, 2., false, 144);
        assert_eq!(stalled.delivery, None);
        assert_eq!(stalled.dropped, 9);
        assert_eq!(stalled.decode_us, Some(3_200));
        assert_eq!((stalled.present_us, stalled.receive_to_present_us), (None, None));
    }

    #[test]
    fn a_visible_presentation_can_measure_zero_without_a_monitor_reading() {
        let stats = Stats {
            presented: 1,
            ..Default::default()
        };
        for hz in [0, 1, 29, 241] {
            let sample = measured_sample(&stats, 1, 2., false, hz);
            assert!(sample.valid());
            assert_eq!(
                sample.delivery,
                Some(DeliverySample {
                    receive_us: Some(0),
                    queue_us: Some(0),
                    queue_max_us: Some(0),
                    ..Default::default()
                })
            );
        }
    }

    #[test]
    fn playback_feedback_uses_actual_load_and_ignores_idle_or_hidden_pictures() {
        let mut stats = Stats {
            decoded: 120,
            presented: 120,
            ..Default::default()
        };
        stats.decode.total_us = 120 * 10_000;
        // The same 10ms cost fits a 60Hz stream but cannot sustain 120Hz.
        assert!(!playback_pressure(&stats, 120, 2., true));
        stats.decoded = 240;
        stats.presented = 240;
        stats.decode.total_us = 240 * 10_000;
        assert!(playback_pressure(&stats, 240, 2., true));
        assert!(!playback_pressure(&stats, 240, 2., false));
        assert!(!playback_pressure(&stats, 8, 2., true));
        assert!(!playback_pressure(&Stats::default(), 240, 2., true));
    }

    #[test]
    fn replacement_pressure_needs_local_work_or_queueing() {
        let mut stats = Stats {
            decoded: 240,
            presented: 192,
            superseded: 48,
            ..Default::default()
        };
        // Reassembly of a network burst can deliver several frames at once.
        stats.receive.total_us = 192 * 20_000;
        assert!(!playback_pressure(&stats, 240, 2., true));
        stats.queue.total_us = 192 * 5_000;
        assert!(playback_pressure(&stats, 240, 2., true));
    }

    fn geometry(revision: u64, anchor: Option<u32>) -> WindowGeometry {
        WindowGeometry {
            revision,
            rtp_timestamp: anchor,
            rect: WindowRect {
                x: 0.,
                y: 0.,
                width: 1600.,
                height: 900.,
            },
            width: 1600,
            height: 900,
        }
    }

    fn picture(width: u32, height: u32, rtp_timestamp: u32) -> Picture {
        Picture {
            width,
            height,
            rtp_timestamp,
        }
    }

    #[test]
    fn a_picture_unlocks_a_geometry_only_from_its_anchor_on_and_at_its_size() {
        let anchored = geometry(3, Some(90_000));
        assert!(picture_matches(anchored, picture(1600, 900, 90_000)));
        assert!(picture_matches(anchored, picture(1600, 900, 91_500)));
        assert!(
            !picture_matches(anchored, picture(1600, 900, 88_500)),
            "an older picture"
        );
        assert!(!picture_matches(anchored, picture(1920, 1080, 91_500)), "another size");
        assert!(
            !picture_matches(geometry(3, None), picture(1600, 900, 91_500)),
            "no anchor yet"
        );
        // The 32-bit clock wraps: just after the wrap is newer, half a turn away is not.
        let late = geometry(4, Some(u32::MAX - 100));
        assert!(picture_matches(late, picture(1600, 900, 50)));
        let half_a_turn = (u32::MAX - 100).wrapping_add(0x8000_0000);
        assert!(picture_matches(late, picture(1600, 900, half_a_turn - 1)));
        assert!(!picture_matches(late, picture(1600, 900, half_a_turn)));
    }

    fn swap(state: &mut State, rtp_timestamp: u32, at_us: u32) {
        state.presented(
            picture(1600, 900, rtp_timestamp),
            Some(Presentation {
                instant: Instant::now(),
                at_us,
            }),
        );
        state.refresh();
    }

    #[test]
    fn timing_needs_a_new_visible_swap_of_the_anchored_geometry() {
        let mut state = State::new(geometry(1, None), 1);
        swap(&mut state, 10, 100);
        assert!(state.status.playing, "the first picture permits placement");
        state.set_visible(true);
        swap(&mut state, 11, 110);
        state.geometry_changed(geometry(1, Some(13)));
        state.refresh();
        swap(&mut state, 12, 120);
        state.presented(picture(1600, 900, 13), None);
        state.refresh();
        swap(&mut state, 13, 130);
        assert!(
            state.take_points().is_none(),
            "an undrawn frame and its duplicate cannot count"
        );
        state.presented(
            picture(1920, 1080, 14),
            Some(Presentation {
                instant: Instant::now(),
                at_us: 140,
            }),
        );
        state.refresh();
        assert!(state.take_points().is_none());
        swap(&mut state, 15, 150);
        swap(&mut state, 14, 160);
        swap(&mut state, 15, 170);
        assert_eq!(
            state.take_points(),
            Some((
                1,
                vec![PresentedPoint {
                    rtp_timestamp: 15,
                    at_us: 150
                }]
            ))
        );
        swap(&mut state, 16, 180);
        state.geometry_changed(geometry(2, Some(17)));
        state.refresh();
        state.geometry_changed(geometry(1, Some(13)));
        state.geometry_changed(geometry(2, None));
        state.refresh();
        swap(&mut state, 17, 190);
        assert_eq!(
            state.take_points(),
            Some((
                2,
                vec![PresentedPoint {
                    rtp_timestamp: 17,
                    at_us: 190
                }]
            ))
        );
    }

    #[test]
    fn only_a_visible_swap_can_rearm_a_retained_receiver_or_authorize_a_drained_batch() {
        let mut state = State::new(geometry(8, Some(1)), 3);
        state.armed = true;
        state.update(|s| s.presented(picture(1600, 900, 1), None));
        assert!(state.status.playing, "placement can now reveal the child");
        assert_eq!(state.status.presented_revision, 0);
        state.set_visible(true);
        let since = state.visible_since.unwrap();
        swap(&mut state, 2, 20);
        assert!(state.presenting(3, since, 8));
        assert!(!state.presenting(2, since, 8));
        assert!(!state.presenting(3, since, 7));
        assert!(state.take_points().is_some());
        assert!(state.update(|s| s.set_visible(false)));
        assert_eq!(state.status.presented_revision, 0);
        state.set_visible(true);
        state.visible_since = Some(since + Duration::from_millis(1));
        state.update(|s| {
            s.presented(
                picture(1600, 900, 3),
                Some(Presentation {
                    instant: since,
                    at_us: 30,
                }),
            )
        });
        assert_eq!(state.status.presented_revision, 0, "late swap before restore");
        let restored = state.visible_since.unwrap();
        state.update(|s| {
            s.presented(
                picture(1600, 900, 4),
                Some(Presentation {
                    instant: restored,
                    at_us: 40,
                }),
            )
        });
        assert!(state.presenting(3, restored, 8));
        assert!(!state.presenting(3, since, 8), "batch drained before minimize");
        assert_eq!(
            state.take_points().unwrap().1,
            vec![PresentedPoint {
                rtp_timestamp: 4,
                at_us: 40
            }]
        );
    }

    #[test]
    fn delivery_windows_cannot_straddle_visibility_or_transport_changes() {
        let stats = Stats {
            presented: 1,
            picture: (1600, 900),
            ..Default::default()
        };
        let mut state = State::new(geometry(1, Some(1)), 2);
        state.armed = true;
        state.set_visible(true);
        swap(&mut state, 1, 10);
        let since = state.visible_since.unwrap();
        let revision = state.take_revision(&stats).unwrap();
        assert!(state.presenting(2, since, revision));
        assert!(!state.presenting(1, since, revision));
        state.set_visible(false);
        state.set_visible(true);
        swap(&mut state, 2, 20);
        assert_eq!(state.take_revision(&stats), None);
        swap(&mut state, 3, 30);
        assert_eq!(state.take_revision(&stats), Some(revision));
    }

    #[test]
    fn minimizing_discards_pending_and_late_swaps_even_after_restore() {
        let mut state = State::new(geometry(1, Some(1)), 1);
        state.set_visible(true);
        swap(&mut state, 1, 10);
        state.set_visible(false);
        swap(&mut state, 2, 20);
        state.set_visible(true);
        let before_restore = state.visible_since.unwrap() - Duration::from_millis(1);
        state.presented(
            picture(1600, 900, 3),
            Some(Presentation {
                instant: before_restore,
                at_us: 30,
            }),
        );
        state.refresh();
        swap(&mut state, 4, 40);
        assert_eq!(
            state.take_points(),
            Some((
                1,
                vec![PresentedPoint {
                    rtp_timestamp: 4,
                    at_us: 40
                }]
            ))
        );
    }

    #[test]
    fn presentation_batch_keeps_the_latest_points_in_order_across_clock_wraps() {
        let start = u32::MAX - 100;
        let mut state = State::new(geometry(3, Some(start)), 1);
        state.set_visible(true);
        for i in 0..POINT_LIMIT as u32 + 23 {
            swap(&mut state, start.wrapping_add(i), start.wrapping_add(i * 2));
        }
        let (revision, points) = state.take_points().unwrap();
        assert_eq!((revision, points.len()), (3, POINT_LIMIT));
        for (index, point) in points.iter().enumerate() {
            let i = index as u32 + 23;
            assert_eq!(point.rtp_timestamp, start.wrapping_add(i));
            assert_eq!(point.at_us, start.wrapping_add(i * 2));
        }
        assert!(state.take_points().is_none(), "each swap is reported only once");
    }

    #[test]
    fn startup_interruption_waits_for_installation_and_is_reported_once() {
        let mut state = State::new(geometry(2, None), 2);
        assert!(!state.update(|state| state.fail(ReceiverError::Interrupted("track ended"))));
        assert!(state.update(|state| state.armed = true));
        assert!(state.status.transport_error);
        assert!(!state.update(|state| state.armed = true));
        assert!(!state.update(|state| state.fail(ReceiverError::Interrupted("connection closed"))));
        assert!(state.update(|state| state.error = Some(ReceiverError::Fatal("recovery rejected".into()))));
        assert!(!state.status.transport_error);

        let mut retired = State::new(geometry(3, None), 3);
        retired.closed = true;
        assert!(!retired.update(|state| state.armed = true));
        assert!(!retired.update(|state| state.fail(ReceiverError::Interrupted("track ended"))));
        assert!(retired.status.error.is_none());
    }

    #[test]
    fn receiver_retirement_fences_old_swaps_and_only_negotiated_interruptions_resume() {
        let mut legacy = State::new(geometry(1, Some(1)), 0);
        legacy.set_visible(true);
        swap(&mut legacy, 1, 10);
        assert!(legacy.take_points().is_none());
        legacy.fail(ReceiverError::Interrupted("connection lost"));
        legacy.refresh();
        assert!(!legacy.status.transport_error);

        let mut old = State::new(geometry(1, Some(100)), 1);
        old.set_visible(true);
        swap(&mut old, 100, 10);
        old.fail(ReceiverError::Interrupted("connection lost"));
        old.refresh();
        assert!(old.status.transport_error);
        old.closed = true;
        swap(&mut old, 101, 20);
        assert!(!old.status.playing);
        assert!(old.take_points().is_none());

        let mut replacement = State::new(geometry(2, Some(1)), 2);
        replacement.set_visible(true);
        swap(&mut replacement, 1, 30);
        assert_eq!(replacement.status.transport_epoch, 2);
        assert_eq!(
            replacement.take_points(),
            Some((
                2,
                vec![PresentedPoint {
                    rtp_timestamp: 1,
                    at_us: 30
                }]
            ))
        );
        replacement.fail(ReceiverError::Fatal("decoder failed".into()));
        replacement.fail(ReceiverError::Interrupted("connection lost"));
        replacement.refresh();
        assert!(!replacement.status.transport_error);
        assert_eq!(replacement.status.error.as_deref(), Some("decoder failed"));
    }

    #[test]
    fn status_follows_pictures_geometry_and_the_first_failure() {
        let mut state = State::new(geometry(1, None), 0);
        state.set_visible(true);
        assert!(!state.refresh(), "nothing presented yet");
        state.picture = Some(picture(1600, 900, 1000));
        assert!(state.refresh());
        assert_eq!((state.status.playing, state.status.presented_revision), (true, 0));
        assert_eq!(state.status.sequence, 1);
        // The anchor arrives: the picture already shown belongs to revision 1.
        state.geometry = geometry(1, Some(900));
        assert!(state.refresh());
        assert_eq!(state.status.presented_revision, 1);
        assert_eq!(state.take_revision(&Stats::default()), Some(1));
        state.picture = Some(picture(1600, 900, 2500));
        assert!(!state.refresh(), "more pictures of the same revision change nothing");
        // A resize: the old picture keeps playing but no longer counts.
        state.geometry = WindowGeometry {
            width: 1920,
            height: 1080,
            ..geometry(2, Some(4000))
        };
        assert!(state.refresh());
        assert_eq!((state.status.playing, state.status.presented_revision), (true, 0));
        state.picture = Some(picture(1920, 1080, 4000));
        assert!(state.refresh());
        assert_eq!(state.status.presented_revision, 2);
        assert_eq!(state.take_revision(&Stats::default()), None, "mixed geometry window");
        assert_eq!(
            state.take_revision(&Stats {
                presented: 1,
                picture: (1600, 900),
                ..Stats::default()
            }),
            None
        );
        assert_eq!(state.take_revision(&Stats::default()), Some(2));
        state.fail(ReceiverError::Fatal("first".into()));
        assert!(state.refresh());
        state.fail(ReceiverError::Fatal("second".into()));
        assert!(!state.refresh(), "only the first failure is reported");
        assert_eq!(state.status.error.as_deref(), Some("first"));
        assert_eq!(state.take_revision(&Stats::default()), None);
        assert_eq!(state.status.sequence, 5, "one step per reported change");
    }

    #[test]
    fn cursor_waits_for_matching_video_geometry_and_reuses_its_bitmap() {
        let mut cursor = CursorState::default();
        let mut status = Status {
            playing: true,
            presented_revision: 1,
            ..Status::default()
        };
        let image = Arc::new(SourceBitmap {
            width: 1,
            height: 1,
            hot_x: 0,
            hot_y: 0,
            bgra: Arc::from([0, 0, 0, 255]),
        });
        cursor.update(Some((
            2,
            CursorSample::Visible {
                x: 10,
                y: 3,
                bitmap: Arc::clone(&image),
            },
        )));
        assert!(cursor.visible(&status).is_none());
        status.presented_revision = 2;
        let first = cursor.visible(&status).unwrap();
        cursor.update(Some((
            2,
            CursorSample::Visible {
                x: 20,
                y: 3,
                bitmap: image,
            },
        )));
        let newest = cursor.visible(&status).unwrap();
        assert_eq!(newest.x, 20);
        assert!(Arc::ptr_eq(&newest.bitmap, &first.bitmap));
        cursor.update(Some((2, CursorSample::Hidden)));
        assert!(cursor.visible(&status).is_none());
    }

    #[test]
    fn the_page_receives_snake_case_status_fields() {
        let value = serde_json::to_value(Status {
            transport_epoch: 2,
            transport_error: false,
            sequence: 3,
            playing: true,
            presented_revision: 7,
            error: None,
        })
        .unwrap();
        assert_eq!(
            value,
            serde_json::json!({ "transport_epoch": 2, "transport_error": false, "sequence": 3, "playing": true, "presented_revision": 7, "error": null })
        );
    }
}
