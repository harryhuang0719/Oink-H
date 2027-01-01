use crate::capture::{self, CaptureSession, EncodedFrame};
use crate::cursor::{CHANNEL_LABEL, CursorBitmap, CursorMessage, CursorSample};
use crate::receiver::CURSOR_SDP_HINT;
use anyhow::{Context, Result, anyhow, bail, ensure};
use oink_foundation::window_share::{
    CaptureSample, CapturedPoint, DisplayPace, EncoderSample, MAX_SDP_BYTES, MAX_VIDEO_FPS, ViewerSample,
    WindowGeometry,
};
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{
    Attribute, Interceptor, PacerBuilder, PacerInterceptor, Packet, Registry, Slot, StreamInfo, TaggedPacket,
};
use rtc::media::Sample;
use rtc::media_stream::MediaStreamTrack;
use rtc::peer_connection::configuration::interceptor_registry::register_default_interceptors;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MediaEngine};
use rtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
    RTCRtpHeaderExtensionCapability, RtpCodecKind,
};
use rtc::sansio::Protocol;
use std::collections::VecDeque;
use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, watch};
use tokio::task::JoinHandle;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit};
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_local::{TrackLocal, TrackLocalEvent};
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCIceConnectionState, RTCIceGatheringState,
    RTCPeerConnectionIceErrorEvent, RTCPeerConnectionIceEvent, RTCPeerConnectionState, RTCSessionDescription,
    RTCStatsReportEntry, SettingEngine, SettingEngineBuilder, StatsSelector,
};
use webrtc::rtp_transceiver::RtpSender;

// Drain immediately. One extra slot absorbs a brief stall writing a large
// sample without forcing another IDR. Never let the backlog grow unbounded.
const FRAME_QUEUE_LIMIT: usize = 3;
/// Allow time for an in-flight forced frame before asking the encoder again.
const IDR_RETRY: Duration = Duration::from_millis(100);
/// Header extension that tells a browser receiver how long to hold frames.
const PLAYOUT_DELAY_URI: &str = "http://www.webrtc.org/experiments/rtp-hdrext/playout-delay";
/// Minimum and maximum playout delay of zero: decode and show each frame as
/// soon as it is complete. On loopback this cut Chrome's jitter buffer from
/// 10 ms to 1 ms; with a 20 ms maximum Chrome presented only 240 to 260 of
/// every 300 frames.
const PLAYOUT_DELAY_NONE: [u8; 3] = [0, 0, 0];
const MAX_ACCESS_UNIT_BYTES: usize = 4 * 1024 * 1024;
const SIGNAL_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// Measured rates are logged once per window while the sender runs.
const RATE_WINDOW: Duration = Duration::from_secs(10);
const FEEDBACK_WINDOW: Duration = Duration::from_secs(1);
// A 2K drag can send 80+ KiB in a single picture. Keep ordinary bursts
// below the viewer socket buffer and budget ~2 ms for a 56 KiB picture.
// This is a peak transport rate, independent of the encoder average.
const BURST_BYTES: usize = 24 * 1024;
// At the slowest smoothing step the tail of a 96 KiB delta takes
// <7 ms at 60 fps. Drain larger pictures and recovery IDRs at full speed.
const MAX_SMOOTH_BYTES: usize = 96 * 1024;
const BASE_PACING_BPS: u64 = 128_000_000;
const DEFAULT_FRAME_RATE: u32 = oink_foundation::window_share::DEFAULT_VIDEO_FPS;
const CURSOR_STARTUP_GRACE: Duration = Duration::from_secs(2);
const CURSOR_POLL_INTERVAL: Duration = Duration::from_micros(8_333);
const CURSOR_POSITION_REFRESH: Duration = Duration::from_millis(200);
const CURSOR_IMAGE_RETRY: Duration = Duration::from_millis(70);
const CURSOR_BACKLOG_TIMEOUT: Duration = Duration::from_secs(1);
/// Room for one complete bitmap. Motion has a separate, much lower cap.
const CURSOR_BUFFER_LIMIT: usize = 20 * 1024;
const CURSOR_MOTION_BUFFER_LIMIT: usize = 64;

type ErrorCallback = Arc<dyn Fn(String) + Send + Sync>;
type GeometryCallback = Arc<dyn Fn(WindowGeometry) + Send + Sync>;
type CaptureOwner = Arc<Mutex<Option<Arc<CaptureSession>>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ConnectionState {
    Pending,
    Connected,
    Closed,
}

struct State {
    closed: AtomicBool,
    cursor_advertised: AtomicBool,
    connection: watch::Sender<ConnectionState>,
    gathering: watch::Sender<bool>,
    on_error: ErrorCallback,
    /// The receiver's declared H.264 `level_idc`, 0 until negotiated.
    negotiated_level: AtomicU8,
    /// Encoded picture size, for level checks and the rate log.
    size: Mutex<(u32, u32)>,
}

impl State {
    fn stop(&self) {
        self.closed.store(true, Ordering::Release);
        self.connection.send_replace(ConnectionState::Closed);
    }

    fn fail(&self, error: impl Into<String>) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            let error = error.into();
            tracing::warn!(reason = %error, "window video sender failed");
            self.connection.send_replace(ConnectionState::Closed);
            (self.on_error)(error);
        }
    }

    fn check_open(&self) -> Result<()> {
        ensure!(!self.closed.load(Ordering::Acquire), "window video sender is closed");
        Ok(())
    }

    async fn closed(&self) {
        let mut state = self.connection.subscribe();
        loop {
            if *state.borrow_and_update() == ConnectionState::Closed {
                return;
            }
            if state.changed().await.is_err() {
                return;
            }
        }
    }
}

struct Handler(Arc<State>);

#[async_trait::async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_candidate(&self, event: RTCPeerConnectionIceEvent) {
        if let Ok(address) = event.candidate.address.parse::<IpAddr>() {
            tracing::info!(%address, port = event.candidate.port, kind = ?event.candidate.typ,
                "window video local candidate bound");
        }
    }

    async fn on_ice_candidate_error(&self, event: RTCPeerConnectionIceErrorEvent) {
        tracing::warn!(code = event.error_code, "window video candidate gathering error");
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        tracing::info!(?state, "window video ICE state");
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        tracing::info!(?state, "window video gathering state");
        if state == RTCIceGatheringState::Complete {
            self.0.gathering.send_replace(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        tracing::info!(?state, "window video connection state");
        match state {
            RTCPeerConnectionState::Connected if !self.0.closed.load(Ordering::Acquire) => {
                self.0.connection.send_replace(ConnectionState::Connected);
            }
            RTCPeerConnectionState::Disconnected | RTCPeerConnectionState::Failed => {
                self.0.fail("window video connection was interrupted");
            }
            RTCPeerConnectionState::Closed => {
                self.0.fail("window video connection closed");
            }
            _ => {}
        }
    }
}

/// Owns capture, one video track, and its media task. SDP strings are plain SDP,
/// not JSON descriptions. Callers must authenticate the peer before exchanging them.
pub struct Sender {
    connection: Arc<dyn PeerConnection>,
    state: Arc<State>,
    capture: CaptureOwner,
    frames: Arc<FrameQueue>,
    cursor_geometry: Option<watch::Sender<WindowGeometry>>,
    task: Mutex<Option<JoinHandle<()>>>,
    reporter: Mutex<Option<JoinHandle<()>>>,
    signaling: tokio::sync::Mutex<Signaling>,
    runtime: tokio::runtime::Handle,
    #[cfg(feature = "test-support")]
    wire_loss: Arc<AtomicU64>,
}

impl fmt::Debug for Sender {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Sender")
            .field("closed", &self.state.closed.load(Ordering::Acquire))
            .finish_non_exhaustive()
    }
}

#[derive(Default)]
struct Signaling {
    offer: Option<String>,
    answer: Option<String>,
}

impl Sender {
    /// The initial rate is the lesser of the fitted request and the verified display clock.
    #[allow(
        clippy::too_many_arguments,
        reason = "Capture mode, route, cursor ownership and callbacks are supplied together before streaming starts"
    )]
    pub async fn start(
        display: u32,
        geometry: WindowGeometry,
        initial_fps: u32,
        peer_address: SocketAddr,
        owns_cursor_hide: fn() -> bool,
        viewer_pointer: Arc<AtomicBool>,
        on_geometry: GeometryCallback,
        on_error: ErrorCallback,
    ) -> Result<Self> {
        let bind = crate::route::media_bind_address(peer_address).context("cannot select a route for window video")?;
        tracing::info!(%peer_address, requested_bind = %bind, "window video route selected");
        let (cursor_geometry, cursor_rect) = watch::channel(geometry);
        let mut sampler = capture::CursorSampler::new(display);
        let cursor = CursorSource {
            owns_cursor_hide,
            viewer_pointer,
            rect: cursor_rect,
            sample: Some(Box::new(move |geometry| sampler.sample(geometry))),
            #[cfg(feature = "test-support")]
            fixture: false,
        };
        let mut sender = Self::new(bind, initial_fps, on_geometry, on_error, Some(cursor)).await?;
        sender.cursor_geometry = Some(cursor_geometry);
        lock(&sender.frames.state).rates.revision = geometry.revision;
        *lock(&sender.state.size) = (geometry.width, geometry.height);
        let frames = Arc::clone(&sender.frames);
        let state = Arc::clone(&sender.state);
        let capture_state = Arc::clone(&state);
        let started = tokio::task::spawn_blocking(move || {
            capture::start_display(
                display,
                geometry,
                initial_fps,
                Arc::new(move |frame| {
                    if !state.closed.load(Ordering::Acquire)
                        && let Err(error) = frames.push(frame)
                    {
                        state.fail(error);
                    }
                }),
                Arc::new(move |error| capture_state.fail(error)),
            )
        })
        .await
        .context("display capture worker failed")?;

        match started {
            Ok(capture) => {
                // Keep the latest surface, not a prediction chain nobody can read
                // yet. Resuming the native capture forces a fresh IDR, even at rest.
                capture.set_viewer_visible(false);
                let mut pending = Some(capture);
                {
                    let mut owner = lock(&sender.capture);
                    if !sender.state.closed.load(Ordering::Acquire) {
                        *owner = pending.take().map(Arc::new);
                    }
                }
                if let Some(capture) = pending {
                    tokio::task::spawn_blocking(move || drop(capture)).await.ok();
                    sender.close().await;
                    bail!("display capture ended while starting");
                }
                Ok(sender)
            }
            Err(error) => {
                sender.close().await;
                Err(error)
            }
        }
    }

    async fn new(
        bind: SocketAddr,
        initial_fps: u32,
        on_geometry: GeometryCallback,
        on_error: ErrorCallback,
        cursor: Option<CursorSource>,
    ) -> Result<Self> {
        let frames = Arc::new(FrameQueue::new(initial_fps)?);
        let runtime = tokio::runtime::Handle::try_current().context("window video needs the agent runtime")?;
        let (connection_state, _) = watch::channel(ConnectionState::Pending);
        let (gathering, _) = watch::channel(false);
        let state = Arc::new(State {
            closed: AtomicBool::new(false),
            cursor_advertised: AtomicBool::new(false),
            connection: connection_state,
            gathering,
            on_error,
            negotiated_level: AtomicU8::new(0),
            size: Mutex::new((0, 0)),
        });
        let mut random = [0_u8; 4];
        getrandom::fill(&mut random).map_err(|error| anyhow!("cannot generate video stream identity: {error}"))?;
        let ssrc = u32::from_ne_bytes(random).max(1);
        let codec = RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".into(),
                rtcp_feedback: vec![RTCPFeedback {
                    typ: "ccm".into(),
                    parameter: "fir".into(),
                }],
            },
            payload_type: 102,
        };
        let mut media_engine = MediaEngine::default();
        media_engine.register_codec(codec.clone(), RtpCodecKind::Video)?;
        media_engine.register_header_extension(
            RTCRtpHeaderExtensionCapability {
                uri: PLAYOUT_DELAY_URI.to_owned(),
            },
            RtpCodecKind::Video,
            None,
        )?;
        let playout_delay_id = Arc::new(AtomicU8::new(0));
        let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
        #[cfg(feature = "test-support")]
        let wire_loss = Arc::new(AtomicU64::new(0));
        let registry = registry.with(
            Slot::from(500),
            WireObserver {
                frames: Arc::clone(&frames),
                read: VecDeque::new(),
                write: VecDeque::new(),
                #[cfg(feature = "test-support")]
                remaining: Arc::clone(&wire_loss),
            },
        );
        // Pace originals before the NACK cache. Repairs bypass the pacing
        // backlog so they can still meet the receiver's 40 ms deadline.
        let registry = registry.with(
            Slot::from(14_000),
            MediaObserver {
                read: VecDeque::new(),
                pacer: media_pacer(initial_fps),
                ssrc,
                last_timestamp: None,
                discard_picture: false,
                last_geometry: None,
                frames: Arc::clone(&frames),
                on_geometry,
                state: Arc::clone(&state),
                playout_delay_id: Arc::clone(&playout_delay_id),
            },
        );
        let connection: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_media_engine(media_engine)
                .with_interceptor_registry(registry)
                .with_handler(Arc::new(Handler(Arc::clone(&state))))
                .with_runtime(Arc::new(crate::runtime::MediaRuntime::Source))
                .with_setting_engine(media_settings())
                .with_data_channel_send_buffer_limit(CURSOR_BUFFER_LIMIT)
                // One kernel-selected route to the authenticated peer; never expand
                // wildcard binds across unrelated VPN or virtual interfaces.
                .with_udp_addrs(vec![bind])
                .build()
                .await?,
        );
        let track = match TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                format!("oink-window-{ssrc:08x}"),
                format!("window-video-{ssrc:08x}"),
                "Oink-H extended display".to_owned(),
                RtpCodecKind::Video,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec: codec.rtp_codec,
                    ..Default::default()
                }],
            ),
        ) {
            Ok(track) => Arc::new(track),
            Err(error) => {
                let _ = connection.close().await;
                return Err(error.into());
            }
        };
        let rtp_sender = match connection.add_track(Arc::clone(&track) as Arc<dyn TrackLocal>).await {
            Ok(sender) => sender,
            Err(error) => {
                let _ = connection.close().await;
                return Err(error.into());
            }
        };
        let cursor = if let Some(source) = cursor {
            let options = RTCDataChannelInit {
                ordered: false,
                max_retransmits: Some(0),
                ..Default::default()
            };
            match connection.create_data_channel(CHANNEL_LABEL, Some(options)).await {
                Ok(channel) => Some(CursorLink { channel, source }),
                Err(error) => {
                    tracing::debug!(%error, "window cursor channel unavailable");
                    None
                }
            }
        } else {
            None
        };
        let capture: CaptureOwner = Arc::new(Mutex::new(None));
        let reporter = tokio::spawn(report_rates(
            Arc::clone(&state),
            Arc::clone(&capture),
            Arc::clone(&frames),
        ));
        let task = tokio::spawn(run_media(MediaTask {
            connection: Arc::clone(&connection),
            state: Arc::clone(&state),
            capture: Arc::clone(&capture),
            frames: Arc::clone(&frames),
            track,
            rtp_sender,
            ssrc,
            playout_delay_id,
            cursor,
        }));
        Ok(Self {
            connection,
            state,
            capture,
            frames,
            cursor_geometry: None,
            task: Mutex::new(Some(task)),
            reporter: Mutex::new(Some(reporter)),
            signaling: tokio::sync::Mutex::new(Signaling::default()),
            runtime,
            #[cfg(feature = "test-support")]
            wire_loss,
        })
    }

    /// Returns a complete, non-trickle offer after host-candidate gathering.
    pub async fn offer(&self) -> Result<String> {
        let mut signaling = self.signaling.lock().await;
        self.state.check_open()?;
        if let Some(offer) = &signaling.offer {
            return Ok(offer.clone());
        }
        let offer = self.connection.create_offer(None).await?;
        self.connection.set_local_description(offer).await?;
        let mut gathering = self.state.gathering.subscribe();
        let wait = async {
            loop {
                if *gathering.borrow_and_update() {
                    return Ok::<(), anyhow::Error>(());
                }
                gathering.changed().await.context("video candidate gathering stopped")?;
            }
        };
        tokio::select! {
            _ = self.state.closed() => bail!("window video sender closed while gathering candidates"),
            result = tokio::time::timeout(SIGNAL_TIMEOUT, wait) => {
                result.context("window video candidate gathering timed out")??;
            }
        }
        let offer = self
            .connection
            .local_description()
            .await
            .context("video offer is unavailable")?
            .sdp;
        ensure!(
            offer.len() <= MAX_SDP_BYTES,
            "window video offer exceeds the signaling limit"
        );
        tracing::info!(candidates = ?candidate_summary(&offer), "window video offer gathered");
        signaling.offer = Some(offer.clone());
        Ok(offer)
    }

    /// Applies one authenticated receiver answer. Identical retransmits are safe.
    pub async fn answer(&self, sdp: String) -> Result<()> {
        ensure!(
            !sdp.is_empty() && sdp.len() <= MAX_SDP_BYTES,
            "invalid window video answer size"
        );
        let mut signaling = self.signaling.lock().await;
        self.state.check_open()?;
        ensure!(signaling.offer.is_some(), "window video offer has not been sent");
        if let Some(previous) = &signaling.answer {
            ensure!(previous == &sdp, "window video was already answered");
            return Ok(());
        }
        let answer = RTCSessionDescription::answer(sdp.clone()).context("invalid window video answer")?;
        // Applying the answer may publish Connected before it returns.
        self.state
            .cursor_advertised
            .store(sdp.lines().any(|line| line == CURSOR_SDP_HINT), Ordering::Release);
        self.connection.set_remote_description(answer).await?;
        tracing::info!(candidates = ?candidate_summary(&sdp), "window video answer applied");
        signaling.answer = Some(sdp);
        Ok(())
    }

    /// A confirmed Mac desktop location, even if the picture size did not change.
    pub fn display_bounds(&self) -> Option<oink_foundation::window_share::WindowRect> {
        lock(&self.capture).as_ref()?.confirmed_bounds()
    }

    /// Keep the peer connection, geometry and screen alive when the window
    /// is minimized. Do not send an old prediction chain on restoration.
    pub fn set_viewer_visible(&self, visible: bool) -> Result<()> {
        if visible {
            self.state.check_open()?;
        }
        self.frames.set_viewer_visible(visible, &self.capture);
        Ok(())
    }

    /// The viewer's rate ceiling, already fitted to the video dimensions.
    /// Repeated viewport reports must not undo a pressure-induced reduction.
    pub fn set_frame_rate(&self, fps: u32) -> Result<()> {
        validate_frame_rate(fps)?;
        self.state.check_open()?;
        let mut frames = lock(&self.frames.state);
        if frames.rates.cadence.requested != fps {
            let session = lock(&self.capture).clone().context("display capture is not running")?;
            frames.rates.set_ceiling(fps, |fps| session.set_frame_rate(fps))?;
        }
        Ok(())
    }

    /// Applies a new display rectangle and/or encoded size. Queued frames of the
    /// previous geometry are dropped; the next sent frame is a keyframe.
    pub fn resize(&self, geometry: WindowGeometry) -> Result<()> {
        self.state.check_open()?;
        {
            let mut frames = lock(&self.frames.state);
            ensure!(
                geometry.revision >= frames.rates.revision,
                "stale display capture geometry"
            );
            let capture = lock(&self.capture);
            let session = capture.as_ref().context("display capture is not running")?;
            if *lock(&self.state.size) != (geometry.width, geometry.height) {
                let requested = frames.rates.cadence.requested;
                frames.rates.set_ceiling(requested, |fps| session.set_frame_rate(fps))?;
            }
            session.resize(geometry)?;
            self.frames.change_revision(&mut frames, geometry.revision);
        }
        *lock(&self.state.size) = (geometry.width, geometry.height);
        if let Some(cursor_geometry) = &self.cursor_geometry {
            cursor_geometry.send_replace(geometry);
        }
        self.frames.changed.notify_one();
        Ok(())
    }

    /// Fresh input-link measurements, not cumulative packet loss or media RTT.
    /// Polls between heartbeats carry media pressure but no new RTT evidence.
    pub fn update_network(&self, rtt_ms: Option<u32>, loss_pct: Option<f64>, viewer: Option<&ViewerSample>) {
        let mut frames = lock(&self.frames.state);
        let revision = self.frames.sent_revision.load(Ordering::Acquire);
        if frames.closed
            || self.state.closed.load(Ordering::Acquire)
            || self.frames.hidden.load(Ordering::Acquire)
            || revision == 0
            || revision != frames.rates.revision
        {
            return;
        }
        let capture = lock(&self.capture);
        let Some(session) = capture.as_ref() else { return };
        let sample = NetworkSample::new(Instant::now(), session.counters(), &self.frames, &frames);
        frames.rates.poll_network(sample, rtt_ms, loss_pct, viewer, |percent| {
            session.set_bitrate_percent(percent)
        });
    }

    /// Append the fresh pictures accepted by the transport since the last poll.
    /// A matching viewer presentation is still required before measuring latency.
    pub fn drain_presentations(&self, out: &mut Vec<CapturedPoint>) {
        let mut frames = lock(&self.frames.state);
        if !self.state.closed.load(Ordering::Acquire) {
            frames.markers.drain(Instant::now(), out);
        }
    }

    /// The most recent complete, visible measurement interval of this sender.
    pub fn encoder_sample(&self) -> Option<EncoderSample> {
        let frames = lock(&self.frames.state);
        if self.state.closed.load(Ordering::Acquire) {
            return None;
        }
        frames.rates.sample(Instant::now())
    }

    /// Cumulative counts from screen capture to sent frames, for measuring rates.
    pub fn counters(&self) -> VideoCounters {
        counters(&self.state, &self.capture, &self.frames)
    }

    /// Stops capture and waits for the media task and peer connection to close.
    pub async fn close(&self) {
        self.state.stop();
        self.frames.close();
        let task = lock(&self.task).take();
        if let Some(task) = task {
            let _ = task.await;
        }
        stop_capture(&self.capture).await;
        let _ = self.connection.close().await;
    }

    /// Supplies real encoded fixtures to the same WebRTC sender, without opening
    /// screen capture. Available only to explicitly enabled verification tools.
    #[cfg(feature = "test-support")]
    pub async fn from_encoded(
        initial_fps: u32,
        on_geometry: GeometryCallback,
        on_error: ErrorCallback,
    ) -> Result<(Self, EncodedInput)> {
        Self::from_encoded_source(initial_fps, on_geometry, on_error, None).await
    }

    /// Supplies fixture video and a sampled cursor without opening screen capture.
    #[cfg(feature = "test-support")]
    pub async fn from_encoded_with_cursor(
        geometry: WindowGeometry,
        initial_fps: u32,
        sample: impl FnMut(WindowGeometry) -> Option<CursorSample> + Send + 'static,
        on_geometry: GeometryCallback,
        on_error: ErrorCallback,
    ) -> Result<(Self, EncodedInput)> {
        let (_, rect) = watch::channel(geometry);
        Self::from_encoded_source(
            initial_fps,
            on_geometry,
            on_error,
            Some(CursorSource {
                owns_cursor_hide: || false,
                viewer_pointer: Arc::default(),
                rect,
                sample: Some(Box::new(sample)),
                fixture: true,
            }),
        )
        .await
    }

    #[cfg(feature = "test-support")]
    async fn from_encoded_source(
        initial_fps: u32,
        on_geometry: GeometryCallback,
        on_error: ErrorCallback,
        cursor: Option<CursorSource>,
    ) -> Result<(Self, EncodedInput)> {
        let sender = Self::new(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            initial_fps,
            on_geometry,
            on_error,
            cursor,
        )
        .await?;
        let input = EncodedInput {
            frames: Arc::clone(&sender.frames),
            state: Arc::clone(&sender.state),
            wire_loss: Arc::clone(&sender.wire_loss),
        };
        Ok((sender, input))
    }
}

fn media_settings() -> SettingEngine {
    // The browser receives our concrete, routed host candidate and initiates
    // authenticated checks. Learn its actual source as a peer-reflexive candidate
    // rather than trusting this dependency's incomplete A/AAAA mDNS resolver.
    SettingEngineBuilder::new()
        .with_multicast_dns_mode(MulticastDnsMode::Disabled)
        .build()
}

#[derive(Debug, Default, PartialEq, Eq)]
struct CandidateSummary {
    total: usize,
    host: usize,
    srflx: usize,
    prflx: usize,
    relay: usize,
    ipv4: usize,
    ipv6: usize,
    mdns: usize,
}

fn candidate_summary(sdp: &str) -> CandidateSummary {
    let mut result = CandidateSummary::default();
    for line in sdp.lines().filter_map(|line| line.strip_prefix("a=candidate:")) {
        let fields: Vec<_> = line.split_whitespace().take(8).collect();
        if fields.len() != 8 || fields[6] != "typ" {
            continue;
        }
        result.total += 1;
        match fields[7] {
            "host" => result.host += 1,
            "srflx" => result.srflx += 1,
            "prflx" => result.prflx += 1,
            "relay" => result.relay += 1,
            _ => {}
        }
        match fields[4].parse::<IpAddr>() {
            Ok(IpAddr::V4(_)) => result.ipv4 += 1,
            Ok(IpAddr::V6(_)) => result.ipv6 += 1,
            Err(_) if fields[4].trim_end_matches('.').to_ascii_lowercase().ends_with(".local") => result.mdns += 1,
            Err(_) => {}
        }
    }
    result
}

async fn log_selected_pair_summary(connection: &dyn PeerConnection) {
    let Ok(report) = tokio::time::timeout(
        Duration::from_millis(500),
        connection.get_stats(Instant::now(), StatsSelector::None),
    )
    .await
    else {
        tracing::info!("window video final statistics unavailable");
        return;
    };
    let mut selected_pairs = 0;
    for entry in report.iter() {
        if let RTCStatsReportEntry::IceCandidatePair(pair) = entry {
            selected_pairs += 1;
            if selected_pairs <= 4 {
                tracing::info!(state = ?pair.state, nominated = pair.nominated,
                    requests_sent = pair.requests_sent, responses_received = pair.responses_received,
                    bytes_sent = pair.bytes_sent, bytes_received = pair.bytes_received,
                    "window video selected ICE pair statistics");
            }
        }
    }
    // rtc 0.21.1 exposes pair statistics only after selection. Zero entries do
    // not imply that no connectivity checks were sent during Checking.
    tracing::info!(selected_pairs, "window video terminal selected-pair summary");
}

impl Drop for Sender {
    fn drop(&mut self) {
        self.state.stop();
        self.frames.close();
        if let Some(task) = lock(&self.task).take() {
            task.abort();
        }
        if let Some(reporter) = lock(&self.reporter).take() {
            reporter.abort();
        }
        // Native Drop revokes and drains callbacks before freeing their context.
        // Never call this from a capture callback; callbacks only post owner events.
        drop(lock(&self.capture).take());
        let connection = Arc::clone(&self.connection);
        self.runtime.spawn(async move {
            let _ = connection.close().await;
        });
    }
}

#[cfg(feature = "test-support")]
#[derive(Clone)]
pub struct EncodedInput {
    frames: Arc<FrameQueue>,
    state: Arc<State>,
    wire_loss: Arc<AtomicU64>,
}

#[cfg(feature = "test-support")]
impl fmt::Debug for EncodedInput {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EncodedInput").finish_non_exhaustive()
    }
}

#[cfg(feature = "test-support")]
impl EncodedInput {
    pub fn push(&self, frame: EncodedFrame) -> Result<()> {
        self.state.check_open()?;
        self.frames.push(frame).map_err(|error| anyhow!(error))
    }

    /// Drops the next `count` media packets on their way to the network, after
    /// the sender has kept them for retransmission: what a lossy link does.
    pub fn lose_packets(&self, count: u64) {
        self.wire_loss.store(count, Ordering::Release);
    }
}

/// Count actual media and repairs after the NACK responder. Tests can
/// simulate wire loss here without deleting the cached originals.
struct WireObserver {
    frames: Arc<FrameQueue>,
    read: VecDeque<TaggedPacket>,
    write: VecDeque<TaggedPacket>,
    #[cfg(feature = "test-support")]
    remaining: Arc<AtomicU64>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for WireObserver {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = rtc::shared::error::Error;
    type Time = Instant;

    fn handle_read(&mut self, packet: TaggedPacket) -> std::result::Result<(), Self::Error> {
        self.read.push_back(packet);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, packet: TaggedPacket) -> std::result::Result<(), Self::Error> {
        if matches!(packet.message.packet, Packet::Rtp(_)) {
            // Includes repairs and originals that had already entered the pacer.
            if self.frames.hidden.load(Ordering::Acquire) {
                return Ok(());
            }
            self.frames.packets.fetch_add(1, Ordering::Relaxed);
            if packet.message.has(&Attribute::Retransmission) {
                self.frames.repairs.fetch_add(1, Ordering::Relaxed);
            }
            #[cfg(feature = "test-support")]
            if self
                .remaining
                .try_update(Ordering::AcqRel, Ordering::Acquire, |left| left.checked_sub(1))
                .is_ok()
            {
                return Ok(());
            }
        }
        self.write.push_back(packet);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write.pop_front()
    }
}

impl Interceptor for WireObserver {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

type SampleCursor = Box<dyn FnMut(WindowGeometry) -> Option<CursorSample> + Send>;

struct CursorSource {
    /// Whether a KVM handoff keeps this Mac's cursor hidden. The pointer is on
    /// another computer then, and the Mac cursor rests where it was left.
    owns_cursor_hide: fn() -> bool,
    /// Set while the viewer's own pointer leads the motion on this display.
    viewer_pointer: Arc<AtomicBool>,
    rect: watch::Receiver<WindowGeometry>,
    sample: Option<SampleCursor>,
    #[cfg(feature = "test-support")]
    fixture: bool,
}

impl CursorSource {
    /// Whether this Mac's cursor is kept out of the viewer. The viewer shows it
    /// only while something on the Mac side moves it. The viewer's computer
    /// draws its own pointer, and a cursor that a handoff left behind would be
    /// a second, stale one.
    fn withheld(&self) -> bool {
        self.viewer_pointer.load(Ordering::Acquire) || (self.owns_cursor_hide)()
    }

    async fn sample(&mut self, geometry: WindowGeometry) -> Option<CursorSample> {
        if self.withheld() {
            return Some(CursorSample::Hidden);
        }
        let mut sampler = self.sample.take()?;
        let (sampler, sample) = tokio::task::spawn_blocking(move || {
            let sample = sampler(geometry);
            (sampler, sample)
        })
        .await
        .ok()?;
        self.sample = Some(sampler);
        // Ownership may have changed while AppKit was loading a bitmap.
        if self.withheld() {
            Some(CursorSample::Hidden)
        } else {
            sample
        }
    }

    async fn set_embedded(&mut self, capture: &CaptureOwner, embedded: bool) -> Result<()> {
        #[cfg(feature = "test-support")]
        if self.fixture {
            return Ok(());
        }
        let session = lock(capture).clone().context("display capture is not running")?;
        tokio::task::spawn_blocking(move || session.set_embedded_cursor(embedded))
            .await
            .context("cursor configuration worker failed")?
    }
}

struct CursorLink {
    channel: Arc<dyn DataChannel>,
    source: CursorSource,
}

impl CursorLink {
    async fn prepare(mut self, state: &State, capture: &CaptureOwner, frames: &FrameQueue) -> Option<Self> {
        if !state.cursor_advertised.load(Ordering::Acquire) {
            let _ = self.channel.close().await;
            return None;
        }
        let ready = tokio::select! {
            _ = state.closed() => false,
            result = tokio::time::timeout(CURSOR_STARTUP_GRACE, wait_for_cursor_ready(self.channel.as_ref())) => {
                result.unwrap_or(false)
            }
        };
        if ready {
            let geometry = *self.source.rect.borrow();
            if frames.hidden.load(Ordering::Acquire) || self.source.sample(geometry).await.is_some() {
                match self.source.set_embedded(capture, false).await {
                    Ok(()) => {
                        tracing::info!("window cursor is sent independently of video");
                        return Some(self);
                    }
                    Err(error) => tracing::warn!(%error, "could not enable independent window cursor"),
                }
            }
        }
        let _ = self.channel.close().await;
        None
    }

    async fn publish(mut self, state: &State, capture: &CaptureOwner, frames: &FrameQueue) {
        let mut ticker = tokio::time::interval(CURSOR_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut latest = CursorPublisher::default();
        let mut last_progress = Instant::now();
        loop {
            tokio::select! {
                _ = state.closed() => return,
                event = self.channel.poll() => match event {
                    Some(DataChannelEvent::OnMessage(message)) if !message.is_string => {
                        match CursorMessage::decode(&message.data) {
                            Some(CursorMessage::ImageAck { id }) => latest.acknowledge_image(id),
                            Some(CursorMessage::PlaybackPressure { sequence, overloaded }) => {
                                let mut state = lock(&frames.state);
                                if state.rates.recent.is_some() && !state.rates.idle {
                                    state.rates.cadence.feedback(sequence, overloaded, Instant::now());
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(DataChannelEvent::OnClosing | DataChannelEvent::OnClose) | None => break,
                    _ => {}
                },
                _ = ticker.tick() => {
                    if frames.hidden.load(Ordering::Acquire) {
                        last_progress = Instant::now();
                        continue;
                    }
                    let geometry = *self.source.rect.borrow_and_update();
                    let sample = self.source.sample(geometry).await;
                    // AppKit may have blocked while the viewer was minimized.
                    if frames.hidden.load(Ordering::Acquire) || state.closed.load(Ordering::Acquire) {
                        continue;
                    }
                    let Some(sample) = sample else { break };
                    match latest.send(self.channel.as_ref(), geometry.revision, sample, &frames.hidden).await {
                        Ok(true) => last_progress = Instant::now(),
                        Ok(false) if last_progress.elapsed() < CURSOR_BACKLOG_TIMEOUT => {},
                        _ => break,
                    }
                }
            }
        }
        if !frames.hidden.load(Ordering::Acquire) && !state.closed.load(Ordering::Acquire) {
            let _ = send_cursor(self.channel.as_ref(), &CursorMessage::Disabled).await;
        }
        let _ = self.channel.close().await;
        if !state.closed.load(Ordering::Acquire) {
            match self.source.set_embedded(capture, true).await {
                Ok(()) => {
                    frames.recover();
                    frames.changed.notify_one();
                    tracing::info!("window cursor returned to video");
                }
                Err(error) => tracing::warn!(%error, "could not restore cursor in window video"),
            }
        }
    }
}

async fn wait_for_cursor_ready(channel: &dyn DataChannel) -> bool {
    while let Some(event) = channel.poll().await {
        match event {
            DataChannelEvent::OnMessage(message)
                if !message.is_string && matches!(CursorMessage::decode(&message.data), Some(CursorMessage::Ready)) =>
            {
                return true;
            }
            DataChannelEvent::OnClosing | DataChannelEvent::OnClose => return false,
            _ => {}
        }
    }
    false
}

type CursorPoint = Option<(u32, u16, u16)>;

#[derive(Default)]
struct CursorPublisher {
    bitmap: Option<Arc<CursorBitmap>>,
    bitmap_id: u32,
    bitmap_sent: Option<Instant>,
    bitmap_acknowledged: bool,
    position: Option<(u64, CursorPoint, Instant)>,
    sequence: u32,
}

impl CursorPublisher {
    fn acknowledge_image(&mut self, id: u32) {
        if self.bitmap_id == id {
            self.bitmap_acknowledged = true;
        }
    }

    /// False means the last unsent update can be replaced by the next sample.
    async fn send(
        &mut self,
        channel: &dyn DataChannel,
        revision: u64,
        sample: CursorSample,
        hidden: &AtomicBool,
    ) -> Result<bool> {
        if channel.outstanding_bytes().await? >= CURSOR_MOTION_BUFFER_LIMIT || hidden.load(Ordering::Acquire) {
            return Ok(false);
        }
        let now = Instant::now();
        let point = match sample {
            CursorSample::Hidden => None,
            CursorSample::Visible { x, y, bitmap } => {
                if self.bitmap.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &bitmap)) {
                    self.bitmap = Some(Arc::clone(&bitmap));
                    self.bitmap_id = self.bitmap_id.wrapping_add(1).max(1);
                    self.bitmap_sent = None;
                    self.bitmap_acknowledged = false;
                }
                if !self.bitmap_acknowledged
                    && self
                        .bitmap_sent
                        .is_none_or(|sent| now.duration_since(sent) >= CURSOR_IMAGE_RETRY)
                {
                    let image = CursorMessage::Image {
                        id: self.bitmap_id,
                        bitmap: (*bitmap).clone(),
                    };
                    if !send_cursor(channel, &image).await? {
                        return Ok(false);
                    }
                    self.bitmap_sent = Some(now);
                }
                Some((self.bitmap_id, x, y))
            }
        };
        if self.position.is_some_and(|(last_revision, last_point, sent)| {
            last_revision == revision && last_point == point && now.duration_since(sent) < CURSOR_POSITION_REFRESH
        }) {
            return Ok(true);
        }
        if hidden.load(Ordering::Acquire) {
            return Ok(false);
        }
        let sequence = self.sequence.wrapping_add(1);
        if !send_cursor(
            channel,
            &CursorMessage::Position {
                sequence,
                revision,
                point,
            },
        )
        .await?
        {
            return Ok(false);
        }
        self.sequence = sequence;
        self.position = Some((revision, point, now));
        Ok(true)
    }
}

async fn send_cursor(channel: &dyn DataChannel, message: &CursorMessage) -> Result<bool> {
    let payload = message.encode();
    match channel.try_send(payload.as_slice().into()).await {
        Ok(()) => Ok(true),
        Err(webrtc::error::Error::ErrSendBufferFull) => Ok(false),
        Err(error) => Err(error.into()),
    }
}

struct MediaTask {
    connection: Arc<dyn PeerConnection>,
    state: Arc<State>,
    capture: CaptureOwner,
    frames: Arc<FrameQueue>,
    track: Arc<TrackLocalStaticSample>,
    rtp_sender: Arc<dyn RtpSender>,
    ssrc: u32,
    playout_delay_id: Arc<AtomicU8>,
    cursor: Option<CursorLink>,
}

async fn run_media(task: MediaTask) {
    let MediaTask {
        connection,
        state,
        capture,
        frames,
        track,
        rtp_sender,
        ssrc,
        playout_delay_id,
        cursor,
    } = task;
    let media = Media {
        state: &state,
        capture: &capture,
        frames: &frames,
        track: &track,
        rtp_sender: &rtp_sender,
        ssrc,
        playout_delay_id: &playout_delay_id,
    };
    match wait_connected(&state).await {
        Ok(true) => {
            let cursor = match cursor {
                Some(cursor) => cursor.prepare(&state, &capture, &frames).await,
                None => None,
            };
            let video = async {
                if let Err(error) = send_frames(media).await {
                    state.fail(error.to_string());
                }
            };
            let cursor = async {
                if let Some(cursor) = cursor {
                    cursor.publish(&state, &capture, &frames).await;
                }
            };
            tokio::join!(video, cursor);
        }
        Ok(false) => {}
        Err(error) => state.fail(error.to_string()),
    }
    log_selected_pair_summary(connection.as_ref()).await;
    frames.close();
    stop_capture(&capture).await;
    let _ = connection.close().await;
}

async fn wait_connected(state: &State) -> Result<bool> {
    let mut connection = state.connection.subscribe();
    tokio::time::timeout(CONNECT_TIMEOUT, async {
        loop {
            match *connection.borrow_and_update() {
                ConnectionState::Connected => return true,
                ConnectionState::Closed => return false,
                ConnectionState::Pending => {}
            }
            if connection.changed().await.is_err() {
                return false;
            }
        }
    })
    .await
    .context("window video connection timed out")
}

struct Media<'a> {
    state: &'a State,
    capture: &'a CaptureOwner,
    frames: &'a FrameQueue,
    track: &'a TrackLocalStaticSample,
    rtp_sender: &'a Arc<dyn RtpSender>,
    ssrc: u32,
    playout_delay_id: &'a AtomicU8,
}

async fn send_frames(media: Media<'_>) -> Result<()> {
    let Media {
        state,
        capture,
        frames,
        track,
        rtp_sender,
        ssrc,
        playout_delay_id,
    } = media;
    let parameters = rtp_sender.get_parameters().await.map_err(track_error)?.rtp_parameters;
    // Zero while the receiver did not accept the extension; it then buffers as it sees fit.
    let playout_delay = parameters
        .header_extensions
        .iter()
        .find(|extension| extension.uri == PLAYOUT_DELAY_URI)
        .and_then(|extension| u8::try_from(extension.id).ok())
        .filter(|id| (1..=14).contains(id))
        .unwrap_or(0);
    playout_delay_id.store(playout_delay, Ordering::Release);
    tracing::info!(
        immediate_playout = playout_delay != 0,
        "window video receiver playout negotiated"
    );
    let codec = parameters
        .codecs
        .into_iter()
        .find(|codec| codec.rtp_codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_H264))
        .context("the receiver did not negotiate H.264 video")?;
    ensure!(
        codec.rtp_codec.clock_rate == 90_000,
        "unexpected window video clock rate"
    );
    let negotiated = validate_h264_answer(&codec.rtp_codec.sdp_fmtp_line)?;
    state.negotiated_level.store(negotiated, Ordering::Relaxed);
    let target = lock(&frames.state).rates.cadence.target;
    log_negotiated_level(negotiated, *lock(&state.size), target);
    let payload_type = codec.payload_type;
    frames.start_stream(capture);
    loop {
        if state.closed.load(Ordering::Acquire) {
            return Ok(());
        }
        // Feedback must not starve when capture keeps the queue continuously full.
        tokio::select! {
            biased;
            event = track.poll() => handle_feedback(event, frames)?,
            _ = std::future::ready(()) => {}
        }
        if frames.take_keyframe_request()
            && let Some(capture) = lock(capture).as_ref()
        {
            capture.request_keyframe();
        }
        if let Some(queued) = frames.pop() {
            if !queued.skipped_duration.is_zero() {
                // The pinned H.264 packetizer advances its clock for an empty
                // sample without generating packets or sequence-number holes.
                // Advance before the recovery IDR, not on the following frame.
                let skipped = Sample {
                    duration: queued.skipped_duration,
                    ..Sample::new(queued.frame.timestamp)
                };
                track
                    .sample_writer(ssrc, payload_type)
                    .write_sample(&skipped)
                    .await
                    .map_err(track_error)?;
            }
            if !lock(&frames.state).markers.push(&queued)? {
                frames.skipped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            let frame = queued.frame;
            let sample = Sample {
                data: frame.data.into(),
                duration: frame.duration,
                ..Sample::new(frame.timestamp)
            };
            tokio::select! {
                _ = state.closed() => return Ok(()),
                result = tokio::time::timeout(WRITE_TIMEOUT, track.sample_writer(ssrc, payload_type).write_sample(&sample)) => {
                    result.context("window video send timed out")?.map_err(track_error)?;
                    let mut queue = lock(&frames.state);
                    queue.markers.submitted();
                    frames.sent.fetch_add(1, Ordering::Relaxed);
                    frames.sent_bytes.fetch_add(sample.data.len() as u64, Ordering::Relaxed);
                    if queued.idr {
                        frames.sent_keyframes.fetch_add(1, Ordering::Relaxed);
                        if queued.generation == queue.markers.generation {
                            frames.sent_revision.store(frame.geometry.revision, Ordering::Release);
                        }
                    }
                }
            }
            continue;
        }
        tokio::select! {
            _ = state.closed() => return Ok(()),
            _ = frames.changed.notified() => {}
            event = track.poll() => handle_feedback(event, frames)?,
        }
    }
}

fn track_error(error: webrtc::error::Error) -> anyhow::Error {
    use webrtc::error::Error;
    match error {
        Error::ErrConnectionClosed => anyhow!("window video connection closed"),
        // The pinned static track flattens the packet errors for an entire
        // sample. A closed driver channel can win the race with track.poll().
        Error::Other(detail)
            if detail.starts_with("SendError(")
                || detail.lines().next() == Some("bind failed")
                || detail.lines().next() == Some("track is not binding yet") =>
        {
            anyhow!("window video track ended")
        }
        error => error.into(),
    }
}

fn handle_feedback(event: Option<TrackLocalEvent>, frames: &FrameQueue) -> Result<()> {
    match event {
        Some(TrackLocalEvent::OnRtcpPacket(packets))
            if packets.iter().any(|packet| is_keyframe_request(packet.as_ref())) =>
        {
            frames.on_keyframe_request();
        }
        Some(_) => {}
        None => bail!("window video track ended"),
    }
    Ok(())
}

/// Checks the receiver's H.264 parameters and returns its declared `level_idc`.
fn validate_h264_answer(fmtp: &str) -> Result<u8> {
    let value = |name: &str| {
        fmtp.split(';').find_map(|item| {
            let (key, value) = item.trim().split_once('=')?;
            key.eq_ignore_ascii_case(name).then_some(value.trim())
        })
    };
    ensure!(
        value("packetization-mode") == Some("1"),
        "receiver requires unsupported H.264 packetization"
    );
    let profile = value("profile-level-id").unwrap_or("42e01f");
    ensure!(
        profile.len() == 6 && profile.bytes().all(|byte| byte.is_ascii_hexdigit()),
        "invalid negotiated H.264 profile"
    );
    let profile = u32::from_str_radix(profile, 16)?;
    ensure!(
        profile >> 16 == 0x42 && ((profile >> 8) & 0x4f) == 0x40,
        "receiver did not negotiate constrained-baseline H.264"
    );
    ensure!(
        profile & 0xff >= 0x1f,
        "receiver's H.264 level cannot display 720p video"
    );
    Ok((profile & 0xff) as u8)
}

/// Lowest H.264 `level_idc` whose frame size and macroblock rate limits
/// (ITU-T H.264 Table A-1) cover `width × height` at `fps`; 0 if none does.
fn h264_level_for(width: u32, height: u32, fps: u32) -> u8 {
    const LEVELS: [(u8, u64, u64); 8] = [
        (31, 108_000, 3_600),
        (32, 216_000, 5_120),
        (40, 245_760, 8_192),
        (41, 245_760, 8_192),
        (42, 522_240, 8_704),
        (50, 589_824, 22_080),
        (51, 983_040, 36_864),
        (52, 2_073_600, 36_864),
    ];
    let macroblocks = u64::from(width.div_ceil(16)) * u64::from(height.div_ceil(16));
    let rate = macroblocks * u64::from(fps);
    LEVELS
        .iter()
        .find(|(_, max_rate, max_size)| macroblocks <= *max_size && rate <= *max_rate)
        .map_or(0, |(level, _, _)| *level)
}

fn level_text(level_idc: u64) -> String {
    if level_idc == 0 {
        "-".into()
    } else {
        format!("{}.{}", level_idc / 10, level_idc % 10)
    }
}

/// The offer keeps WebRTC's common 42e01f; with level-asymmetry-allowed the
/// answer's level is what the receiver declares it can decode. Chromium and
/// WebView2 typically declare 3.1 while decoding higher levels. Report a gap
/// plainly instead of treating the declaration as proof of smooth playback.
fn log_negotiated_level(negotiated: u8, (width, height): (u32, u32), fps: u32) {
    let required = h264_level_for(width, height, fps);
    tracing::info!(
        negotiated_level = %level_text(negotiated.into()),
        required_level = %level_text(required.into()),
        width,
        height,
        fps,
        "window video H.264 negotiated"
    );
    if required == 0 || negotiated < required {
        tracing::warn!(
            negotiated_level = %level_text(negotiated.into()),
            required_level = %level_text(required.into()),
            width,
            height,
            fps,
            "receiver declared a lower H.264 level than this stream needs; playback relies on decoding beyond the declaration"
        );
    }
}

async fn stop_capture(capture: &CaptureOwner) {
    let owned = lock(capture).take();
    if let Some(owned) = owned {
        let _ = tokio::task::spawn_blocking(move || drop(owned)).await;
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Default)]
struct FrameQueue {
    state: Mutex<Frames>,
    hidden: AtomicBool,
    changed: Notify,
    /// Encoded frames queued for sending.
    queued: AtomicU64,
    /// Encoded frames never sent: superseded while waiting for a keyframe, or
    /// flushed for recovery, overflow or a restart.
    skipped: AtomicU64,
    /// Frames handed to the peer connection.
    sent: AtomicU64,
    sent_bytes: AtomicU64,
    packets: AtomicU64,
    repairs: AtomicU64,
    sent_keyframes: AtomicU64,
    sent_revision: AtomicU64,
    overflows: AtomicU64,
    keyframe_requests: AtomicU64,
    skipped_waiting: AtomicU64,
}

#[derive(Default)]
struct Frames {
    frames: VecDeque<QueuedFrame>,
    markers: FrameMarkers,
    connected: bool,
    rates: RateMonitor,
    chain: Chain,
    closed: bool,
    skipped_duration: Duration,
}

struct QueuedFrame {
    frame: EncodedFrame,
    generation: u64,
    skipped_duration: Duration,
    idr: bool,
}

#[derive(Default, PartialEq, Eq)]
enum Chain {
    #[default]
    NeedIdr,
    Requested(Instant),
    Ready,
}

impl Frames {
    /// Keep the RTP clock continuous when unsent pictures are abandoned.
    fn discard(&mut self, count: usize) {
        for old in self.frames.drain(..count) {
            self.skipped_duration = self
                .skipped_duration
                .saturating_add(old.frame.duration)
                .saturating_add(old.skipped_duration);
        }
        if let Some(first) = self.frames.front_mut() {
            first.skipped_duration = first.skipped_duration.saturating_add(self.skipped_duration);
            self.skipped_duration = Duration::ZERO;
        }
    }
}

impl FrameQueue {
    fn new(initial_fps: u32) -> Result<Self> {
        validate_frame_rate(initial_fps)?;
        let queue = Self::default();
        {
            let mut state = lock(&queue.state);
            state.frames.reserve_exact(FRAME_QUEUE_LIMIT);
            state.rates.cadence.reset(initial_fps);
        }
        Ok(queue)
    }

    fn begin_picture(
        &self,
        timestamp: u32,
        now: Instant,
        pacer: &mut PacerInterceptor,
    ) -> Result<Option<WindowGeometry>> {
        let mut state = lock(&self.state);
        let pacing = if pacer.queued() != 0
            || !state.frames.is_empty()
            || state.markers.pending.len() > 1
            || state.chain != Chain::Ready
        {
            PicturePacing::Drain
        } else {
            state.markers.pending.front().context("missing RTP marker")?.pacing
        };
        let geometry = state.markers.observe(timestamp)?;
        if geometry.is_some() {
            // rtc 0.21.5 only observes TargetBitrateChanged on the READ leg.
            // Waiting for remote RTCP could miss a whole spike (or a reset).
            let rates = &mut state.rates;
            let peak = rates.picture_peak(now, pacing == PicturePacing::Drain);
            let bucket = pacer.pacer_mut();
            if bucket.target_bitrate() != peak as f64 {
                bucket.set_target_bitrate(peak as f64);
            }

            let large = (pacing == PicturePacing::LargeDelta).then(|| {
                (
                    now,
                    self.packets.load(Ordering::Relaxed),
                    self.repairs.load(Ordering::Relaxed),
                )
            });
            let trim = rates.budget.burst.opening_trim_bits(large, rates.cadence.target, peak);
            if trim != 0 {
                // Enqueue refills at this same instant. Trim only excess
                // credit, never debit a depleted bucket or change its cap.
                bucket.refill(now);
                let excess = bucket.budget_bits() - (bucket.burst_bits() - trim as f64);
                if excess > 0.0 {
                    bucket.consume(excess);
                }
            }
        }
        Ok(geometry)
    }

    fn start_stream(&self, capture: &CaptureOwner) {
        let mut state = lock(&self.state);
        if state.closed {
            return;
        }
        state.connected = true;
        if !self.hidden.load(Ordering::Acquire)
            && let Some(session) = lock(capture).as_ref()
        {
            session.set_viewer_visible(true);
            // Resume itself forces an IDR. Do not race it with another one.
            state.chain = Chain::Requested(Instant::now());
        }
    }

    fn set_viewer_visible(&self, visible: bool, capture: &CaptureOwner) -> bool {
        let mut state = lock(&self.state);
        if self.hidden.swap(!visible, Ordering::AcqRel) != visible {
            return false;
        }
        self.invalidate(&mut state);
        state.markers.invalidate();
        state.rates.clear_measurements();
        self.sent_revision.store(0, Ordering::Release);
        if state.connected
            && let Some(session) = lock(capture).as_ref()
        {
            if visible {
                let requested = state.rates.cadence.requested;
                if let Err(error) = state.rates.set_ceiling(requested, |fps| session.set_frame_rate(fps)) {
                    tracing::warn!(%error, "could not restore display cadence");
                }
            }
            session.set_viewer_visible(visible);
            if visible {
                state.chain = Chain::Requested(Instant::now());
            }
        }
        drop(state);
        if visible {
            self.changed.notify_one();
        }
        true
    }

    fn push(&self, frame: EncodedFrame) -> std::result::Result<(), String> {
        if frame.data.is_empty() || frame.data.len() > MAX_ACCESS_UNIT_BYTES || !frame.geometry.valid() {
            return Err("invalid window video frame".into());
        }
        // A duration shorter than one 90 kHz tick aliases the next picture's RTP timestamp.
        if frame.duration < Duration::from_nanos(1_000_000_000_u64.div_ceil(90_000))
            || frame.duration > Duration::from_secs(10)
        {
            return Err("invalid window video frame duration".into());
        }
        let idr = picture_is_idr(&frame.data).ok_or_else(|| "window video frame has no picture".to_owned())?;
        let mut state = lock(&self.state);
        if !state.connected || state.closed || self.hidden.load(Ordering::Acquire) {
            return Ok(());
        }
        // Native geometry changes are asynchronous. A late callback from the
        // old origin must neither reopen the old chain nor relabel its rates.
        if frame.geometry.revision < state.rates.revision {
            return Ok(());
        }
        if frame.geometry.revision > state.rates.revision {
            self.change_revision(&mut state, frame.geometry.revision);
        }
        if state.frames.len() == FRAME_QUEUE_LIMIT {
            self.overflows.fetch_add(1, Ordering::Relaxed);
            // Keep the newest decodable suffix if a recovery IDR arrived
            // during the stall. Never drop a P-frame and send its dependants.
            let drop_count = if idr {
                FRAME_QUEUE_LIMIT
            } else {
                state
                    .frames
                    .iter()
                    .rposition(|queued| queued.idr)
                    .filter(|index| *index > 0)
                    .unwrap_or(FRAME_QUEUE_LIMIT)
            };
            self.skipped.fetch_add(drop_count as u64, Ordering::Relaxed);
            state.discard(drop_count);
            if state.frames.is_empty() {
                state.chain = Chain::NeedIdr;
            }
        }
        if state.chain != Chain::Ready && !idr {
            self.skipped.fetch_add(1, Ordering::Relaxed);
            self.skipped_waiting.fetch_add(1, Ordering::Relaxed);
            state.skipped_duration = state.skipped_duration.saturating_add(frame.duration);
        } else {
            self.queued.fetch_add(1, Ordering::Relaxed);
            state.chain = Chain::Ready;
            let skipped_duration = state.skipped_duration;
            state.skipped_duration = Duration::ZERO;
            if frame.captured_us.is_some() {
                state.rates.idle = false;
                state.rates.quiet = 0;
            }
            let generation = state.markers.generation;
            state.frames.push_back(QueuedFrame {
                frame,
                generation,
                skipped_duration,
                idr,
            });
        }
        drop(state);
        self.changed.notify_one();
        Ok(())
    }

    fn pop(&self) -> Option<QueuedFrame> {
        lock(&self.state).frames.pop_front()
    }

    fn take_keyframe_request(&self) -> bool {
        let mut state = lock(&self.state);
        if self.hidden.load(Ordering::Acquire) {
            return false;
        }
        match state.chain {
            Chain::Ready => return false,
            Chain::Requested(at) if at.elapsed() < IDR_RETRY => return false,
            _ => {}
        }
        state.chain = Chain::Requested(Instant::now());
        true
    }

    fn on_keyframe_request(&self) {
        self.keyframe_requests.fetch_add(1, Ordering::Relaxed);
        let mut state = lock(&self.state);
        // PLI/FIR can race a local recovery. An unsent IDR already satisfies
        // the request; keep it and the intact chain that follows.
        if let Some(index) = state.frames.iter().rposition(|queued| queued.idr) {
            self.skipped.fetch_add(index as u64, Ordering::Relaxed);
            state.discard(index);
        } else if state.chain == Chain::Ready {
            self.invalidate(&mut state);
        }
    }

    fn invalidate(&self, state: &mut Frames) {
        let count = state.frames.len();
        self.skipped.fetch_add(count as u64, Ordering::Relaxed);
        state.discard(count);
        state.chain = Chain::NeedIdr;
    }

    fn recover(&self) {
        let mut state = lock(&self.state);
        self.invalidate(&mut state);
        drop(state);
        self.changed.notify_one();
    }

    fn change_revision(&self, state: &mut Frames, revision: u64) {
        self.invalidate(state);
        state.markers.invalidate();
        self.sent_revision.store(0, Ordering::Release);
        state.rates.revision = revision;
        state.rates.clear_measurements();
    }

    fn close(&self) {
        let mut state = lock(&self.state);
        state.closed = true;
        self.hidden.store(true, Ordering::Release);
        state.markers.invalidate();
        state.rates.clear_measurements();
        state.frames.clear();
        drop(state);
        self.changed.notify_waiters();
    }
}

/// Cumulative counts along the pipeline: screen capture and encoding (native),
/// then queueing and sending (this sender).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct VideoCounters {
    pub capture: capture::CaptureCounters,
    pub queued: u64,
    pub skipped: u64,
    /// Encoded frames skipped while waiting for a decodable reference.
    pub skipped_waiting: u64,
    /// Full send queues, including ones recovered from an IDR already queued.
    pub overflows: u64,
    /// RTCP PLI/FIR events, including duplicates.
    pub keyframe_requests: u64,
    pub sent: u64,
    pub sent_keyframes: u64,
    /// Encoded bytes accepted by WebRTC, before packetization and retransmission.
    pub sent_bytes: u64,
    pub packets: u64,
    pub repairs: u64,
    /// The receiver's declared H.264 `level_idc`, 0 until negotiated.
    pub negotiated_level: u8,
}

fn counters(state: &State, capture: &CaptureOwner, frames: &FrameQueue) -> VideoCounters {
    VideoCounters {
        capture: lock(capture)
            .as_deref()
            .map(CaptureSession::counters)
            .unwrap_or_default(),
        queued: frames.queued.load(Ordering::Relaxed),
        skipped: frames.skipped.load(Ordering::Relaxed),
        skipped_waiting: frames.skipped_waiting.load(Ordering::Relaxed),
        overflows: frames.overflows.load(Ordering::Relaxed),
        keyframe_requests: frames.keyframe_requests.load(Ordering::Relaxed),
        sent: frames.sent.load(Ordering::Relaxed),
        sent_keyframes: frames.sent_keyframes.load(Ordering::Relaxed),
        sent_bytes: frames.sent_bytes.load(Ordering::Relaxed),
        packets: frames.packets.load(Ordering::Relaxed),
        repairs: frames.repairs.load(Ordering::Relaxed),
        negotiated_level: state.negotiated_level.load(Ordering::Relaxed),
    }
}

/// Frames per second of one pipeline stage over a monotonic interval.
fn rate(previous: u64, current: u64, elapsed: Duration) -> f64 {
    let seconds = elapsed.as_secs_f64();
    if seconds <= 0.0 {
        return 0.0;
    }
    current.saturating_sub(previous) as f64 / seconds
}

/// Arrival, submission and completion can straddle a snapshot. Count each
/// stage independently: even a fresh submission can precede this window's
/// first arrival. Only the timing observations are subsets of fresh arrivals.
fn capture_sample(
    a: &capture::CaptureCounters,
    b: &capture::CaptureCounters,
    elapsed: Duration,
) -> Option<CaptureSample> {
    if elapsed.is_zero() || a.panel_hz != b.panel_hz {
        return None;
    }
    let fresh = b.screen_frames.checked_sub(a.screen_frames)?;
    let repeats = b.repeated.checked_sub(a.repeated)?;
    let submitted = b.submitted.checked_sub(a.submitted)?.checked_sub(repeats)?;
    let intervals = b.intervals.checked_sub(a.intervals)?;
    let interval_us = b.interval_us.checked_sub(a.interval_us)?;
    let callbacks = b.callback_samples.checked_sub(a.callback_samples)?;
    let callback_us = b.callback_us.checked_sub(a.callback_us)?;
    if intervals > fresh
        || callbacks > fresh
        || (intervals == 0 && interval_us != 0)
        || (callbacks == 0 && callback_us != 0)
    {
        return None;
    }
    let fps_x10 = |frames| (rate(0, frames, elapsed) * 10.).round() as u32;
    let sample = CaptureSample {
        panel_hz: (b.panel_hz != 0).then_some(u32::try_from(b.panel_hz).ok()?),
        fresh_fps_x10: fps_x10(fresh),
        submitted_fps_x10: fps_x10(submitted),
        repeat_fps_x10: fps_x10(repeats),
        interval_us: interval_us.checked_div(intervals).map(u32::try_from).transpose().ok()?,
        intervals: intervals.try_into().ok()?,
        gaps_over_25ms: b.gaps_over_25ms.checked_sub(a.gaps_over_25ms)?.try_into().ok()?,
        callback_us: callback_us.checked_div(callbacks).map(u32::try_from).transpose().ok()?,
    };
    sample.valid().then_some(sample)
}

fn validate_frame_rate(fps: u32) -> Result<()> {
    ensure!(
        (DEFAULT_FRAME_RATE..=MAX_VIDEO_FPS).contains(&fps),
        "display rate must be between 30 and 240 fps"
    );
    Ok(())
}

/// Allow a shorter delivery budget at high refresh without enlarging the
/// instantaneous UDP burst. The encoder still governs the average bitrate.
fn pacing_bps(fps: u32) -> u64 {
    BASE_PACING_BPS * u64::from(fps.max(DEFAULT_FRAME_RATE)) / 60
}

fn media_pacer(fps: u32) -> PacerInterceptor {
    PacerBuilder::new()
        .with_target_bitrate(pacing_bps(fps) as f64)
        .with_burst_bits((BURST_BYTES * 8) as f64)
        .with_queue_limit(4096)
        .build()
}

const RATE_STEPS: &[u32] = &[30, 45, 60, 75, 90, 120, 144, 165, 200, 240];
const PLAYBACK_EXPIRY: Duration = Duration::from_secs(5);
const CAPACITY_RECOVERY_WINDOWS: u8 = 6;

struct FrameRate {
    requested: u32,
    target: u32,
    stressed: Option<DisplayPace>,
    stable: u8,
    recovery_windows: u8,
    last_raise: Option<Instant>,
    playback: Option<(u32, Instant)>,
    overloaded_reports: u8,
}

impl Default for FrameRate {
    fn default() -> Self {
        Self {
            requested: DEFAULT_FRAME_RATE,
            target: DEFAULT_FRAME_RATE,
            stressed: None,
            stable: 0,
            recovery_windows: 2,
            last_raise: None,
            playback: None,
            overloaded_reports: 0,
        }
    }
}

impl FrameRate {
    fn reset(&mut self, fps: u32) {
        *self = Self {
            requested: fps,
            target: fps,
            playback: self.playback,
            ..Self::default()
        };
    }

    fn feedback(&mut self, sequence: u32, overloaded: bool, now: Instant) {
        if let Some((last, at)) = self.playback {
            if !crate::cursor::newer(sequence, last) {
                return;
            }
            if sequence != last.wrapping_add(1) || now.duration_since(at) > PLAYBACK_EXPIRY {
                self.overloaded_reports = 0;
            }
        }
        self.playback = Some((sequence, now));
        self.overloaded_reports = if overloaded {
            self.overloaded_reports.saturating_add(1)
        } else {
            0
        };
    }

    /// A moving desktop supplies many more pictures than the encoder may
    /// admit. Only count *failed capacity*, never a low update rate by itself.
    fn observe(
        &mut self,
        a: VideoCounters,
        b: VideoCounters,
        now: Instant,
        interval: Duration,
        network: Pressure,
        limit: DisplayPace,
    ) -> Option<(u32, DisplayPace)> {
        if self
            .playback
            .is_some_and(|(_, at)| now.saturating_duration_since(at) > PLAYBACK_EXPIRY)
        {
            self.overloaded_reports = 0;
        }
        let pictures = b.capture.screen_frames.saturating_sub(a.capture.screen_frames);
        let busy = b.capture.encoder_busy.saturating_sub(a.capture.encoder_busy);
        let drops = b.capture.encoder_dropped.saturating_sub(a.capture.encoder_dropped);
        let submitted = b.capture.submitted.saturating_sub(a.capture.submitted);
        let encoded = b.capture.encoded.saturating_sub(a.capture.encoded);
        let repeats = b.capture.repeated.saturating_sub(a.capture.repeated);
        let expected = (interval.as_secs_f64() * self.target as f64).round() as u64;
        let demand = pictures.min(expected);
        let fresh_encoded = encoded.saturating_sub(repeats);
        let encode_us = mean_encode_us(a, b);
        let behind = fresh_encoded * 10 < demand * 9;
        let slow = encode_us * u64::from(self.target) > 1_000_000;
        // WindowServer updates coalesced before submission are not encoder
        // failures. A slow callback needs evidence of blocked or lost work;
        // up to two accepted pictures can still be in flight across a tick.
        let pressure = busy != 0 || drops != 0 || submitted.saturating_sub(encoded) > 2;
        let encoder = drops >= 2 || (behind && (busy * 20 >= demand.max(1) || (slow && pressure)));
        if demand < 12 {
            self.stressed = None;
            self.stable = 0;
            self.overloaded_reports = 0;
            return None;
        }
        let reason = if self.overloaded_reports >= 2 {
            Some(DisplayPace::Viewer)
        } else if encoder {
            Some(DisplayPace::Encoder)
        } else if network >= Pressure::Congested {
            Some(DisplayPace::Network)
        } else {
            None
        };
        if let Some(reason) = reason {
            self.stable = 0;
            let repeated = self.stressed.replace(reason) == Some(reason);
            // Viewer reports and critical network events already require two
            // independent observations. Otherwise require two full windows.
            if !repeated && reason != DisplayPace::Viewer && network != Pressure::Critical {
                return None;
            }
            self.stressed = None;
            self.overloaded_reports = 0;
            let lower = RATE_STEPS.iter().rev().copied().find(|&fps| fps < self.target)?;
            // Do not immediately re-probe a ceiling the receiver/encoder
            // failed to sustain, or a recent failed network upshift.
            self.recovery_windows = if self
                .last_raise
                .is_some_and(|at| now.duration_since(at) < Duration::from_secs(8))
            {
                12
            } else if reason == DisplayPace::Network {
                2
            } else {
                CAPACITY_RECOVERY_WINDOWS
            };
            return Some((lower, reason));
        }
        self.stressed = None;
        let sent = b.sent.saturating_sub(a.sent);
        // Probe against admissions on a clean, fully demanded link. Local
        // counters alone cannot establish recovery from viewer overload.
        let probe = if matches!(limit, DisplayPace::Network | DisplayPace::Encoder)
            && self.target < self.requested
            && pictures >= expected
            && repeats == 0
            && busy == 0
            && b.packets > a.packets
            && b.repairs == a.repairs
            && b.keyframe_requests == a.keyframe_requests
            && b.skipped == a.skipped
            && b.overflows == a.overflows
            && encode_us * u64::from(self.requested) <= 1_000_000
        {
            demand.min(submitted)
        } else {
            demand
        };
        if network != Pressure::Clear
            || self.overloaded_reports > 0
            || probe * 4 < expected * 3
            || fresh_encoded.min(sent) * 10 < probe * 9
            || drops != 0
            || busy * 20 >= demand
        {
            // Idle repeats, a stalled transport and an encoder running at
            // capacity are not successful probes of the next rate.
            self.stable = 0;
            return None;
        }
        if probe < demand && limit == DisplayPace::Encoder {
            // Even after a measurement reset, require a full capacity probe.
            self.recovery_windows = self.recovery_windows.max(CAPACITY_RECOVERY_WINDOWS);
        }
        self.stable = self.stable.saturating_add(1);
        if self.target == self.requested || self.stable < self.recovery_windows {
            return None;
        }
        let next = RATE_STEPS
            .iter()
            .copied()
            .find(|&fps| fps > self.target)?
            .min(self.requested);
        // Two in-flight frames can sustain more than one encoded frame per
        // callback latency. Still leave headroom at the proposed cadence.
        if encode_us * u64::from(next) > 1_800_000 {
            self.stable = 0;
            return None;
        }
        self.stable = 0;
        self.last_raise = Some(now);
        self.recovery_windows = 2;
        Some((next, DisplayPace::Steady))
    }
}

fn mean_encode_us(a: VideoCounters, b: VideoCounters) -> u64 {
    b.capture
        .encode_time_us
        .saturating_sub(a.capture.encode_time_us)
        .checked_div(b.capture.encoded.saturating_sub(a.capture.encoded))
        .unwrap_or_default()
}

// A missed one-second tick is tolerable; a delayed process must not reuse
// samples from before sleep as current input-link or encoder measurements.
const MEASUREMENT_EXPIRY: Duration = Duration::from_millis(2500);

// Poll independently of the one-second cadence/reporting clock. A 500 ms
// heartbeat normally spans two or three polls. Evidence is consumed only on
// new observations, never by repeatedly reading the last measurement.
const SIGNAL_LIFETIME: Duration = Duration::from_millis(1250);
const CUT_INTERVAL: Duration = Duration::from_millis(800);

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Pressure {
    #[default]
    Clear,
    Hold,
    Congested,
    Critical,
}

#[derive(Clone, Copy)]
struct NetworkSample {
    at: Instant,
    pictures: u64,
    fps: u64,
    encoder_bps: u64,
    sent: u64,
    packets: u64,
    repairs: u64,
    requests: u64,
    overflows: u64,
    backlog: usize,
}

impl NetworkSample {
    fn new(at: Instant, capture: capture::CaptureCounters, queue: &FrameQueue, frames: &Frames) -> Self {
        Self {
            at,
            pictures: capture.screen_frames,
            fps: capture.target_fps,
            encoder_bps: capture.target_bps,
            sent: queue.sent.load(Ordering::Relaxed),
            packets: queue.packets.load(Ordering::Relaxed),
            repairs: queue.repairs.load(Ordering::Relaxed),
            requests: queue.keyframe_requests.load(Ordering::Relaxed),
            overflows: queue.overflows.load(Ordering::Relaxed),
            backlog: frames.frames.len() + frames.markers.pending.len(),
        }
    }
}

fn is_repair_burst(packets: u64, repairs: u64) -> bool {
    repairs >= 5 && repairs * 100 >= packets
}

/// Transport pacing, not encoder quality. Each step removes an eighth of
/// the normal peak. Don't turn a temporarily high VT rate into pacer backlog.
#[derive(Default)]
struct BurstPacing {
    steps: u8,
    clean_since: Option<Instant>,
    // First RTP of the preceding eligible delta: time, wire packets, repairs.
    last_large: Option<(Instant, u64, u64)>,
}

impl BurstPacing {
    fn peak(&self, base: u64, encoder_bps: u64) -> u64 {
        let reduced = base - base * u64::from(self.steps) / 8;
        reduced.max(encoder_bps.saturating_mul(2)).min(base)
    }

    // Even at 96 Mbit/s an empty 24 KiB bucket fills in ~2 ms. Reducing
    // refill alone still releases the whole prefix together every 16 ms.
    fn opening_trim_bits(&mut self, large: Option<(Instant, u64, u64)>, fps: u32, peak: u64) -> u64 {
        let previous = std::mem::replace(&mut self.last_large, large);
        let (Some((then, sent, repaired)), Some((now, packets, repairs))) = (previous, large) else {
            return 0;
        };
        let base = pacing_bps(fps);
        let mut reduction = base - peak;
        // Give repairs room on the very next delta, before the 200 ms
        // poll. Only the poll scores congestion, changes rates or recovers.
        if is_repair_burst(packets.saturating_sub(sent), repairs.saturating_sub(repaired)) {
            reduction = reduction.max(base / 8);
        }
        // Tolerate one missed update, but never carry a run across idle.
        if reduction == 0 || now.saturating_duration_since(then) > Duration::from_secs(2) / fps {
            return 0;
        }
        // Mirror the live reduction, scaling down the trim below 60 fps.
        // At most 6 KiB / 96 Mbit/s = 512 us of extra token time, less
        // for a single step, a higher rate or a partly depleted bucket.
        (BURST_BYTES * 8) as u64 * reduction / base.max(BASE_PACING_BPS)
    }

    fn observe(&mut self, now: Instant, pressure: u8, clean: bool) {
        if pressure != 0 {
            self.steps = self.steps.max(pressure);
            self.clean_since = None;
        } else if self.steps != 0 && clean {
            // Two independent good observations per step. Don't count
            // adjacent owner ticks as a pair of healthy heartbeats.
            let since = self.clean_since.get_or_insert(now);
            let span = now.saturating_duration_since(*since);
            if span > SIGNAL_LIFETIME {
                *since = now;
            } else if span >= Duration::from_millis(400) {
                self.steps -= 1;
                self.clean_since = None;
            }
        }
    }
}

struct VideoBudget {
    percent: u32,
    burst: BurstPacing,
    previous: Option<NetworkSample>,
    rtt: Option<(Instant, u32)>,
    loss: Option<(Instant, f64)>,
    media: Option<Instant>,
    single_packet_since: Option<Instant>,
    last_cut: Option<Instant>,
    period: Pressure,
}

impl Default for VideoBudget {
    fn default() -> Self {
        Self {
            percent: 100,
            burst: BurstPacing::default(),
            previous: None,
            rtt: None,
            loss: None,
            media: None,
            single_packet_since: None,
            last_cut: None,
            period: Pressure::Clear,
        }
    }
}

impl VideoBudget {
    fn reset(&mut self) {
        *self = Self {
            percent: self.percent,
            ..Default::default()
        };
    }

    // The native receiver can replace pictures even without an RTP repair or
    // sender backlog. Require a moving, behind-target viewer whose first-to-last
    // packet time dominates an over-budget frame. GPU pressure is separate.
    fn delivery_behind(viewer: &ViewerSample, target: u32) -> bool {
        let (Some(delivery), Some(total)) = (viewer.delivery, viewer.receive_to_present_us) else {
            return false;
        };
        // Match the cadence monitor's 12 fps activity floor and 90% threshold.
        !viewer.overloaded
            && (120..target * 9).contains(&viewer.presented_fps_x10)
            && delivery.superseded >= 2
            && u64::from(total) * u64::from(target) >= 1_000_000
            && delivery.receive_us.is_some_and(|receive| receive > total / 2)
    }

    fn observe(
        &mut self,
        b: NetworkSample,
        target: u32,
        rtt_ms: Option<u32>,
        loss_pct: Option<f64>,
        viewer: Option<&ViewerSample>,
    ) -> Option<u32> {
        let a = self.previous.replace(b)?;
        let now = b.at;
        let elapsed = now.saturating_duration_since(a.at);
        let min_frames = (12. * elapsed.as_secs_f64()).ceil().max(3.) as u64;
        if elapsed.is_zero()
            || elapsed > SIGNAL_LIFETIME
            || a.fps != b.fps
            || b.fps != u64::from(target)
            || b.sent < a.sent
            || b.packets < a.packets
            || b.repairs < a.repairs
            || b.requests < a.requests
            || b.overflows < a.overflows
            || b.pictures.saturating_sub(a.pictures) < min_frames
        {
            self.reset();
            self.previous = Some(b);
            self.period = Pressure::Hold;
            return None;
        }

        // 5–12 ms is normal on the measured LAN. A lone moderate outlier
        // pauses recovery; a growing 26→63 queue or an extreme stall cuts now.
        let recent = |at| now.saturating_duration_since(at) <= SIGNAL_LIFETIME;
        let prior_rtt = self.rtt.filter(|(at, _)| recent(*at)).map(|(_, ms)| ms);
        let prior_loss = self.loss.filter(|(at, _)| recent(*at)).map(|(_, pct)| pct);
        let loss = loss_pct.filter(|pct| (0.0..=100.0).contains(pct));
        if let Some(ms) = rtt_ms {
            self.rtt = Some((now, ms));
        }
        if let Some(pct) = loss {
            self.loss = Some((now, pct));
        }
        let delay = rtt_ms.is_some_and(|ms| ms >= 25);
        let losing = loss.is_some_and(|pct| pct >= 2.);
        let extreme = rtt_ms.is_some_and(|ms| ms >= 250) || loss.is_some_and(|pct| pct >= 10.);
        let repeated_extreme = (rtt_ms.is_some_and(|ms| ms >= 250) && prior_rtt.is_some_and(|ms| ms >= 250))
            || (loss.is_some_and(|pct| pct >= 10.) && prior_loss.is_some_and(|pct| pct >= 10.));

        // Driver backlog and the pre-write queue are sampled off the capture
        // path. A lone PLI (including duplicate FIRs), repair or IDR burst
        // cannot throttle a healthy stream.
        let packets = b.packets - a.packets;
        let repairs = b.repairs - a.repairs;
        let overflows = b.overflows - a.overflows;
        let queueing = b.backlog >= 2;
        let repair_burst = is_repair_burst(packets, repairs);
        let media = queueing || overflows > 0 || b.requests > a.requests || repair_burst;
        let repeated_media = media && self.media.is_some_and(recent);
        if media {
            self.media = Some(now);
        }
        // A fresh slow Pong plus an independent slow delivery window can
        // advance the first soft bitrate cut only. Never lower cadence or
        // compound cuts just because a playback report arrived.
        let delivery_behind = viewer.is_some_and(|v| Self::delivery_behind(v, target));
        let slow_delivery = self.percent == 100 && rtt_ms.is_some_and(|ms| ms >= 40) && delivery_behind;
        let confirmed = extreme
            || slow_delivery
            || overflows >= 2
            || (queueing && b.backlog > a.backlog && a.backlog > 0)
            || repeated_media
            || (rtt_ms.is_some_and(|ms| ms >= 40) && prior_rtt.is_some_and(|ms| ms >= 25))
            || (losing && prior_loss.is_some_and(|pct| pct >= 2.))
            || (delay && losing)
            || (media && (delay || losing));

        // One delayed Pong, disjoint loss interval or cluster of wire repairs
        // smooths the next delta without itself changing quality or cadence.
        // Queue pressure alone needs faster draining, not slower pacing.
        let burst_pressure = if delay || losing || repair_burst {
            1 + u8::from(confirmed)
        } else {
            0
        };
        let link_recent = prior_rtt.is_some() || prior_loss.is_some();
        // Empty polls between heartbeats don't count as clean link samples.
        // In the absence of link measurements use disjoint, progressing
        // wire intervals; neither a stalled output nor repairs count.
        let clean_wire = !media && repairs == 0 && packets > 0;
        if !clean_wire {
            self.burst.clean_since = None;
        }
        let clean = clean_wire
            && (rtt_ms.is_some() || loss.is_some() || !link_recent)
            && !self.rtt.is_some_and(|(at, ms)| recent(at) && ms >= 25)
            && !self.loss.is_some_and(|(at, pct)| recent(at) && pct >= 2.);
        self.burst.observe(now, burst_pressure, clean);

        // A Pong measures the input link, not the video socket. When each
        // picture already fits one RTP packet, lowering bitrate again won't
        // reduce the number of datagrams. Require sustained wire progress
        // across poll boundaries, never just an empty queue or a quiet screen.
        let light = clean_wire
            && packets >= min_frames
            && packets == b.sent - a.sent
            && a.backlog == 0
            && b.backlog == 0
            && loss.unwrap_or_default() == 0.
            && !delivery_behind
            && viewer.is_none_or(|v| !v.overloaded);
        if light {
            self.single_packet_since.get_or_insert(a.at);
        } else {
            self.single_packet_since = None;
        }
        let rtt_only = delay
            && !repeated_extreme
            && !self.media.is_some_and(recent)
            && prior_loss.unwrap_or_default() == 0.
            && self
                .single_packet_since
                .is_some_and(|at| now.duration_since(at) >= Duration::from_millis(400));

        // Keep the first quality cut, emergency cuts and peak smoothing.
        // Repeated extreme RTTs or any actual media pressure still qualify.
        if !confirmed || (rtt_only && self.percent < 100 && !extreme) {
            if delay || losing || media {
                self.period = self.period.max(Pressure::Hold);
            }
            return None;
        }

        // Spare cadence until compression has already been reduced. A second
        // extreme sample may skip the ordinary two-second persistence test.
        self.period = self.period.max(if self.percent == 100 || rtt_only {
            Pressure::Hold
        } else if repeated_extreme {
            Pressure::Critical
        } else {
            Pressure::Congested
        });
        let hard = extreme || overflows >= 2;
        if self.last_cut.is_some_and(|at| now.duration_since(at) < CUT_INTERVAL) && (!hard || self.percent <= 64) {
            return None;
        }
        let next = (self.percent * if hard { 64 } else { 80 } / 100).max(50);
        if next == self.percent {
            return None;
        }
        self.last_cut = Some(now);
        Some(next)
    }

    fn take_pressure(&mut self, now: Instant) -> Pressure {
        let pressure = std::mem::take(&mut self.period);
        // Silence between Pongs cannot clear a bad sample. RTC-only senders
        // still adapt without requiring an optional control-link measurement.
        let recent = |at| now.saturating_duration_since(at) <= SIGNAL_LIFETIME;
        let delayed = self.rtt.is_some_and(|(at, ms)| recent(at) && ms >= 25);
        let losing = self.loss.is_some_and(|(at, pct)| recent(at) && pct >= 2.);
        if pressure >= Pressure::Congested && !delayed && !losing && !self.media.is_some_and(recent) {
            // The bitrate cut already happened. Do not enqueue a late FPS
            // reduction for a burst superseded by a clean Pong.
            return Pressure::Hold;
        }
        if delayed
            || losing
            || self.rtt.is_some_and(|(at, _)| !recent(at))
            || (self.rtt.is_none() && self.loss.is_some_and(|(_, pct)| pct >= 2.))
        {
            pressure.max(Pressure::Hold)
        } else {
            pressure
        }
    }
}

#[derive(Default)]
struct RateMonitor {
    revision: u64,
    min_peak_bps: Option<u64>,
    recent: Option<(Instant, VideoCounters)>,
    sample: Option<(Instant, EncoderSample)>,
    cadence: FrameRate,
    budget: VideoBudget,
    limit: DisplayPace,
    quiet: u8,
    idle: bool,
}

impl RateMonitor {
    fn clear_measurements(&mut self) {
        self.recent = None;
        self.min_peak_bps = None;
        self.sample = None;
        self.idle = false;
        self.quiet = 0;
        self.cadence = FrameRate {
            requested: self.cadence.requested,
            target: self.cadence.target,
            playback: self.cadence.playback,
            ..Default::default()
        };
        self.budget.reset();
    }

    fn sample(&self, now: Instant) -> Option<EncoderSample> {
        self.sample
            .filter(|(at, _)| now.duration_since(*at) <= MEASUREMENT_EXPIRY)
            .map(|(_, sample)| sample)
    }

    fn picture_peak(&mut self, now: Instant, drain: bool) -> u64 {
        let base = pacing_bps(self.cadence.target);
        let peak = match &self.budget.previous {
            Some(last)
                if !drain
                    && self.budget.burst.steps != 0
                    && now.saturating_duration_since(last.at) <= SIGNAL_LIFETIME =>
            {
                self.budget.burst.peak(base, last.encoder_bps)
            }
            _ => base,
        };
        self.min_peak_bps = Some(self.min_peak_bps.unwrap_or(peak).min(peak));
        peak
    }

    fn reason(&self, min_peak_bps: Option<u64>) -> DisplayPace {
        if self.idle {
            DisplayPace::Idle
        } else if self.limit != DisplayPace::Steady {
            self.limit
        } else if self.budget.percent < 100 || min_peak_bps.is_some_and(|peak| peak < pacing_bps(self.cadence.target)) {
            DisplayPace::Network
        } else {
            DisplayPace::Steady
        }
    }

    fn set_ceiling(&mut self, fps: u32, schedule: impl FnOnce(u32) -> Result<()>) -> Result<()> {
        if self.cadence.target != fps {
            schedule(fps)?;
        }
        self.cadence.reset(fps);
        self.limit = DisplayPace::Steady;
        self.clear_measurements();
        Ok(())
    }

    // Idle is a measurement, not a mode change. Native capture already
    // throttles static repeats. Keep the negotiated clock for the very first
    // motion after a pause, without reconfiguring ScreenCaptureKit or VT.
    fn observe_idle(&mut self, a: VideoCounters, b: VideoCounters) {
        if b.capture.screen_frames.saturating_sub(a.capture.screen_frames) <= 1
            && b.capture.repeated > a.capture.repeated
        {
            self.quiet = self.quiet.saturating_add(1);
        } else {
            self.quiet = 0;
        }
        if self.quiet >= 2 {
            self.idle = true;
        } else if b.capture.screen_frames > a.capture.screen_frames {
            self.idle = false;
        }
    }

    fn measure(
        &mut self,
        now: Instant,
        b: VideoCounters,
    ) -> Option<(VideoCounters, Duration, CaptureSample, Option<u64>)> {
        let min_peak_bps = self.min_peak_bps.take();
        let (at, a) = self.recent.replace((now, b))?;
        let elapsed = now.duration_since(at);
        let Some(capture) = capture_sample(&a.capture, &b.capture, elapsed).filter(|_| {
            elapsed <= MEASUREMENT_EXPIRY
                && b.sent >= a.sent
                && b.sent_bytes >= a.sent_bytes
                && b.capture.encoded >= a.capture.encoded
                && b.capture.encode_time_us >= a.capture.encode_time_us
                && b.capture.encoder_busy >= a.capture.encoder_busy
                && b.capture.encoder_dropped >= a.capture.encoder_dropped
        }) else {
            self.clear_measurements();
            self.recent = Some((now, b));
            return None;
        };
        if b.capture.target_fps != a.capture.target_fps || b.capture.target_fps != u64::from(self.cadence.target) {
            // Do not publish or score a mixed window. Preserve the hold-off
            // chosen by the controller while the native retune takes effect.
            self.sample = None;
            self.quiet = 0;
            self.idle = false;
            self.cadence.stressed = None;
            self.cadence.stable = 0;
            self.cadence.overloaded_reports = 0;
            self.budget.take_pressure(now);
            return None;
        }
        self.observe_idle(a, b);
        self.sample = None;
        if b.sent > a.sent {
            let sample = EncoderSample {
                revision: self.revision,
                sent_fps_x10: (rate(a.sent, b.sent, elapsed) * 10.).round() as u32,
                target_fps: self.cadence.target,
                encode_us: (b.capture.encoded > a.capture.encoded).then(|| mean_encode_us(a, b) as u32),
                bitrate_kbps: (rate(a.sent_bytes, b.sent_bytes, elapsed) * 8. / 1000.).round() as u32,
                reason: self.reason(min_peak_bps),
                capture: Some(capture),
            };
            self.sample = sample.valid().then_some((now, sample));
        }
        Some((a, elapsed, capture, min_peak_bps))
    }

    fn set_budget(&mut self, percent: u32, schedule: impl FnOnce(u32) -> Result<()>) {
        if let Err(error) = schedule(percent) {
            tracing::warn!(%error, percent, "could not schedule display bitrate change");
            return;
        }
        self.budget.percent = percent;
        tracing::info!(percent, "adjusting display bitrate");
    }

    fn poll_network(
        &mut self,
        sample: NetworkSample,
        rtt_ms: Option<u32>,
        loss_pct: Option<f64>,
        viewer: Option<&ViewerSample>,
        schedule: impl FnOnce(u32) -> Result<()>,
    ) {
        let viewer = viewer.filter(|v| v.revision == self.revision);
        if let Some(percent) = self
            .budget
            .observe(sample, self.cadence.target, rtt_ms, loss_pct, viewer)
        {
            self.set_budget(percent, schedule);
        }
    }

    fn adjust(
        &mut self,
        a: VideoCounters,
        b: VideoCounters,
        now: Instant,
        elapsed: Duration,
    ) -> Option<(u32, DisplayPace)> {
        let pressure = self.budget.take_pressure(now);
        self.cadence.observe(a, b, now, elapsed, pressure, self.limit)
    }

    fn restore_quality(&mut self, schedule: impl FnOnce(u32) -> Result<()>) {
        // First recover the display clock, then probe the bitrate in small
        // increments. Never raise both in one interval.
        if self.budget.percent < 100 && self.cadence.target == self.cadence.requested && self.cadence.stable >= 3 {
            self.cadence.stable = 0;
            self.set_budget((self.budget.percent + 10).min(100), schedule);
        }
    }

    fn set_cadence(&mut self, next: u32, why: DisplayPace, schedule: impl FnOnce(u32) -> Result<()>) {
        if let Err(error) = schedule(next) {
            tracing::warn!(%error, next, "could not schedule display rate change");
            return;
        }
        self.sample = None;
        self.cadence.target = next;
        self.budget.reset();
        self.min_peak_bps = None;
        if next == self.cadence.requested || why != DisplayPace::Steady {
            self.limit = why;
        }
    }
}

/// Keep the ten-second summary. During motion expose individual seconds so
/// a burst of stalls is not hidden by an unrelated period of inactivity.
async fn report_rates(state: Arc<State>, capture: CaptureOwner, frames: Arc<FrameQueue>) {
    let mut previous = (Instant::now(), counters(&state, &capture, &frames));
    loop {
        tokio::select! {
            _ = state.closed() => return,
            _ = tokio::time::sleep(FEEDBACK_WINDOW) => {}
        }
        let (current, last, interval, sample, requested_fps, target_fps, reason, min_peak_bps) = {
            let mut queue = lock(&frames.state);
            let revision = frames.sent_revision.load(Ordering::Acquire);
            if queue.closed
                || state.closed.load(Ordering::Acquire)
                || frames.hidden.load(Ordering::Acquire)
                || revision == 0
                || revision != queue.rates.revision
            {
                continue;
            }
            let current = (Instant::now(), counters(&state, &capture, &frames));
            // Standalone senders have no input-link poller. Use the same
            // advancing cursor for RTC counters; never score a repair twice.
            if queue
                .rates
                .budget
                .previous
                .is_none_or(|s| current.0.duration_since(s.at) >= FEEDBACK_WINDOW)
                && let Some(session) = lock(&capture).as_ref()
            {
                let sample = NetworkSample::new(current.0, current.1.capture, &frames, &queue);
                queue
                    .rates
                    .poll_network(sample, None, None, None, |percent| session.set_bitrate_percent(percent));
            }
            let rates = &mut queue.rates;
            let Some((last, interval, sample, min_peak_bps)) = rates.measure(current.0, current.1) else {
                previous = current;
                continue;
            };
            let target_fps = rates.cadence.target;
            let reason = rates.reason(min_peak_bps);
            if let Some(session) = lock(&capture).as_ref() {
                if let Some((next, why)) = rates.adjust(last, current.1, current.0, interval) {
                    rates.set_cadence(next, why, |fps| session.set_frame_rate(fps));
                } else {
                    rates.restore_quality(|percent| session.set_bitrate_percent(percent));
                }
            }
            (
                current,
                last,
                interval,
                sample,
                rates.cadence.requested,
                target_fps,
                reason,
                min_peak_bps,
            )
        };
        let b = current.1;
        let (width, height) = *lock(&state.size);
        let requests = b.keyframe_requests.saturating_sub(last.keyframe_requests);
        let repairs = b.repairs.saturating_sub(last.repairs);
        if requested_fps > DEFAULT_FRAME_RATE
            || b.capture.screen_frames.saturating_sub(last.capture.screen_frames) >= 25
            || requests > 0
            || repairs > 0
        {
            tracing::info!(
                window_ms = interval.as_millis() as u64,
                requested_fps,
                target_fps,
                ?reason,
                min_peak_bps,
                panel_hz = sample.panel_hz,
                screen_fps = f64::from(sample.fresh_fps_x10) / 10.,
                submitted_fps = f64::from(sample.submitted_fps_x10) / 10.,
                repeat_fps = f64::from(sample.repeat_fps_x10) / 10.,
                interval_us = sample.interval_us,
                intervals = sample.intervals,
                gaps_over_25ms = sample.gaps_over_25ms,
                callback_us = sample.callback_us,
                mean_encode_us = (b.capture.encoded > last.capture.encoded).then(|| mean_encode_us(last, b)),
                encoder_busy = b.capture.encoder_busy.saturating_sub(last.capture.encoder_busy),
                encoder_dropped = b.capture.encoder_dropped.saturating_sub(last.capture.encoder_dropped),
                queue_overflows = b.overflows.saturating_sub(last.overflows),
                encoded_fps = %format_args!("{:.1}", rate(last.capture.encoded, b.capture.encoded, interval)),
                sent_fps = %format_args!("{:.1}", rate(last.sent, b.sent, interval)),
                idle_repeats = b.capture.repeated.saturating_sub(last.capture.repeated),
                skipped = b.skipped.saturating_sub(last.skipped),
                target_bps = b.capture.target_bps,
                packets = b.packets.saturating_sub(last.packets),
                repairs, requests, "window video motion"
            );
        }
        let elapsed = current.0.duration_since(previous.0);
        if elapsed < RATE_WINDOW {
            continue;
        }
        let a = previous.1;
        previous = current;
        // Weight timing by the number of actual observations, not by the
        // number of one-second windows that happened to contain motion.
        let Some(sample) = capture_sample(&a.capture, &b.capture, elapsed) else {
            continue;
        };
        tracing::info!(
            window_ms = elapsed.as_millis() as u64,
            width,
            height,
            requested_fps,
            target_fps,
            panel_hz = sample.panel_hz,
            screen_fps = f64::from(sample.fresh_fps_x10) / 10.,
            submitted_fps = f64::from(sample.submitted_fps_x10) / 10.,
            repeat_fps = f64::from(sample.repeat_fps_x10) / 10.,
            interval_us = sample.interval_us,
            intervals = sample.intervals,
            gaps_over_25ms = sample.gaps_over_25ms,
            callback_us = sample.callback_us,
            mean_encode_us = (b.capture.encoded > a.capture.encoded).then(|| mean_encode_us(a, b)),
            encoded_fps = %format_args!("{:.1}", rate(a.capture.encoded, b.capture.encoded, elapsed)),
            sent_fps = %format_args!("{:.1}", rate(a.sent, b.sent, elapsed)),
            target_bps = b.capture.target_bps,
            packets = b.packets.saturating_sub(a.packets),
            repairs = b.repairs.saturating_sub(a.repairs),
            sent_mbit_per_s = %format_args!("{:.2}", rate(a.sent_bytes, b.sent_bytes, elapsed) * 8.0 / 1e6),
            skipped = b.skipped.saturating_sub(a.skipped),
            skipped_waiting = b.skipped_waiting.saturating_sub(a.skipped_waiting),
            queue_overflows = b.overflows.saturating_sub(a.overflows),
            keyframe_requests = b.keyframe_requests.saturating_sub(a.keyframe_requests),
            sent_keyframes = b.sent_keyframes.saturating_sub(a.sent_keyframes),
            encoder_dropped = b.capture.encoder_dropped.saturating_sub(a.capture.encoder_dropped),
            encoder_busy = b.capture.encoder_busy.saturating_sub(a.capture.encoder_busy),
            sps_level = %level_text(b.capture.sps_level),
            required_level = %level_text(h264_level_for(width, height, target_fps).into()),
            negotiated_level = %level_text(b.negotiated_level.into()),
            "window video rate"
        );
    }
}

/// A parameter-set-only access unit can produce no RTP and would steal
/// the next picture's marker. Stop at the first constrained-baseline slice.
fn picture_is_idr(data: &[u8]) -> Option<bool> {
    data.windows(4).find_map(|window| {
        if window[..3] != [0, 0, 1] {
            return None;
        }
        match window[3] & 0x1f {
            1 => Some(false),
            5 => Some(true),
            _ => None,
        }
    })
}

fn is_keyframe_request(packet: &dyn rtc::rtcp::Packet) -> bool {
    packet.as_any().is::<PictureLossIndication>() || packet.as_any().is::<FullIntraRequest>()
}

/// The final interceptor lets PLI/FIR reach the encoder after the built-in
/// interceptors have consumed statistics, NACK and transport feedback.
struct MediaObserver {
    read: VecDeque<TaggedPacket>,
    pacer: PacerInterceptor,
    ssrc: u32,
    last_timestamp: Option<u32>,
    discard_picture: bool,
    last_geometry: Option<WindowGeometry>,
    frames: Arc<FrameQueue>,
    on_geometry: GeometryCallback,
    state: Arc<State>,
    /// The negotiated playout-delay extension ID, 0 while there is none.
    playout_delay_id: Arc<AtomicU8>,
}

impl Protocol<TaggedPacket, TaggedPacket, ()> for MediaObserver {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = rtc::shared::error::Error;
    type Time = Instant;

    fn handle_read(&mut self, mut packet: TaggedPacket) -> std::result::Result<(), Self::Error> {
        if let Packet::Rtcp(packets) = &mut packet.message.packet {
            packets.retain(|packet| is_keyframe_request(packet.as_ref()));
            if packets.is_empty() {
                return Ok(());
            }
            packet.message.add(Attribute::DeliverToApplication);
        }
        self.read.push_back(packet);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read.pop_front()
    }

    fn handle_write(&mut self, mut packet: TaggedPacket) -> std::result::Result<(), Self::Error> {
        let retransmission = packet.message.has(&Attribute::Retransmission);
        let playout_delay_id = self.playout_delay_id.load(Ordering::Acquire);
        if playout_delay_id != 0
            && !retransmission
            && let Packet::Rtp(rtp) = &mut packet.message.packet
            && rtp.header.ssrc == self.ssrc
        {
            rtp.header
                .set_extension(playout_delay_id, PLAYOUT_DELAY_NONE.as_slice().into())?;
        }
        if let Packet::Rtp(rtp) = &packet.message.packet
            && rtp.header.ssrc == self.ssrc
            && !retransmission
        {
            let timestamp = rtp.header.timestamp;
            if self.last_timestamp != Some(timestamp) {
                self.last_timestamp = Some(timestamp);
                let observed = self.frames.begin_picture(timestamp, packet.now, &mut self.pacer);
                let Ok(geometry) = observed else {
                    self.discard_picture = true;
                    self.state.fail("window video frame lost its presentation metadata");
                    return Ok(());
                };
                self.discard_picture = geometry.is_none();
                if let Some(geometry) = geometry
                    && self.last_geometry != Some(geometry)
                {
                    self.last_geometry = Some(geometry);
                    let mut anchored = geometry;
                    anchored.rtp_timestamp = Some(timestamp);
                    (self.on_geometry)(anchored);
                }
            }
            if self.discard_picture {
                return Ok(());
            }
            // An affordable original is ready on this very write. The RTC
            // driver rate-limits successive immediate timeouts, which can
            // otherwise park a small picture behind an extra timer turn.
            // Drain the same FIFO at the packet's actual enqueue instant;
            // a depleted bucket keeps its normal wakeup and burst cap.
            let now = packet.now;
            self.pacer.handle_write(packet)?;
            return self.pacer.handle_timeout(now);
        }
        self.pacer.handle_write(packet)
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.pacer.poll_write()
    }

    fn handle_timeout(&mut self, now: Instant) -> std::result::Result<(), Self::Error> {
        self.pacer.handle_timeout(now)
    }

    fn poll_timeout(&mut self) -> Option<Instant> {
        self.pacer.poll_timeout()
    }
}

impl Interceptor for MediaObserver {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PicturePacing {
    Drain,
    Delta,
    LargeDelta,
}

/// One marker is enqueued before each complete access unit. The last outbound
/// application-side interceptor observes its actual timestamp after packetizing;
/// retransmissions originate farther toward the wire and cannot consume markers.
struct FrameMarker {
    geometry: WindowGeometry,
    pacing: PicturePacing,
    generation: u64,
    encoded_at: Instant,
    captured_us: Option<u32>,
    rtp_timestamp: Option<u32>,
    submitted: bool,
}

const MARKER_LIMIT: usize = 16;
// The owner normally polls once per second. Allow one missed tick at peak rate.
const CAPTURE_HISTORY: usize = MAX_VIDEO_FPS as usize * 2;

struct FrameMarkers {
    generation: u64,
    pending: VecDeque<FrameMarker>,
    ready: VecDeque<(Instant, CapturedPoint)>,
}

impl Default for FrameMarkers {
    fn default() -> Self {
        Self {
            generation: 0,
            pending: VecDeque::with_capacity(MARKER_LIMIT),
            ready: VecDeque::with_capacity(CAPTURE_HISTORY),
        }
    }
}

impl FrameMarkers {
    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.ready.clear();
        // Old writes may still reach the interceptor. Consume those markers
        // in place rather than attributing their packets to a new picture.
    }

    fn push(&mut self, queued: &QueuedFrame) -> Result<bool> {
        if queued.generation != self.generation {
            return Ok(false);
        }
        ensure!(
            self.pending.len() < MARKER_LIMIT,
            "window video presentation metadata fell behind"
        );
        self.pending.push_back(FrameMarker {
            geometry: queued.frame.geometry,
            pacing: if queued.idr || queued.frame.captured_us.is_none() || queued.frame.data.len() > MAX_SMOOTH_BYTES {
                PicturePacing::Drain
            } else if queued.frame.data.len() > BURST_BYTES {
                PicturePacing::LargeDelta
            } else {
                PicturePacing::Delta
            },
            generation: queued.generation,
            encoded_at: queued.frame.timestamp,
            captured_us: queued.frame.captured_us,
            rtp_timestamp: None,
            submitted: false,
        });
        Ok(true)
    }

    // The writer submits one whole sample at a time. Its last packet can
    // enter the driver before or after the driver observes the first one.
    fn submitted(&mut self) {
        self.pending
            .back_mut()
            .expect("a sample has a pending marker until submitted")
            .submitted = true;
        self.complete();
    }

    fn observe(&mut self, timestamp: u32) -> Result<Option<WindowGeometry>> {
        let marker = self.pending.front_mut().context("missing RTP marker")?;
        marker.rtp_timestamp = Some(timestamp);
        let geometry = (marker.generation == self.generation).then_some(marker.geometry);
        self.complete();
        Ok(geometry)
    }

    fn complete(&mut self) {
        let Some(marker) = self.pending.front() else { return };
        let Some(rtp_timestamp) = marker.rtp_timestamp else {
            return;
        };
        if !marker.submitted {
            return;
        }
        if marker.generation == self.generation
            && let Some(captured_us) = marker.captured_us
        {
            if self.ready.len() == CAPTURE_HISTORY {
                self.ready.pop_front();
            }
            self.ready.push_back((
                marker.encoded_at,
                CapturedPoint {
                    revision: marker.geometry.revision,
                    rtp_timestamp,
                    captured_us,
                },
            ));
        }
        self.pending.pop_front();
    }

    fn drain(&mut self, now: Instant, out: &mut Vec<CapturedPoint>) {
        out.extend(
            self.ready
                .drain(..)
                .filter_map(|(at, point)| (now.saturating_duration_since(at) <= MEASUREMENT_EXPIRY).then_some(point)),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_h264_level_covers_size_and_60_fps() {
        assert_eq!(h264_level_for(1280, 720, 30), 31);
        assert_eq!(h264_level_for(1280, 720, 60), 32);
        assert_eq!(h264_level_for(1600, 900, 60), 42);
        assert_eq!(h264_level_for(1920, 1080, 60), 42);
        assert_eq!(h264_level_for(2560, 1438, 60), 51);
        assert_eq!(h264_level_for(2560, 1440, 60), 51);
        assert_eq!(h264_level_for(2560, 1440, 144), 52);
        assert_eq!(h264_level_for(2560, 1440, 145), 0);
        assert_eq!(h264_level_for(1920, 1080, 240), 52);
        assert_eq!(h264_level_for(3840, 2160, 60), 52);
        assert_eq!(h264_level_for(4096, 2024, 60), 52);
        assert_eq!(h264_level_for(2024, 4096, 60), 52);
        assert_eq!(h264_level_for(7680, 4320, 60), 0);
        assert_eq!((level_text(42), level_text(0)), ("4.2".to_string(), "-".to_string()));
    }

    fn motion(pictures: u64, encoded: u64, busy: u64) -> VideoCounters {
        VideoCounters {
            capture: capture::CaptureCounters {
                screen_frames: pictures,
                submitted: encoded,
                encoded,
                encoder_busy: busy,
                // Two pipelined frames can sustain 120 fps even at 9 ms.
                encode_time_us: encoded * 9_000,
                ..Default::default()
            },
            packets: 2_000,
            sent: encoded,
            ..Default::default()
        }
    }

    #[test]
    fn high_rate_pressure_requires_real_demand_and_persistent_loss() {
        let mut control = FrameRate::default();
        let now = Instant::now();
        let sample = |state: &mut FrameRate, current| {
            state.observe(
                VideoCounters::default(),
                current,
                now,
                FEEDBACK_WINDOW,
                Pressure::Clear,
                DisplayPace::Encoder,
            )
        };
        assert_eq!(pacing_bps(60), BASE_PACING_BPS);
        assert_eq!(pacing_bps(120), BASE_PACING_BPS * 2);
        assert_eq!(pacing_bps(240), BASE_PACING_BPS * 4);
        assert_eq!(pacing_bps(30), BASE_PACING_BPS / 2);
        for _ in 0..12 {
            assert_eq!(sample(&mut control, motion(30, 12, 15)), None);
        }
        control.reset(60);
        let busy = motion(60, 24, 30);
        assert_eq!(sample(&mut control, busy), None);
        assert_eq!(sample(&mut control, busy), Some((45, DisplayPace::Encoder)));
        control.target = 45;
        assert_eq!(sample(&mut control, busy), None);
        assert_eq!(sample(&mut control, busy), Some((30, DisplayPace::Encoder)));
        control.target = 30;
        assert_eq!(sample(&mut control, busy), None);
        assert_eq!(sample(&mut control, busy), None);
        control.reset(120);
        for _ in 0..12 {
            assert_eq!(sample(&mut control, motion(120, 120, 0)), None);
            assert_eq!(sample(&mut control, motion(25, 25, 0)), None);
        }
        let slow = motion(120, 82, 34);
        assert_eq!(sample(&mut control, slow), None);
        assert_eq!(sample(&mut control, motion(120, 120, 0)), None);
        assert_eq!(sample(&mut control, slow), None);
        assert_eq!(sample(&mut control, slow), Some((90, DisplayPace::Encoder)));
        control.target = 90;
        for _ in 0..12 {
            assert_eq!(sample(&mut control, motion(1, 4, 0)), None);
            assert_eq!(sample(&mut control, motion(8, 8, 0)), None);
            assert_eq!(sample(&mut control, motion(90, 90, 10)), None);
        }
        for _ in 0..5 {
            assert_eq!(sample(&mut control, motion(90, 90, 0)), None);
        }
        assert_eq!(
            sample(&mut control, motion(90, 90, 0)),
            Some((120, DisplayPace::Steady))
        );
        control.target = 120;
        assert_eq!(sample(&mut control, slow), None);
        assert_eq!(sample(&mut control, slow), Some((90, DisplayPace::Encoder)));
        control.target = 90;
        for _ in 0..11 {
            assert_eq!(sample(&mut control, motion(90, 90, 0)), None);
        }
        let mut saturated = motion(90, 90, 0);
        saturated.capture.encode_time_us = 90 * 17_000;
        assert_eq!(sample(&mut control, saturated), None);
    }

    #[test]
    fn coalesced_mac_updates_with_slow_callbacks_do_not_cost_a_rate_step() {
        let mut control = FrameRate::default();
        control.reset(60);
        let start = Instant::now();
        let mut previous = VideoCounters::default();
        // Consecutive Mac observations from two bursts. The pacer admitted
        // 32+36 pictures during the latter; all 68 completed across the boundary.
        for (i, (pictures, admitted, completed, us)) in [
            (19, 17, 16, 16_971),
            (16, 14, 14, 18_041),
            (42, 32, 31, 18_583),
            (44, 36, 37, 17_255),
        ]
        .into_iter()
        .enumerate()
        {
            let mut b = previous;
            b.capture.screen_frames += pictures;
            b.capture.submitted += admitted;
            b.capture.encoded += completed;
            b.capture.encode_time_us += us * completed;
            b.sent += completed;
            b.packets += completed;
            assert_eq!(
                control.observe(
                    previous,
                    b,
                    start + FEEDBACK_WINDOW * (i as u32 + 1),
                    FEEDBACK_WINDOW,
                    Pressure::Clear,
                    DisplayPace::Steady
                ),
                None
            );
            previous = b;
        }
        // The same slow callbacks with actual slot contention or drops
        // must still reduce cadence after sustained capacity loss.
        for (busy, drops) in [(1, 0), (0, 2)] {
            let mut sample = motion(44, 36, busy);
            sample.capture.encoder_dropped = drops;
            sample.capture.submitted += drops;
            sample.capture.encode_time_us = 36 * 18_000;
            for expected in [None, Some((45, DisplayPace::Encoder))] {
                assert_eq!(
                    control.observe(
                        VideoCounters::default(),
                        sample,
                        start,
                        FEEDBACK_WINDOW,
                        Pressure::Clear,
                        DisplayPace::Steady
                    ),
                    expected
                );
            }
        }
    }

    #[test]
    fn encoder_recovery_needs_six_clean_active_windows_even_when_the_pacer_coalesces() {
        let mut rates = RateMonitor::default();
        rates.cadence.reset(60);
        rates.set_cadence(45, DisplayPace::Encoder, |_| Ok(()));
        let now = Instant::now();
        for i in 1..=10 {
            let mut b = motion(65, 37, 0);
            b.capture.submitted = 37;
            b.packets = 37;
            if i == 4 {
                b.capture.encoder_busy = 1;
            }
            let decision = rates.adjust(VideoCounters::default(), b, now + FEEDBACK_WINDOW * i, FEEDBACK_WINDOW);
            assert_eq!(decision, (i == 10).then_some((60, DisplayPace::Steady)));
        }
    }

    #[test]
    fn viewer_feedback_expires_rejects_replays_and_never_exceeds_the_request() {
        let mut control = FrameRate::default();
        control.reset(100);
        let now = Instant::now();
        let sample = |state: &mut FrameRate, at| {
            state.observe(
                VideoCounters::default(),
                motion(100, 100, 0),
                at,
                FEEDBACK_WINDOW,
                Pressure::Clear,
                DisplayPace::Viewer,
            )
        };
        control.feedback(u32::MAX, true, now);
        control.feedback(u32::MAX, true, now);
        control.feedback(u32::MAX - 1, true, now);
        assert_eq!(sample(&mut control, now), None);
        assert_eq!(sample(&mut control, now), None);
        control.feedback(0, true, now);
        assert_eq!(sample(&mut control, now), Some((90, DisplayPace::Viewer)));
        control.target = 90;
        assert_eq!(sample(&mut control, now), None);
        control.feedback(1, true, now);
        control.feedback(3, true, now);
        assert_eq!(sample(&mut control, now), None);
        control.feedback(4, false, now);
        control.feedback(5, true, now);
        assert_eq!(sample(&mut control, now), None);
        let later = now + PLAYBACK_EXPIRY + Duration::from_secs(1);
        for _ in 0..5 {
            assert_eq!(sample(&mut control, later), None);
        }
        assert_eq!(sample(&mut control, later), Some((100, DisplayPace::Steady)));
    }

    // Replay the independent 200 ms owner, 500 ms Pong and 1 s cadence
    // clocks. Apply changes through the production scheduler and include
    // the mixed counter window following a successful native rate change.
    struct Replay {
        rates: RateMonitor,
        poll: NetworkSample,
        packets_per_poll: u64,
        elapsed_ms: u64,
        fps: u32,
        quality: u32,
        peak: u64,
    }

    impl Replay {
        fn new(fps: u32) -> Self {
            let mut rates = RateMonitor {
                revision: 1,
                ..Default::default()
            };
            rates.cadence.reset(fps);
            let poll = NetworkSample {
                at: Instant::now(),
                pictures: 0,
                fps: fps.into(),
                encoder_bps: 0,
                sent: 0,
                packets: 0,
                repairs: 0,
                requests: 0,
                overflows: 0,
                backlog: 0,
            };
            rates.poll_network(poll, None, None, None, |_| panic!("no demand yet"));
            let mut counters = VideoCounters::default();
            counters.capture.target_fps = fps.into();
            counters.capture.panel_hz = 60;
            rates.measure(poll.at, counters);
            Self {
                rates,
                poll,
                packets_per_poll: 400,
                elapsed_ms: 0,
                fps,
                quality: 100,
                peak: pacing_bps(fps),
            }
        }

        fn tick(&mut self, rtt: Option<u32>, loss: Option<f64>) -> (u32, u32) {
            self.tick_with_viewer(rtt, loss, None)
        }

        fn tick_with_viewer(
            &mut self,
            rtt: Option<u32>,
            loss: Option<f64>,
            viewer: Option<&ViewerSample>,
        ) -> (u32, u32) {
            self.elapsed_ms += 200;
            self.poll.at += Duration::from_millis(200);
            self.poll.pictures += 12;
            self.poll.sent += u64::from(self.fps / 5);
            self.poll.packets += self.packets_per_poll;
            self.poll.fps = self.fps.into();
            self.rates.poll_network(self.poll, rtt, loss, viewer, |percent| {
                self.quality = percent;
                Ok(())
            });
            self.peak = self.rates.picture_peak(self.poll.at, false);
            if self.elapsed_ms.is_multiple_of(1000) {
                let mut b = self.rates.recent.map(|(_, v)| v).unwrap_or_default();
                b.capture.target_fps = self.poll.fps;
                b.capture.screen_frames = self.poll.pictures;
                b.capture.submitted += self.poll.fps;
                b.capture.encoded += self.poll.fps;
                b.capture.encode_time_us += self.poll.fps * 9000;
                b.sent += self.poll.fps;
                let Some((a, elapsed, _, _)) = self.rates.measure(self.poll.at, b) else {
                    return (self.quality, self.fps);
                };
                if let Some((next, reason)) = self.rates.adjust(a, b, self.poll.at, elapsed) {
                    self.rates.set_cadence(next, reason, |fps| {
                        self.fps = fps;
                        Ok(())
                    });
                    self.peak = self.rates.picture_peak(self.poll.at, false);
                    assert_eq!(self.peak, pacing_bps(self.fps));
                } else {
                    self.rates.restore_quality(|percent| {
                        self.quality = percent;
                        Ok(())
                    });
                }
            }
            (self.quality, self.fps)
        }

        fn second(&mut self, first: u32, second: u32) -> (u32, u32) {
            for rtt in [None, None, Some(first), None] {
                self.tick(rtt, None);
            }
            self.tick(Some(second), None)
        }
    }

    #[test]
    fn slow_picture_delivery_confirms_a_single_slow_pong_without_lowering_fps() {
        use oink_foundation::window_share::DeliverySample;

        // Measured 2880x1800 playback. The poll clock is synthetic; the
        // reports and RTTs are observations, not simultaneous packet traces.
        let delivery = DeliverySample {
            receive_us: Some(12_666),
            queue_us: Some(912),
            queue_max_us: Some(12_192),
            superseded: 10,
            refresh_hz: Some(120),
        };
        let slow = ViewerSample {
            revision: 1,
            presented_fps_x10: 239,
            decode_us: Some(472),
            present_us: Some(3000),
            receive_to_present_us: Some(17_071),
            dropped: 10,
            delivery: Some(delivery),
            overloaded: false,
        };
        let mut idle = Replay::new(60);
        idle.tick(Some(8), None);
        idle.poll.pictures -= 12;
        assert_eq!(idle.tick_with_viewer(Some(67), None, Some(&slow)), (100, 60));

        let mut replay = Replay::new(60);
        assert_eq!(replay.tick_with_viewer(Some(67), None, Some(&slow)), (80, 60));
        assert_eq!(replay.peak, 96_000_000);
        replay.second(8, 10);
        assert_eq!(replay.tick_with_viewer(Some(63), None, Some(&slow)), (80, 60));
        for _ in 0..8 {
            replay.second(8, 10);
        }
        assert_eq!((replay.quality, replay.fps), (100, 60));

        for sample in [
            ViewerSample { delivery: None, ..slow },
            ViewerSample { revision: 2, ..slow },
            ViewerSample {
                overloaded: true,
                ..slow
            },
            ViewerSample {
                presented_fps_x10: 60,
                ..slow
            },
            ViewerSample {
                presented_fps_x10: 590,
                ..slow
            },
            ViewerSample {
                delivery: Some(DeliverySample {
                    superseded: 1,
                    ..delivery
                }),
                ..slow
            },
            ViewerSample {
                delivery: Some(DeliverySample {
                    receive_us: Some(1_472),
                    ..delivery
                }),
                ..slow
            },
            ViewerSample {
                receive_to_present_us: Some(14_000),
                ..slow
            },
        ] {
            assert_eq!(
                Replay::new(60).tick_with_viewer(Some(67), None, Some(&sample)),
                (100, 60)
            );
        }
        for rtt in [None, Some(8), Some(30)] {
            assert_eq!(Replay::new(60).tick_with_viewer(rtt, None, Some(&slow)), (100, 60));
        }
        assert_eq!(Replay::new(60).tick_with_viewer(Some(761), None, Some(&slow)), (64, 60));
    }

    #[test]
    fn single_packet_motion_does_not_compound_moderate_control_link_stalls() {
        let mut replay = Replay::new(60);
        // Synthetic 200 ms sampling of the observed one-packet-per-frame
        // periods. Match two independent Pongs each second.
        replay.packets_per_poll = 12;
        assert_eq!(replay.second(76, 173), (80, 60));
        assert_eq!(replay.second(181, 440), (51, 60));
        assert_eq!(replay.second(156, 391), (50, 60));
        assert_eq!(replay.second(141, 35), (50, 60));
        // Confirmed severe RTTs cannot be ignored even for tiny pictures.
        assert_eq!(replay.second(410, 390), (50, 45));
    }

    #[test]
    fn actual_wire_pressure_revokes_single_packet_protection() {
        for cause in ["loss", "repair", "backlog", "keyframe", "large"] {
            let mut replay = Replay::new(60);
            replay.packets_per_poll = 12;
            assert_eq!(replay.second(80, 95), (80, 60));
            assert_eq!(replay.second(82, 90), (80, 60));
            for _ in 0..10 {
                match cause {
                    "repair" => replay.poll.repairs += 5,
                    "backlog" => replay.poll.backlog = 2,
                    "keyframe" => replay.poll.requests += 1,
                    "large" => replay.packets_per_poll = 400,
                    _ => {}
                }
                replay.tick(Some(80), (cause == "loss").then_some(4.));
            }
            assert!(replay.quality < 80, "{cause}");
            assert_eq!(replay.fps, 45, "{cause}");
        }
    }

    #[test]
    fn isolated_tail_latency_smooths_deltas_without_changing_encoder_or_clock() {
        let mut replay = Replay::new(60);
        replay.poll.encoder_bps = 38_880_000; // 2880×1800 at 60 fps
        for (first, second) in [(11, 16), (9, 12), (16, 10)] {
            assert_eq!(replay.second(first, second), (100, 60));
            assert_eq!(replay.peak, BASE_PACING_BPS);
        }
        for spike in [43, 63, 146, 230] {
            assert_eq!(replay.second(11, spike), (100, 60));
            assert_eq!(replay.peak, 112_000_000);
            let sample = replay.rates.sample(replay.poll.at).unwrap();
            assert_eq!(
                (sample.reason, sample.target_fps, sample.sent_fps_x10),
                (DisplayPace::Network, 60, 600)
            );
            // A poll is not a Pong. A single low RTT amidst the spikes
            // neither raises the rate nor confirms a queue.
            for rtt in [None, None, Some(11), None, Some(spike)] {
                assert_eq!(replay.tick(rtt, None), (100, 60));
                assert_eq!(replay.peak, 112_000_000);
            }
            assert_eq!(replay.second(10, 12), (100, 60));
            assert_eq!(replay.peak, BASE_PACING_BPS);
            // The recovery window still contained paced pictures.
            assert_eq!(
                replay.rates.sample(replay.poll.at).unwrap().reason,
                DisplayPace::Network
            );
            replay.second(11, 10);
            assert_eq!(replay.rates.sample(replay.poll.at).unwrap().reason, DisplayPace::Steady);
        }
    }

    #[test]
    fn loss_and_wire_intervals_are_consumed_once_and_recover_in_bounded_steps() {
        let mut replay = Replay::new(60);
        assert_eq!(replay.tick(None, Some(2.5)), (100, 60));
        for _ in 0..4 {
            assert_eq!(replay.tick(None, None), (100, 60));
            assert_eq!(replay.peak, 112_000_000);
        }
        assert_eq!(replay.tick(None, Some(3.)), (80, 60));
        assert_eq!(replay.peak, 96_000_000);
        for expected in [112_000_000, BASE_PACING_BPS] {
            let before = replay.peak;
            replay.tick(None, Some(0.));
            replay.tick(None, None);
            assert_eq!(replay.peak, before);
            replay.tick(None, Some(0.));
            assert_eq!(replay.peak, expected);
        }

        // Legacy RTC-only sender: a disjoint repair burst is evidence;
        // a duplicate FIR, a single repair or stalled output is not.
        let mut wire = Replay::new(60);
        wire.poll.requests += 2;
        wire.poll.repairs += 1;
        wire.tick(None, None);
        assert_eq!(wire.peak, BASE_PACING_BPS);
        for _ in 0..7 {
            wire.tick(None, None);
        }
        wire.poll.repairs += 6;
        assert_eq!(wire.tick(None, None), (100, 60));
        for _ in 0..8 {
            wire.poll.packets -= 400;
            assert_eq!(wire.tick(None, None), (100, 60));
            assert_eq!(wire.peak, 112_000_000);
        }
        for _ in 0..3 {
            wire.tick(None, None);
        }
        assert_eq!(wire.peak, BASE_PACING_BPS);
    }

    #[test]
    fn burst_governor_bounds_headroom_and_does_not_cross_pause_idle_or_caps() {
        for fps in [30, 45, 60, 120, 240] {
            let mut replay = Replay::new(fps);
            let base = pacing_bps(fps);
            replay.tick(Some(43), None);
            assert_eq!(replay.peak, base * 7 / 8);
            let stale = replay.poll.at + SIGNAL_LIFETIME + Duration::from_millis(1);
            assert_eq!(replay.rates.picture_peak(stale, false), base);
            replay.poll.at = stale;
            replay.tick(Some(63), None);
            assert_eq!(replay.peak, base);
            replay.tick(Some(43), None);
            assert_eq!(replay.peak, base * 7 / 8);
            replay.poll.encoder_bps = base * 49 / 100;
            replay.tick(None, None);
            assert_eq!(replay.peak, replay.poll.encoder_bps * 2);
            replay.poll.pictures -= 12;
            replay.tick(Some(230), None);
            assert_eq!(replay.peak, base);
            replay.poll.encoder_bps = 0;
            replay.tick(Some(63), None);
            assert_eq!(replay.peak, base * 7 / 8);
            let new = if fps == 45 { 60 } else { 45 };
            assert!(
                replay
                    .rates
                    .set_ceiling(new, |_| Err(anyhow!("not scheduled")))
                    .is_err()
            );
            assert_eq!(replay.rates.picture_peak(replay.poll.at, false), base * 7 / 8);
            replay.rates.set_ceiling(new, |_| Ok(())).unwrap();
            assert_eq!(replay.rates.picture_peak(replay.poll.at, false), pacing_bps(new));
            assert_eq!(replay.rates.cadence.requested, new);
            assert!(replay.rates.sample(replay.poll.at).is_none());
        }
    }

    #[test]
    fn paired_mac_trace_cuts_on_second_pong_and_recovers_cadence_before_quality() {
        let mut replay = Replay::new(60);
        for (first, second) in [(5, 12), (8, 231), (9, 6), (85, 10), (6, 11)] {
            assert_eq!(replay.second(first, second), (100, 60));
        }
        // Real sequence, normalized to the heartbeat clock (not measured
        // arrival times). The old 1 Hz reader would have seen only 63, 455,
        // 251 on this phase, qualifying for its first cut at 2 s, not 1 s.
        for rtt in [None, None, Some(26), None] {
            assert_eq!(replay.tick(rtt, None), (100, 60));
        }
        assert_eq!(replay.tick(Some(63), None), (80, 60));
        assert_eq!(replay.second(25, 455), (51, 60));
        assert_eq!(replay.second(1259, 251), (50, 45));
        assert_eq!(replay.second(8, 7), (50, 45)); // mixed interval
        assert_eq!(replay.second(9, 8), (50, 45));
        assert_eq!(replay.second(8, 10), (50, 60)); // two clean windows, formerly eight
        assert_eq!(replay.second(7, 8), (50, 60)); // mixed interval
        for prior in [50, 60, 70, 80, 90] {
            assert_eq!(replay.second(7, 9), (prior, 60));
            assert_eq!(replay.second(10, 8), (prior, 60));
            assert_eq!(replay.second(6, 7), (prior + 10, 60));
        }
    }

    #[test]
    fn clean_coalesced_motion_can_recover_the_network_cap_but_not_mask_a_stall() {
        // Two one-second Mac windows at 180 Hz, reduced to 45 fps. Captures
        // arrived in clumps; the encoder and the wire kept up with admissions.
        let mut first = motion(58, 36, 0);
        first.capture.submitted = 37;
        first.packets = 45;
        let mut second = motion(53, 37, 0);
        second.capture.submitted = 36;
        second.packets = 558;
        let replay = |limit, last, pressure| {
            let mut rates = RateMonitor::default();
            rates.cadence.reset(60);
            rates.set_cadence(45, limit, |_| Ok(()));
            let now = Instant::now();
            assert_eq!(
                rates.adjust(VideoCounters::default(), first, now, FEEDBACK_WINDOW),
                None
            );
            rates.budget.period = pressure;
            rates.adjust(VideoCounters::default(), last, now + FEEDBACK_WINDOW, FEEDBACK_WINDOW)
        };
        assert_eq!(
            replay(DisplayPace::Network, second, Pressure::Clear),
            Some((60, DisplayPace::Steady))
        );
        for limit in [DisplayPace::Encoder, DisplayPace::Viewer] {
            assert_eq!(replay(limit, second, Pressure::Clear), None);
        }
        assert_eq!(replay(DisplayPace::Network, second, Pressure::Hold), None);
        let mut idle = second;
        idle.capture.repeated = 4;
        let mut busy = second;
        busy.capture.encoder_busy = 1;
        let mut missed = second;
        missed.capture.encoded = 27;
        let mut slow = second;
        slow.capture.encode_time_us = 37 * 18_000;
        for stalled in [
            idle,
            busy,
            missed,
            slow,
            motion(58, 30, 0),
            motion(39, 35, 0),
            VideoCounters { sent: 24, ..second },
            VideoCounters { repairs: 1, ..second },
            VideoCounters {
                keyframe_requests: 1,
                ..second
            },
            VideoCounters { packets: 0, ..second },
            VideoCounters { skipped: 1, ..second },
            VideoCounters { overflows: 1, ..second },
        ] {
            assert_eq!(replay(DisplayPace::Network, stalled, Pressure::Clear), None);
        }
    }

    #[test]
    fn severe_single_sample_and_interval_loss_do_not_replay_as_cadence_pressure() {
        for fps in [30, 60] {
            let mut replay = Replay::new(fps);
            assert_eq!(replay.tick(Some(455), None), (64, fps));
            for _ in 0..25 {
                assert_eq!(replay.tick(None, None), (64, fps));
            }
            for _ in 0..4 {
                replay.second(7, 9);
            }
            assert_eq!((replay.quality, replay.fps), (74, fps));
        }
        let mut replay = Replay::new(60);
        assert_eq!(replay.tick(None, Some(2.5)), (100, 60));
        assert_eq!(replay.tick(None, None), (100, 60));
        assert_eq!(replay.tick(Some(8), Some(f64::NAN)), (100, 60));
        assert_eq!(replay.tick(None, Some(3.)), (80, 60));
        assert_eq!(replay.tick(Some(6), Some(0.)), (80, 60));
        assert_eq!(replay.second(85, 90), (64, 60));
        assert_eq!(replay.second(85, 90), (51, 45));
        assert_eq!(replay.second(85, 90), (50, 45));
        for _ in 0..8 {
            replay.second(85, 90);
        }
        assert_eq!((replay.quality, replay.fps), (50, 30));
    }

    #[test]
    fn recovery_before_cadence_tick_cancels_a_late_downshift() {
        let mut replay = Replay::new(60);
        assert_eq!(replay.second(8, 455), (64, 60));
        assert_eq!(replay.second(1259, 8), (64, 60));
        for _ in 0..2 {
            assert_eq!(replay.second(7, 9), (64, 60));
        }
        assert_eq!(replay.second(7, 9), (74, 60));
    }

    #[test]
    fn sustained_queues_recover_each_step_only_under_clean_active_load() {
        let mut replay = Replay::new(60);
        for _ in 0..9 {
            replay.second(85, 110);
        }
        assert_eq!((replay.quality, replay.fps), (50, 30));
        for _ in 0..15 {
            replay.poll.pictures -= 12;
            assert_eq!(replay.tick(Some(8), None), (50, 30));
        }
        assert_eq!(replay.second(8, 9), (50, 30));
        assert_eq!(replay.second(9, 7), (50, 45));
        assert_eq!(replay.second(8, 7), (50, 45));
        assert_eq!(replay.second(8, 7), (50, 45));
        assert_eq!(replay.second(8, 7), (50, 60));
    }

    #[test]
    fn no_pre_pause_idle_or_resize_evidence_survives_into_motion() {
        let mut replay = Replay::new(60);
        replay.tick(Some(90), None);
        replay.poll.at += Duration::from_secs(3);
        assert_eq!(replay.tick(Some(900), Some(20.)), (100, 60));
        assert_eq!(replay.tick(Some(90), None), (100, 60));
        replay.poll.pictures -= 12;
        assert_eq!(replay.tick(Some(900), Some(20.)), (100, 60));
        assert_eq!(replay.tick(Some(90), None), (100, 60));
        replay.rates.clear_measurements();
        assert_eq!(replay.tick(Some(900), Some(20.)), (100, 60));
        assert_eq!(replay.tick(Some(90), None), (100, 60));
        replay.poll.pictures = 0;
        assert_eq!(replay.tick(Some(900), Some(20.)), (100, 60));
        assert_eq!(replay.tick(Some(90), None), (100, 60));
    }

    #[test]
    fn first_motion_after_idle_uses_the_negotiated_clock_without_waiting_for_a_second_picture() {
        assert!(FrameQueue::new(29).is_err());
        assert!(FrameQueue::new(241).is_err());
        let queue = FrameQueue::new(60).unwrap();
        queue.start_stream(&CaptureOwner::default());
        queue.push(frame(true)).unwrap();
        queue.pop().unwrap();
        let mut idle = motion(0, 4, 0);
        idle.capture.repeated = 4;
        {
            let mut state = lock(&queue.state);
            let rates = &mut state.rates;
            assert_eq!((rates.cadence.requested, rates.cadence.target), (60, 60));
            for _ in 0..8 {
                rates.observe_idle(VideoCounters::default(), idle);
            }
            assert_eq!((rates.cadence.target, rates.reason(None)), (60, DisplayPace::Idle));
        }
        let mut repeat = frame(false);
        repeat.captured_us = None;
        queue.push(repeat).unwrap();
        assert_eq!(lock(&queue.state).rates.reason(None), DisplayPace::Idle);
        let mut fresh = frame(false);
        fresh.duration = Duration::from_millis(500);
        fresh.captured_us = Some(0);
        queue.push(fresh).unwrap();
        let state = lock(&queue.state);
        assert_eq!(
            (state.rates.cadence.target, state.rates.reason(None)),
            (60, DisplayPace::Steady)
        );
    }

    #[test]
    fn live_ceiling_and_restore_rearm_the_pacer_even_after_pressure() {
        let queue = FrameQueue::new(30).unwrap();
        let mut state = lock(&queue.state);
        let rates = &mut state.rates;
        let mut applied = Vec::new();
        for _ in 0..2 {
            rates
                .set_ceiling(60, |fps| {
                    applied.push(fps);
                    Ok(())
                })
                .unwrap();
            assert_eq!(rates.picture_peak(Instant::now(), false), BASE_PACING_BPS);
            assert_eq!((rates.cadence.target, rates.reason(None)), (60, DisplayPace::Steady));
            rates.cadence.target = 30;
            rates.limit = DisplayPace::Viewer;
        }
        assert_eq!(applied, [60, 60]);
    }

    #[test]
    fn a_faster_source_is_measured_in_full_and_is_not_failed_capacity() {
        let mut replay = Replay::new(30);
        for _ in 0..3 {
            assert_eq!(replay.second(8, 7), (100, 30));
            let sample = replay.rates.sample(replay.poll.at).unwrap();
            assert_eq!(sample.reason, DisplayPace::Steady);
            assert_eq!(sample.sent_fps_x10, 300);
            assert_eq!(
                sample.capture,
                Some(CaptureSample {
                    panel_hz: Some(60),
                    fresh_fps_x10: 600,
                    submitted_fps_x10: 300,
                    ..Default::default()
                })
            );
        }
        // A retune must not relabel the last second, or publish a blend
        // of the old and new rates while the native clock catches up.
        let mut replay = Replay::new(60);
        assert_eq!(replay.second(8, 7), (100, 60));
        replay.rates.set_cadence(45, DisplayPace::Encoder, |fps| {
            replay.fps = fps;
            Ok(())
        });
        assert!(replay.rates.sample(replay.poll.at).is_none());
        assert_eq!(replay.second(8, 7), (100, 45));
        assert!(replay.rates.sample(replay.poll.at).is_none());
        assert_eq!(replay.second(8, 7), (100, 45));
        let sample = replay.rates.sample(replay.poll.at).unwrap();
        assert_eq!((sample.target_fps, sample.sent_fps_x10), (45, 450));
        let capture = sample.capture.unwrap();
        assert_eq!((capture.fresh_fps_x10, capture.submitted_fps_x10), (600, 450));
        assert_eq!(replay.second(8, 7), (100, 60));
    }

    #[test]
    fn bursts_idle_repeats_and_untimed_wake_have_independent_clocks() {
        let mut rates = RateMonitor {
            revision: 1,
            ..Default::default()
        };
        rates.cadence.reset(60);
        let mut now = Instant::now();
        let mut b = motion(100, 90, 0);
        b.capture.target_fps = 60;
        b.capture.repeated = 10;
        b.capture.intervals = 80;
        b.capture.interval_us = 1_600_000;
        b.capture.gaps_over_25ms = 4;
        b.capture.callback_samples = 88;
        b.capture.callback_us = 88_000;
        rates.measure(now, b);
        now += Duration::from_millis(500);
        b.capture.screen_frames += 31;
        b.capture.submitted += 30;
        b.capture.repeated += 1;
        b.capture.intervals += 3;
        b.capture.interval_us += 16_667 + 33_333 + 16_667;
        b.capture.gaps_over_25ms += 1;
        b.capture.callback_samples += 2;
        b.capture.callback_us += 500 + 701;
        b.sent += 30;
        rates.measure(now, b);
        assert_eq!(
            rates.sample(now).unwrap().capture,
            Some(CaptureSample {
                panel_hz: None,
                fresh_fps_x10: 620,
                submitted_fps_x10: 580,
                repeat_fps_x10: 20,
                interval_us: Some(22_222),
                intervals: 3,
                gaps_over_25ms: 1,
                callback_us: Some(600),
            })
        );
        for _ in 0..2 {
            now += FEEDBACK_WINDOW;
            b.capture.submitted += 4;
            b.capture.repeated += 4;
            b.sent += 4;
            rates.measure(now, b);
            assert_eq!(
                rates.sample(now).unwrap().capture,
                Some(CaptureSample {
                    repeat_fps_x10: 40,
                    ..Default::default()
                })
            );
        }
        assert_eq!(rates.sample(now).unwrap().reason, DisplayPace::Idle);
        now += FEEDBACK_WINDOW;
        b.capture.screen_frames += 8;
        b.capture.submitted += 8;
        b.sent += 8;
        rates.measure(now, b);
        let sample = rates.sample(now).unwrap();
        assert_eq!(sample.reason, DisplayPace::Steady);
        assert_eq!(
            sample.capture,
            Some(CaptureSample {
                fresh_fps_x10: 80,
                submitted_fps_x10: 80,
                ..Default::default()
            })
        );
    }

    #[test]
    fn split_events_keep_their_own_window_and_invalid_deltas_rebase() {
        let mut rates = RateMonitor {
            revision: 1,
            ..Default::default()
        };
        let mut now = Instant::now();
        let mut b = motion(1, 0, 0);
        b.capture.target_fps = 30;
        b.capture.interval_us = u64::MAX - 10;
        rates.measure(now, b);
        // A pending picture crossed the boundary, not a second arrival.
        now += FEEDBACK_WINDOW;
        b.capture.submitted += 1;
        b.sent += 1;
        rates.measure(now, b);
        assert_eq!(
            rates.sample(now).unwrap().capture,
            Some(CaptureSample {
                submitted_fps_x10: 10,
                ..Default::default()
            })
        );
        now += FEEDBACK_WINDOW;
        b.capture.screen_frames += 1;
        b.capture.submitted += 1;
        b.capture.intervals += 1;
        b.capture.interval_us = 16_655;
        b.sent += 1;
        assert!(rates.measure(now, b).is_none());
        assert!(rates.sample(now).is_none());
        now += FEEDBACK_WINDOW;
        b.capture.screen_frames += 1;
        b.capture.submitted += 1;
        b.capture.intervals += 1;
        b.capture.interval_us += 16_666;
        b.sent += 1;
        rates.measure(now, b);
        assert_eq!(rates.sample(now).unwrap().capture.unwrap().interval_us, Some(16_666));
        assert!(rates.measure(now, b).is_none());
        assert!(rates.sample(now).is_none());
        let a = b.capture;
        b.capture.repeated += 1;
        assert!(capture_sample(&a, &b.capture, FEEDBACK_WINDOW).is_none());
        b.capture = a;
        b.capture.callback_samples += 1;
        assert!(capture_sample(&a, &b.capture, FEEDBACK_WINDOW).is_none());
        b.capture = a;
        b.capture.panel_hz = 60;
        assert!(capture_sample(&a, &b.capture, FEEDBACK_WINDOW).is_none());
    }

    #[test]
    fn samples_use_elapsed_deltas_and_never_cross_visibility_or_origin_changes() {
        let queue = FrameQueue::new(60).unwrap();
        queue.start_stream(&CaptureOwner::default());
        let first = frame(true);
        queue.push(first.clone()).unwrap();
        let start = Instant::now();
        let mut a = motion(120, 120, 0);
        a.sent = 100;
        a.sent_bytes = 900_000;
        a.capture.target_fps = 60;
        let mut b = motion(210, 210, 0);
        b.sent = 187;
        b.sent_bytes = 2_400_000;
        b.capture.target_fps = 60;
        let now = start + Duration::from_millis(1500);
        {
            let mut state = lock(&queue.state);
            let rates = &mut state.rates;
            assert!(rates.measure(start, a).is_none());
            assert!(rates.sample(start).is_none());
            rates.measure(now, b);
            assert_eq!(
                rates.sample(now),
                Some(EncoderSample {
                    revision: 1,
                    sent_fps_x10: 580,
                    target_fps: 60,
                    encode_us: Some(9000),
                    bitrate_kbps: 8000,
                    reason: DisplayPace::Steady,
                    capture: Some(CaptureSample {
                        fresh_fps_x10: 600,
                        submitted_fps_x10: 600,
                        ..Default::default()
                    }),
                })
            );
            assert!(rates.sample(now + MEASUREMENT_EXPIRY + FEEDBACK_WINDOW).is_none());
        }
        let mut moved = first.clone();
        moved.geometry.revision += 1;
        moved.geometry.rect.x += 30.;
        queue.push(moved).unwrap();
        queue.push(first).unwrap();
        assert_eq!(queue.pop().unwrap().frame.geometry.revision, 2);
        assert!(queue.pop().is_none());
        {
            let mut state = lock(&queue.state);
            let rates = &mut state.rates;
            assert!(rates.sample(now).is_none());
            assert!(rates.measure(now, b).is_none());
            b.sent += 1;
            rates.measure(now + FEEDBACK_WINDOW, b);
            let sample = rates.sample(now + FEEDBACK_WINDOW).unwrap();
            assert_eq!(sample.revision, 2);
            assert_eq!(sample.encode_us, None);
        }
        let capture = CaptureOwner::default();
        queue.set_viewer_visible(false, &capture);
        queue.set_viewer_visible(true, &capture);
        let mut state = lock(&queue.state);
        assert!(state.rates.sample(now + FEEDBACK_WINDOW).is_none());
        assert!(state.rates.measure(now + FEEDBACK_WINDOW * 2, b).is_none());
        assert!(state.rates.measure(now + FEEDBACK_WINDOW * 6, b).is_none());
        assert!(state.rates.sample(now + FEEDBACK_WINDOW * 6).is_none());
    }

    #[test]
    fn answer_validation_returns_the_receivers_declared_level() {
        let fmtp = |level: &str| format!("level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e0{level}");
        assert_eq!(validate_h264_answer(&fmtp("1f")).unwrap(), 31);
        assert_eq!(validate_h264_answer(&fmtp("34")).unwrap(), 52);
        assert!(validate_h264_answer(&fmtp("1e")).is_err());
        assert!(validate_h264_answer("packetization-mode=0;profile-level-id=42e01f").is_err());
    }

    #[test]
    fn growing_media_queues_and_repeated_repairs_cut_without_a_control_link() {
        let mut replay = Replay::new(60);
        replay.poll.requests = 2; // duplicate FIR for one picture
        replay.poll.repairs += 1;
        assert_eq!(replay.tick(None, None), (100, 60));
        for _ in 0..7 {
            assert_eq!(replay.tick(None, None), (100, 60));
        }
        replay.poll.backlog = 1;
        assert_eq!(replay.tick(None, None), (100, 60));
        replay.poll.backlog = 2;
        assert_eq!(replay.tick(None, None), (80, 60));
        replay.poll.backlog = 0;
        for _ in 0..7 {
            assert_eq!(replay.tick(None, None), (80, 60));
        }
        replay.poll.repairs += 10;
        assert_eq!(replay.tick(None, None), (80, 60));
        replay.poll.repairs += 10;
        assert_eq!(replay.tick(None, None), (64, 60));
        // No more repairs: the same cumulative count contributes nothing.
        assert_eq!(replay.tick(None, None), (64, 60));

        let mut overflow = Replay::new(60);
        overflow.poll.overflows += 2;
        assert_eq!(overflow.tick(None, None), (64, 60));
    }

    fn cursor_geometry() -> WindowGeometry {
        WindowGeometry {
            revision: 1,
            rtp_timestamp: Some(90),
            rect: WindowRect {
                x: -1090.,
                y: -1440.,
                width: 2560.,
                height: 1440.,
            },
            width: 2560,
            height: 1440,
        }
    }

    fn visible_cursor() -> CursorSample {
        CursorSample::Visible {
            x: 10,
            y: 10,
            bitmap: Arc::new(CursorBitmap {
                width: 1,
                height: 1,
                hot_x: 0,
                hot_y: 0,
                bgra: Arc::from([0, 0, 0, 255]),
            }),
        }
    }

    #[tokio::test]
    async fn a_cursor_hidden_by_a_handoff_is_not_shown_to_the_viewer() {
        // The pointer is on another computer and the Mac cursor rests, hidden,
        // inside the extended display.
        static HANDED_OFF: AtomicBool = AtomicBool::new(true);
        let geometry = cursor_geometry();
        let (_, rect) = watch::channel(geometry);
        let mut source = CursorSource {
            owns_cursor_hide: || HANDED_OFF.load(Ordering::Acquire),
            rect,
            viewer_pointer: Arc::default(),
            sample: Some(Box::new(|_| {
                assert!(
                    !HANDED_OFF.load(Ordering::Acquire),
                    "a resting cursor should not be sampled"
                );
                Some(visible_cursor())
            })),
            #[cfg(feature = "test-support")]
            fixture: true,
        };
        assert_eq!(source.sample(geometry).await, Some(CursorSample::Hidden));
        // The pointer came back to this Mac.
        HANDED_OFF.store(false, Ordering::Release);
        assert_eq!(source.sample(geometry).await, Some(visible_cursor()));
        // A handoff that begins while the bitmap loads still wins.
        source.sample = Some(Box::new(|_| {
            HANDED_OFF.store(true, Ordering::Release);
            Some(visible_cursor())
        }));
        assert_eq!(source.sample(geometry).await, Some(CursorSample::Hidden));
    }

    #[tokio::test]
    async fn viewer_pointer_suppresses_echo_until_the_mac_moves_again() {
        let geometry = cursor_geometry();
        let (_, rect) = watch::channel(geometry);
        let owner = Arc::new(AtomicBool::new(true));
        let sampler_owner = Arc::clone(&owner);
        let mut source = CursorSource {
            owns_cursor_hide: || false,
            rect,
            viewer_pointer: Arc::clone(&owner),
            sample: Some(Box::new(move |_| {
                if sampler_owner.swap(false, Ordering::AcqRel) {
                    panic!("an echoed cursor should not be sampled");
                }
                Some(visible_cursor())
            })),
            #[cfg(feature = "test-support")]
            fixture: true,
        };
        for _ in 0..3 {
            assert_eq!(source.sample(geometry).await, Some(CursorSample::Hidden));
        }
        owner.store(false, Ordering::Release);
        assert!(matches!(
            source.sample(geometry).await,
            Some(CursorSample::Visible { .. })
        ));
        let concurrent = Arc::clone(&owner);
        source.sample = Some(Box::new(move |_| {
            concurrent.store(true, Ordering::Release);
            None
        }));
        assert_eq!(source.sample(geometry).await, Some(CursorSample::Hidden));
    }

    #[test]
    fn rates_count_frames_over_the_measured_interval_only() {
        assert_eq!(rate(100, 700, Duration::from_secs(10)), 60.0);
        assert_eq!(rate(100, 400, Duration::from_millis(5000)), 60.0);
        // A restarted capture session never yields a negative rate.
        assert_eq!(rate(500, 20, Duration::from_secs(10)), 0.0);
        assert_eq!(rate(0, 60, Duration::ZERO), 0.0);
    }

    #[test]
    fn queue_counts_queued_and_never_sent_frames() {
        let queue = connected_queue();
        let frame = |idr: bool| EncodedFrame {
            data: if idr {
                vec![0, 0, 0, 1, 0x65, 0]
            } else {
                vec![0, 0, 0, 1, 0x41, 0]
            },
            duration: Duration::from_micros(16_666),
            timestamp: Instant::now(),
            captured_us: Some(1),
            geometry: WindowGeometry {
                revision: 1,
                rtp_timestamp: None,
                rect: oink_foundation::window_share::WindowRect {
                    x: 0.,
                    y: 0.,
                    width: 1920.,
                    height: 1080.,
                },
                width: 1920,
                height: 1080,
            },
        };
        queue.push(frame(false)).unwrap(); // waiting for a keyframe: skipped
        queue.push(frame(true)).unwrap();
        queue.push(frame(false)).unwrap();
        assert_eq!(
            (
                queue.queued.load(Ordering::Relaxed),
                queue.skipped.load(Ordering::Relaxed)
            ),
            (2, 1)
        );
        queue.recover(); // both queued frames are flushed unsent
        assert_eq!(queue.skipped.load(Ordering::Relaxed), 3);
    }
    use oink_foundation::window_share::WindowRect;

    #[test]
    fn candidate_summary_counts_types_without_retaining_signaling_secrets() {
        let summary = candidate_summary(concat!(
            "a=ice-ufrag:private-ufrag\r\n",
            "a=ice-pwd:private-password\r\n",
            "a=candidate:1 1 udp 1 192.0.2.1 5000 typ host ufrag private-ufrag\r\n",
            "a=candidate:2 1 udp 1 hidden-name.local 5001 typ host\r\n",
            "a=candidate:3 1 udp 1 2001:db8::1 5002 typ srflx\r\n",
            "a=candidate:4 1 udp 1 192.0.2.2 5003 typ relay\r\n",
        ));
        assert_eq!(
            (summary.total, summary.host, summary.srflx, summary.relay),
            (4, 2, 1, 1)
        );
        assert_eq!((summary.ipv4, summary.ipv6, summary.mdns), (2, 1, 1));
        let logged = format!("{summary:?}");
        for secret in ["private-ufrag", "private-password", "hidden-name.local", "192.0.2.1"] {
            assert!(!logged.contains(secret));
        }
    }

    #[test]
    fn malformed_candidate_lines_do_not_enter_the_summary() {
        let summary = candidate_summary("a=candidate:short\na=candidate:1 1 udp 1 192.0.2.1 5000 invalid host\n");
        assert_eq!(summary, CandidateSummary::default());
    }

    fn test_state() -> Arc<State> {
        Arc::new(State {
            closed: AtomicBool::new(false),
            cursor_advertised: AtomicBool::new(false),
            connection: watch::channel(ConnectionState::Pending).0,
            gathering: watch::channel(false).0,
            on_error: Arc::new(|_| {}),
            negotiated_level: AtomicU8::new(0),
            size: Mutex::new((0, 0)),
        })
    }

    async fn loopback_peer() -> Result<(Arc<dyn PeerConnection>, Arc<State>)> {
        let state = test_state();
        let connection: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_setting_engine(media_settings())
                .with_handler(Arc::new(Handler(Arc::clone(&state))))
                .with_udp_addrs(vec![SocketAddr::from(([127, 0, 0, 1], 0))])
                .build()
                .await?,
        );
        Ok((connection, state))
    }

    async fn gathered(connection: &dyn PeerConnection, state: &State) -> Result<RTCSessionDescription> {
        let mut changed = state.gathering.subscribe();
        while !*changed.borrow_and_update() {
            changed.changed().await?;
        }
        connection
            .local_description()
            .await
            .context("local test description unavailable")
    }

    async fn wait_connected(state: &State) -> Result<()> {
        let mut changed = state.connection.subscribe();
        loop {
            match *changed.borrow_and_update() {
                ConnectionState::Connected => return Ok(()),
                ConnectionState::Closed => bail!("loopback connection closed before connecting"),
                ConnectionState::Pending => {}
            }
            changed.changed().await?;
        }
    }

    #[tokio::test]
    async fn mdns_only_answer_connects_through_authenticated_peer_reflexive_checks() -> Result<()> {
        mdns_only_answer_roundtrip(Duration::ZERO).await
    }

    #[tokio::test]
    async fn early_peer_reflexive_checks_survive_delayed_remote_answer() -> Result<()> {
        mdns_only_answer_roundtrip(Duration::from_millis(500)).await
    }

    async fn print_test_transport(label: &str, connection: &dyn PeerConnection) {
        let stats = connection.get_stats(Instant::now(), StatsSelector::None).await;
        if let Some(transport) = stats.transport() {
            eprintln!(
                "{label}: received_packets={} received_bytes={} sent_packets={} sent_bytes={} role={:?} ice={:?} dtls={:?} selected_pair_changes={}",
                transport.packets_received,
                transport.bytes_received,
                transport.packets_sent,
                transport.bytes_sent,
                transport.ice_role,
                transport.ice_state,
                transport.dtls_state,
                transport.selected_candidate_pair_changes,
            );
        }
    }

    async fn mdns_only_answer_roundtrip(answer_delay: Duration) -> Result<()> {
        // Real loopback ICE/DTLS, without screen capture, external hosts, mDNS,
        // or any pre-signaled numeric remote candidate on the offerer.
        let (offerer, offer_state) = loopback_peer().await?;
        let (answerer, answer_state) = loopback_peer().await?;
        let result = tokio::time::timeout(Duration::from_secs(10), async {
            let _channel = offerer.create_data_channel("route-test", None).await?;
            offerer.set_local_description(offerer.create_offer(None).await?).await?;
            answerer
                .set_remote_description(gathered(offerer.as_ref(), &offer_state).await?)
                .await?;
            answerer
                .set_local_description(answerer.create_answer(None).await?)
                .await?;
            let answer = gathered(answerer.as_ref(), &answer_state).await?;
            let masked = answer
                .sdp
                .lines()
                .map(|line| {
                    if line.starts_with("a=candidate:") {
                        let mut fields: Vec<_> = line.split_whitespace().collect();
                        if fields.len() >= 8 {
                            fields[4] = "browser-window.local";
                        }
                        fields.join(" ")
                    } else {
                        line.to_owned()
                    }
                })
                .collect::<Vec<_>>()
                .join("\r\n")
                + "\r\n";
            let summary = candidate_summary(&masked);
            ensure!(
                summary.total > 0 && summary.mdns == summary.total,
                "test answer must contain only mDNS candidates"
            );
            if !answer_delay.is_zero() {
                // Match WebView2's full-gathering/signaling gap: checks reach
                // the sender before it has the answer's remote credentials.
                tokio::time::sleep(answer_delay).await;
                let stats = offerer.get_stats(Instant::now(), StatsSelector::None).await;
                let early_packets = stats.transport().map_or(0, |transport| transport.packets_received);
                ensure!(
                    early_packets > 0,
                    "test did not exercise checks arriving before the answer"
                );
                eprintln!("early packets received before applying answer: {early_packets}");
            }
            offerer
                .set_remote_description(RTCSessionDescription::answer(masked)?)
                .await?;
            tokio::try_join!(wait_connected(&offer_state), wait_connected(&answer_state))?;
            let stats = offerer.get_stats(Instant::now(), StatsSelector::None).await;
            ensure!(
                stats
                    .iter()
                    .any(|entry| matches!(entry, RTCStatsReportEntry::IceCandidatePair(pair) if pair.nominated)),
                "controlling offerer must nominate the learned pair"
            );
            Ok::<(), anyhow::Error>(())
        })
        .await;
        if !matches!(&result, Ok(Ok(()))) {
            print_test_transport("offerer", offerer.as_ref()).await;
            print_test_transport("answerer", answerer.as_ref()).await;
        }
        let _ = offerer.close().await;
        let _ = answerer.close().await;
        result.context("peer-reflexive loopback connection timed out")??;
        Ok(())
    }

    fn frame(idr: bool) -> EncodedFrame {
        EncodedFrame {
            data: vec![0, 0, 0, 1, if idr { 0x65 } else { 0x41 }, 0x80],
            duration: Duration::from_nanos(33_333_333),
            timestamp: Instant::now(),
            captured_us: Some(1),
            geometry: WindowGeometry {
                revision: 1,
                rect: WindowRect {
                    x: 0.,
                    y: 0.,
                    width: 640.,
                    height: 360.,
                },
                width: 640,
                height: 360,
                rtp_timestamp: None,
            },
        }
    }

    fn connected_queue() -> FrameQueue {
        let queue = FrameQueue::default();
        queue.start_stream(&CaptureOwner::default());
        queue
    }

    fn paced_observer(rates: RateMonitor) -> MediaObserver {
        let frames = Arc::new(connected_queue());
        let pacer = media_pacer(rates.cadence.target);
        lock(&frames.state).rates = rates;
        MediaObserver {
            read: VecDeque::new(),
            pacer,
            ssrc: 1,
            last_timestamp: None,
            discard_picture: false,
            last_geometry: None,
            frames,
            on_geometry: Arc::new(|_| {}),
            state: test_state(),
            playout_delay_id: Arc::new(AtomicU8::new(0)),
        }
    }

    fn kib_packet(now: Instant, timestamp: u32, sequence_number: u16) -> TaggedPacket {
        TaggedPacket {
            now,
            transport: Default::default(),
            message: rtc::interceptor::AttributedPacket::new(Packet::Rtp(rtc::rtp::Packet {
                header: rtc::rtp::header::Header {
                    version: 2,
                    payload_type: 102,
                    sequence_number,
                    timestamp,
                    ssrc: 1,
                    ..Default::default()
                },
                payload: vec![0x80; 1012].into(),
            })),
        }
    }

    #[test]
    fn paced_originals_change_release_schedule_without_inbound_rtcp_and_drain_recovery_at_full_rate() {
        let mut replay = Replay::new(60);
        replay.tick(Some(43), None);
        let mut observer = paced_observer(replay.rates);
        let queue = observer.frames.clone();
        // 32 packets of exactly 1 KiB. After the 24 KiB burst, the full
        // rate releases eight more in 512 us; the smoothed rate only seven.
        for (index, idr, expected_tail) in [(0, true, 8), (1, false, 7), (2, true, 8), (3, false, 8)] {
            let now = replay.poll.at + Duration::from_millis(index * 17);
            let mut picture = frame(idr);
            picture.data.resize(32 * 1024, 0x80);
            queue.push(picture).unwrap();
            let queued = queue.pop().unwrap();
            if index == 3 {
                // The next capture is already waiting: don't add delay.
                queue.push(frame(false)).unwrap();
            }
            {
                let mut state = lock(&queue.state);
                assert!(state.markers.push(&queued).unwrap());
                state.markers.submitted();
            }
            for seq in 0..32 {
                observer
                    .handle_write(kib_packet(now, index as u32 * 1500, index as u16 * 32 + seq))
                    .unwrap();
            }
            // No driver timer is needed for the funded prefix. An overdue
            // timer must not mint a second burst at the same instant.
            for seq in 0..24 {
                let packet = observer.poll_write().expect("funded RTP parked until timeout");
                let Packet::Rtp(rtp) = packet.message.packet else {
                    panic!("expected RTP")
                };
                assert_eq!(rtp.header.sequence_number, index as u16 * 32 + seq);
                assert_eq!(packet.now, now);
            }
            assert!(observer.poll_write().is_none());
            assert!(observer.poll_timeout().is_some_and(|deadline| deadline > now));
            observer.handle_timeout(now).unwrap();
            assert!(observer.poll_write().is_none());
            let mut seq = index as u16 * 32 + 24;
            for (us, count) in [(512, expected_tail), (1000, 8 - expected_tail)] {
                let at = now + Duration::from_micros(us);
                observer.handle_timeout(at).unwrap();
                for _ in 0..count {
                    let packet = observer.poll_write().expect("missing paced RTP");
                    let Packet::Rtp(rtp) = packet.message.packet else {
                        panic!("expected RTP")
                    };
                    assert_eq!(rtp.header.sequence_number, seq);
                    assert_eq!(packet.now, at);
                    seq += 1;
                }
                assert!(observer.poll_write().is_none());
            }
            assert!(observer.poll_timeout().is_none());
        }
    }

    fn enqueue_picture(
        observer: &mut MediaObserver,
        mut picture: EncodedFrame,
        now: Instant,
        timestamp: u32,
        first: u16,
        kib: u16,
    ) {
        picture.data.resize(usize::from(kib) * 1012, 0x80);
        observer.frames.push(picture).unwrap();
        let queued = observer.frames.pop().unwrap();
        {
            let mut state = lock(&observer.frames.state);
            assert!(state.markers.push(&queued).unwrap());
            state.markers.submitted();
        }
        for seq in first..first + kib {
            observer.handle_write(kib_packet(now, timestamp, seq)).unwrap();
        }
    }

    fn repair_pressure() -> Replay {
        let mut replay = Replay::new(60);
        replay.poll.encoder_bps = 38_880_000;
        for quality in [100, 80] {
            replay.poll.repairs += 10;
            assert_eq!(replay.tick(None, None), (quality, 60));
        }
        replay
    }

    #[test]
    fn repair_pressure_spreads_large_delta_prefixes_without_delaying_recovery_or_the_first_update() {
        let replay = repair_pressure();
        let mut observer = paced_observer(replay.rates);
        let mut sequence = 0;
        // 36/48 KiB every 18 ms models ~16/22 Mbit/s. Under two steps of
        // pressure, compare identical isolated and sustained pictures. The
        // same 96 Mbit/s tail must release 6 KiB per 512 us in both cases.
        for (ms, idr, fresh, kib, prefix) in [
            (0, true, true, 36, 24),
            (18, false, true, 36, 24),
            (36, false, true, 36, 18),
            (54, false, true, 48, 18),
            (72, false, true, 24, 24),
            (90, false, true, 48, 24),
            (108, false, true, 48, 18),
            (126, false, false, 36, 24),
            (144, false, true, 36, 24),
            (234, false, true, 36, 24),
            (252, false, true, 36, 18),
            (270, true, true, 36, 24),
        ] {
            let now = replay.poll.at + Duration::from_millis(ms);
            let mut picture = frame(idr);
            picture.captured_us = fresh.then_some(1);
            enqueue_picture(&mut observer, picture, now, ms as u32 * 90, sequence, kib);
            let end = sequence + kib;
            for tick in 0..=5 {
                let at = now + Duration::from_micros(512 * tick);
                if tick != 0 {
                    observer.handle_timeout(at).unwrap();
                }
                while let Some(packet) = observer.poll_write() {
                    let Packet::Rtp(rtp) = packet.message.packet else {
                        panic!("expected RTP");
                    };
                    assert_eq!((rtp.header.sequence_number, packet.now), (sequence, at));
                    sequence += 1;
                }
                if tick == 0 {
                    assert_eq!(end - sequence, kib - prefix, "{ms} ms");
                } else if !idr && fresh {
                    assert_eq!(
                        end - sequence,
                        (kib - prefix).saturating_sub(6 * tick as u16),
                        "{ms} ms"
                    );
                }
                if sequence == end {
                    break;
                }
                assert!(observer.poll_timeout().is_some_and(|deadline| deadline > at));
            }
            assert_eq!(sequence, end);
            assert!(observer.poll_timeout().is_none());
        }
    }

    #[test]
    fn a_depleted_bucket_keeps_its_credit_and_a_queued_tail_drains_at_full_rate() {
        let replay = repair_pressure();
        let mut observer = paced_observer(replay.rates);
        let start = replay.poll.at;
        enqueue_picture(&mut observer, frame(true), start, 0, 0, 1);
        let first = start + Duration::from_millis(18);
        enqueue_picture(&mut observer, frame(false), first, 1620, 1, 36);
        observer.handle_timeout(first + Duration::from_micros(1024)).unwrap();
        for _ in 0..37 {
            assert!(observer.poll_write().is_some());
        }
        // In 512 us the bucket earns 6 KiB. A new large delta must
        // neither spend it on the trim nor reset to a fresh 18 KiB.
        let second = first + Duration::from_micros(1536);
        enqueue_picture(&mut observer, frame(false), second, 3240, 37, 36);
        for _ in 0..6 {
            assert_eq!(observer.poll_write().unwrap().now, second);
        }
        assert!(observer.poll_write().is_none());
        // Another picture finds a backlog. 128 Mbit/s gives 8 KiB,
        // all of which must still go to the older picture first.
        let third = second + Duration::from_micros(512);
        enqueue_picture(&mut observer, frame(false), third, 4860, 73, 36);
        for seq in 43..51 {
            let Packet::Rtp(rtp) = observer.poll_write().unwrap().message.packet else {
                panic!("expected RTP");
            };
            assert_eq!((rtp.header.sequence_number, rtp.header.timestamp), (seq, 3240));
        }
        assert!(observer.poll_write().is_none());
        assert!(observer.poll_timeout().is_some_and(|deadline| deadline > third));
    }

    #[test]
    fn a_wire_repair_cluster_makes_room_on_the_next_large_delta_only_before_the_owner_poll() {
        let replay = Replay::new(60);
        let mut observer = paced_observer(replay.rates);
        let mut wire = WireObserver {
            frames: observer.frames.clone(),
            read: VecDeque::new(),
            write: VecDeque::new(),
            #[cfg(feature = "test-support")]
            remaining: Arc::new(AtomicU64::new(0)),
        };
        for (index, prefix, repairs) in [(0, 24, 0), (1, 24, 5), (2, 21, 1), (3, 24, 0)] {
            let now = replay.poll.at + Duration::from_millis(18 * index);
            let first = index as u16 * 36;
            enqueue_picture(&mut observer, frame(index == 0), now, index as u32 * 1620, first, 36);
            for _ in 0..prefix {
                wire.handle_write(observer.poll_write().unwrap()).unwrap();
                assert_eq!(wire.poll_write().unwrap().now, now);
            }
            assert!(observer.poll_write().is_none());
            // The NACK responder is wire-side of the media pacer; its
            // output must not wait for the still-queued original tail.
            let repair_at = now + Duration::from_micros(32);
            for seq in first..first + repairs {
                let mut packet = kib_packet(repair_at, index as u32 * 1620, seq);
                packet.message.add(Attribute::Retransmission);
                wire.handle_write(packet).unwrap();
                assert_eq!(wire.poll_write().unwrap().now, repair_at);
            }
            let end = now + Duration::from_micros((36 - prefix) * 64);
            observer.handle_timeout(end).unwrap();
            for _ in prefix..36 {
                wire.handle_write(observer.poll_write().unwrap()).unwrap();
                assert_eq!(wire.poll_write().unwrap().now, end);
            }
            assert!(observer.poll_write().is_none());
            assert!(observer.poll_timeout().is_none());
        }
        assert_eq!(observer.frames.repairs.load(Ordering::Relaxed), 6);
        assert_eq!(observer.frames.packets.load(Ordering::Relaxed), 4 * 36 + 6);
    }

    #[test]
    fn sustained_delta_credit_costs_at_most_512_us_across_refresh_rates() {
        let now = Instant::now();
        for fps in [30, 45, 60, 75, 90, 120, 144, 165, 200, 240] {
            let mut burst = BurstPacing::default();
            let base = pacing_bps(fps);
            let mut at = now;
            for pressure in [0, 0, 1, 2] {
                at += Duration::from_secs(1) / fps;
                burst.observe(at, pressure, false);
                let peak = burst.peak(base, 0);
                let trim = burst.opening_trim_bits(Some((at, 0, 0)), fps, peak);
                assert_eq!(trim > 0, pressure != 0);
                assert!(trim * 1_000_000 <= peak * 512);
            }
        }
    }

    #[test]
    fn only_successful_fresh_pictures_join_their_first_rtp_in_either_completion_order() {
        let queue = connected_queue();
        queue.push(frame(true)).unwrap();
        let mut queued = queue.pop().unwrap();
        let mut state = lock(&queue.state);
        let markers = &mut state.markers;
        let mut out = Vec::new();
        queued.frame.captured_us = Some(u32::MAX);
        assert!(markers.push(&queued).unwrap());
        assert_eq!(markers.observe(u32::MAX).unwrap(), Some(queued.frame.geometry));
        markers.drain(Instant::now(), &mut out);
        assert!(out.is_empty(), "the write may still fail after its first RTP packet");
        markers.submitted();
        queued.frame.captured_us = None;
        assert!(markers.push(&queued).unwrap());
        markers.submitted();
        queued.frame.captured_us = Some(0);
        assert!(markers.push(&queued).unwrap());
        markers.submitted();
        markers.observe(0).unwrap();
        markers.observe(1500).unwrap();
        markers.drain(Instant::now(), &mut out);
        markers.drain(Instant::now(), &mut out);
        assert_eq!(
            out,
            [
                CapturedPoint {
                    revision: 1,
                    captured_us: u32::MAX,
                    rtp_timestamp: u32::MAX
                },
                CapturedPoint {
                    revision: 1,
                    captured_us: 0,
                    rtp_timestamp: 1500
                },
            ]
        );
    }

    #[test]
    fn hidden_or_resized_writes_cannot_relabel_the_restored_picture() {
        let queue = connected_queue();
        let capture = CaptureOwner::default();
        queue.push(frame(true)).unwrap();
        let old = queue.pop().unwrap();
        {
            let mut state = lock(&queue.state);
            let markers = &mut state.markers;
            markers.push(&old).unwrap();
            markers.submitted();
            markers.observe(1).unwrap();
            markers.push(&old).unwrap();
            markers.submitted();
        }
        queue.set_viewer_visible(false, &capture);
        queue.set_viewer_visible(true, &capture);
        queue.push(frame(true)).unwrap();
        let restored = queue.pop().unwrap();
        {
            let mut state = lock(&queue.state);
            let markers = &mut state.markers;
            assert!(!markers.push(&old).unwrap());
            assert!(markers.push(&restored).unwrap());
            assert_eq!(markers.observe(2).unwrap(), None);
            assert_eq!(markers.observe(3).unwrap(), Some(restored.frame.geometry));
        }
        let mut moved = frame(true);
        moved.geometry.revision = 2;
        moved.captured_us = Some(42);
        queue.push(moved).unwrap();
        let current = queue.pop().unwrap();
        let mut state = lock(&queue.state);
        let markers = &mut state.markers;
        markers.submitted();
        assert!(markers.push(&current).unwrap());
        markers.submitted();
        markers.observe(4).unwrap();
        let mut out = Vec::new();
        markers.drain(Instant::now(), &mut out);
        assert_eq!(
            out,
            [CapturedPoint {
                revision: 2,
                rtp_timestamp: 4,
                captured_us: 42
            }]
        );
    }

    #[test]
    fn capture_history_discards_oldest_on_overflow_and_expires_when_not_polled() {
        let queue = connected_queue();
        queue.push(frame(true)).unwrap();
        let mut queued = queue.pop().unwrap();
        let mut state = lock(&queue.state);
        let markers = &mut state.markers;
        for n in 0..=CAPTURE_HISTORY as u32 {
            queued.frame.captured_us = Some(n);
            markers.push(&queued).unwrap();
            markers.submitted();
            markers.observe(n * 1500).unwrap();
        }
        let mut out = Vec::new();
        let now = queued.frame.timestamp;
        markers.drain(now + FEEDBACK_WINDOW, &mut out);
        assert_eq!(out.len(), CAPTURE_HISTORY);
        assert_eq!(out[0].captured_us, 1);
        assert_eq!(out.last().unwrap().captured_us, CAPTURE_HISTORY as u32);
        out.clear();
        markers.push(&queued).unwrap();
        markers.submitted();
        markers.observe(u32::MAX).unwrap();
        markers.drain(now + MEASUREMENT_EXPIRY + FEEDBACK_WINDOW, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn minimizing_drops_predictions_and_restoring_requires_one_new_decodable_chain() {
        let queue = connected_queue();
        queue.push(frame(true)).unwrap();
        queue.push(frame(false)).unwrap();
        assert!(queue.set_viewer_visible(false, &CaptureOwner::default()));
        queue.on_keyframe_request();
        queue.push(frame(true)).unwrap();
        assert!(!queue.take_keyframe_request());
        assert!(queue.pop().is_none());
        assert!(queue.set_viewer_visible(true, &CaptureOwner::default()));
        assert!(queue.take_keyframe_request());
        queue.push(frame(false)).unwrap();
        assert!(queue.pop().is_none());
        queue.push(frame(true)).unwrap();
        assert!(!queue.set_viewer_visible(true, &CaptureOwner::default()));
        assert!(queue.pop().unwrap().idr);
        queue.push(frame(false)).unwrap();
        assert!(!queue.pop().unwrap().idr);
    }

    #[test]
    fn starts_on_idr_and_does_not_forward_a_broken_prediction_chain() {
        let queue = connected_queue();
        queue.push(frame(false)).unwrap();
        assert!(queue.pop().is_none());
        assert!(queue.take_keyframe_request());
        queue.push(frame(true)).unwrap();
        for _ in 0..FRAME_QUEUE_LIMIT {
            queue.push(frame(false)).unwrap();
        }
        assert!(
            queue.pop().is_none(),
            "overflow drops dependent frames until recovery IDR"
        );
        queue.push(frame(false)).unwrap();
        assert!(queue.pop().is_none());
        let mut idr = frame(true);
        idr.captured_us = Some(73);
        queue.push(idr).unwrap();
        let recovered = queue.pop().unwrap();
        assert_eq!(picture_is_idr(&recovered.frame.data), Some(true));
        assert_eq!(recovered.frame.duration, Duration::from_nanos(33_333_333));
        assert_eq!(
            recovered.skipped_duration,
            Duration::from_nanos(33_333_333) * (FRAME_QUEUE_LIMIT as u32 + 3)
        );
        assert_eq!(queue.overflows.load(Ordering::Relaxed), 1);
        assert_eq!(queue.skipped_waiting.load(Ordering::Relaxed), 3);
        assert!(!queue.take_keyframe_request());
        let mut state = lock(&queue.state);
        let markers = &mut state.markers;
        assert!(markers.push(&recovered).unwrap());
        markers.submitted();
        markers.observe(15_000).unwrap();
        let mut out = Vec::new();
        markers.drain(Instant::now(), &mut out);
        assert_eq!(
            out,
            [CapturedPoint {
                revision: 1,
                captured_us: 73,
                rtp_timestamp: 15_000
            }]
        );
    }

    #[test]
    fn feedback_keeps_a_queued_keyframe_and_its_dependants() {
        let queue = connected_queue();
        queue.push(frame(true)).unwrap();
        queue.pop().unwrap();
        queue.push(frame(false)).unwrap();
        queue.push(frame(true)).unwrap();
        queue.push(frame(false)).unwrap();
        queue.on_keyframe_request();
        queue.on_keyframe_request();
        assert!(!queue.take_keyframe_request());
        assert_eq!(queue.keyframe_requests.load(Ordering::Relaxed), 2);
        assert_eq!(queue.skipped.load(Ordering::Relaxed), 1);
        let first = queue.pop().unwrap();
        assert!(first.idr);
        assert_eq!(first.skipped_duration, first.frame.duration);
        assert!(!queue.pop().unwrap().idr);
    }

    #[test]
    fn a_single_request_covers_in_flight_deltas_and_duplicate_feedback() {
        let queue = connected_queue();
        queue.push(frame(true)).unwrap();
        queue.pop().unwrap();
        queue.push(frame(false)).unwrap();
        queue.on_keyframe_request();
        assert!(queue.take_keyframe_request());
        queue.push(frame(false)).unwrap();
        queue.on_keyframe_request();
        assert!(!queue.take_keyframe_request());
        assert!(queue.pop().is_none());
        lock(&queue.state).chain = Chain::Requested(Instant::now() - IDR_RETRY);
        assert!(queue.take_keyframe_request());
        queue.push(frame(true)).unwrap();
        assert!(queue.pop().unwrap().idr);
    }

    #[test]
    fn overflow_keeps_the_latest_unbroken_chain_without_another_request() {
        let queue = connected_queue();
        for idr in [true, false, true, false] {
            queue.push(frame(idr)).unwrap();
        }
        assert_eq!(queue.overflows.load(Ordering::Relaxed), 1);
        assert_eq!(queue.skipped.load(Ordering::Relaxed), 2);
        assert!(!queue.take_keyframe_request());
        let first = queue.pop().unwrap();
        assert!(first.idr);
        assert_eq!(first.skipped_duration, first.frame.duration * 2);
        assert!(!queue.pop().unwrap().idr);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn accepts_three_and_four_byte_annex_b_prefixes() {
        assert_eq!(picture_is_idr(&[0, 0, 1, 0x65]), Some(true));
        assert_eq!(picture_is_idr(&[0, 0, 0, 1, 0x67, 1, 0, 0, 1, 0x65]), Some(true));
        assert_eq!(picture_is_idr(&[0, 0, 1, 0x41, 0x65]), Some(false));
        assert_eq!(picture_is_idr(&[0, 0, 1]), None);
    }

    #[test]
    fn samples_that_cannot_advance_the_picture_timeline_are_rejected() {
        let queue = connected_queue();
        queue.push(frame(true)).unwrap();
        let mut invalid = frame(false);
        invalid.duration = Duration::from_micros(11);
        assert!(queue.push(invalid).is_err());
        let mut headers = frame(false);
        headers.data = vec![0, 0, 1, 0x67, 1, 0, 0, 1, 0x68, 1];
        assert!(queue.push(headers).is_err());
        assert!(queue.pop().unwrap().idr);
        assert!(queue.pop().is_none());
    }

    #[test]
    fn close_discards_buffer_and_rejects_new_media_work() {
        let queue = connected_queue();
        queue.push(frame(true)).unwrap();
        queue.close();
        queue.push(frame(true)).unwrap();
        assert!(queue.pop().is_none());
    }

    #[test]
    fn connection_wait_keeps_no_media_or_clock_debt() {
        let queue = FrameQueue::default();
        for i in 0..200 {
            queue.push(frame(i % 60 == 0)).unwrap();
        }
        assert!(queue.pop().is_none());
        assert_eq!(queue.queued.load(Ordering::Relaxed), 0);
        assert_eq!(queue.overflows.load(Ordering::Relaxed), 0);
        assert_eq!(queue.skipped.load(Ordering::Relaxed), 0);
        queue.start_stream(&CaptureOwner::default());
        queue.push(frame(true)).unwrap();
        assert_eq!(queue.pop().unwrap().skipped_duration, Duration::ZERO);
    }

    #[test]
    fn negotiated_codec_must_accept_the_encoders_profile_and_level() {
        assert!(validate_h264_answer("packetization-mode=1;profile-level-id=42e01f").is_ok());
        assert!(validate_h264_answer("packetization-mode=1;profile-level-id=42c02a").is_ok());
        assert!(validate_h264_answer("packetization-mode=1;profile-level-id=42e01e").is_err());
        assert!(validate_h264_answer("packetization-mode=1;profile-level-id=64001f").is_err());
        assert!(validate_h264_answer("packetization-mode=0;profile-level-id=42e01f").is_err());
    }
}
