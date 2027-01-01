//! A live performance read is separate from WindowSession: receiving a
//! sample must not redraw the layout, republish input, or start a viewer.
use super::*;
use oink_network::link::{LinkEntry, LinkId, LinkPath, LinkState};

const MEASUREMENT_LIFETIME: Duration = Duration::from_secs(5);
const RTT_LIFETIME: Duration = Duration::from_secs(3);

#[derive(Default)]
pub(super) struct Measurements {
    encoder: Option<(Instant, EncoderSample)>,
    viewer: Option<(Instant, ViewerSample)>,
    network: Option<NetworkWindow>,
}

// The performance panel tolerates an occasional missed heartbeat. Encoder
// control cannot: never replay a queued Pong or bridge a pause in sampling.
const NETWORK_EXPIRY: Duration = Duration::from_millis(900);

#[derive(Clone, Copy)]
struct PacketCount {
    sent: u64,
    lost: u64,
}

struct NetworkWindow {
    route: (LinkId, u64, u64),
    polled: Instant,
    viewer_seen: Instant,
    heartbeat: Option<Instant>,
    packets: PacketCount,
    baseline: PacketCount,
    since: Instant,
}

impl NetworkWindow {
    fn sample(
        window: &mut Option<Self>,
        route: (LinkId, u64, u64),
        now: Instant,
        heartbeat: Option<Instant>,
        rtt: Option<u32>,
        packets: PacketCount,
    ) -> (Option<u32>, Option<f64>) {
        let Some(prev) = window.as_mut().filter(|prev| {
            prev.route == route
                && now.saturating_duration_since(prev.polled) <= NETWORK_EXPIRY
                && packets.sent >= prev.packets.sent
                && packets.lost >= prev.packets.lost
        }) else {
            // The first snapshot may include traffic from before this stream.
            *window = Some(Self {
                route,
                polled: now,
                viewer_seen: now,
                heartbeat,
                packets,
                baseline: packets,
                since: now,
            });
            return (None, None);
        };
        prev.polled = now;
        prev.packets = packets;
        let fresh = heartbeat
            .is_some_and(|at| Some(at) > prev.heartbeat && at <= now && now.duration_since(at) <= NETWORK_EXPIRY);
        prev.heartbeat = prev.heartbeat.max(heartbeat);

        // Loss may be declared after the sends. Accumulate tiny and loss-only
        // deltas, but consume each disjoint interval just once. A single
        // missing control packet out of two is not evidence of 50% media loss.
        let sent = packets.sent - prev.baseline.sent;
        let lost = packets.lost - prev.baseline.lost;
        let enough = sent >= 20 || (sent >= 8 && lost >= 2);
        let loss = enough.then(|| lost.min(sent) as f64 * 100.0 / sent as f64);
        if enough || now.saturating_duration_since(prev.since) >= NETWORK_EXPIRY {
            prev.baseline = packets;
            prev.since = now;
        }
        (rtt.filter(|_| fresh), loss)
    }

    // Pair a viewer report with just one new Pong. The longer-lived panel
    // snapshot is not a new signal after a route change, idle gap or resize.
    fn take_viewer<'a>(&mut self, viewer: Option<&'a (Instant, ViewerSample)>) -> Option<&'a ViewerSample> {
        let (at, sample) = viewer?;
        if *at <= self.viewer_seen
            || *at > self.polled
            || self.polled.duration_since(*at) > NETWORK_EXPIRY
            || sample.revision != self.route.2
        {
            return None;
        }
        self.viewer_seen = *at;
        Some(sample)
    }
}

fn direct_rtt(link: &LinkEntry) -> Option<u32> {
    let measured = link.rtt_measured_at?;
    if link.state != LinkState::Ready || link.path != LinkPath::Direct || measured.elapsed() > RTT_LIFETIME {
        return None;
    }
    Some((link.rtt?.as_secs_f64() * 1000.0).round() as u32)
}

fn visible(view: &WindowSession) -> bool {
    view.display
        && view.state == WindowState::Ready
        && view.error.is_none()
        && view.workspace.as_ref().is_some_and(|w| w.enhanced && w.visible)
}

impl Measurements {
    /// A published link snapshot can span more than one tick. A single slow
    /// heartbeat must not count as several congestion events.
    fn link_sample(&mut self, link: &LinkEntry, revision: u64) -> (Option<u32>, Option<f64>, Option<&ViewerSample>) {
        let (rtt, loss) = NetworkWindow::sample(
            &mut self.network,
            (link.link, link.route_revision, revision),
            Instant::now(),
            link.rtt_measured_at,
            direct_rtt(link),
            PacketCount {
                sent: link.sent_packets,
                lost: link.lost_packets,
            },
        );
        let viewer = rtt.and_then(|_| self.network.as_mut()?.take_viewer(self.viewer.as_ref()));
        (rtt, loss, viewer)
    }

    fn current(&self, view: &WindowSession, now: Instant) -> DisplayPerformance {
        if !visible(view) {
            return DisplayPerformance::default();
        }
        let live = |at, revision| {
            now.saturating_duration_since(at) < MEASUREMENT_LIFETIME && view.geometry.revision == revision
        };
        DisplayPerformance {
            encoder: self
                .encoder
                .filter(|(at, sample)| live(*at, sample.revision))
                .map(|(_, sample)| sample),
            viewer: self
                .viewer
                .filter(|(at, sample)| live(*at, sample.revision))
                .map(|(_, sample)| sample),
            rtt_ms: None,
            latency: None,
            timing: None,
        }
    }

    /// Session and peer are already fenced by the W0 owner. Only accept
    /// observations from the other endpoint, never a claim about this side.
    fn remote(&mut self, view: &WindowSession, action: Action, now: Instant) {
        if !visible(view) || view.id != action.id() {
            return;
        }
        match action {
            Action::Encoder { sample, .. }
                if view.direction == WindowDirection::Viewer && sample.revision == view.geometry.revision =>
            {
                self.encoder = Some((now, sample))
            }
            Action::Playback { sample, .. }
                if view.direction == WindowDirection::Source && sample.revision == view.geometry.revision =>
            {
                self.viewer = Some((now, sample))
            }
            _ => {}
        }
    }
}

impl Handle {
    pub fn performance(&self, id: String) -> ApiResult<DisplayPerformance> {
        if !valid_session_id(&id) {
            return Err(invalid("Invalid display session"));
        }
        self.request(|reply| Command::Performance { id, reply })
    }

    pub fn playback(&self, id: String, sample: ViewerSample) -> ApiResult<()> {
        if !valid_session_id(&id) || !sample.valid() {
            return Err(invalid("Invalid display observation"));
        }
        self.request(|reply| Command::Playback { id, sample, reply })
    }
}

impl Owner {
    pub(super) fn performance(&self, id: &str) -> ApiResult<DisplayPerformance> {
        let session = self
            .workspace_session(id, true)
            .filter(|s| visible(&s.view))
            .ok_or_else(|| state_error("Display performance is not available"))?;
        let mut sample = session.metrics.current(&session.view, Instant::now());
        if session.epoch() != 0
            && !session.resizing
            && !session.recovery.pending()
            && self.streams.continuity(session.view.peer)
        {
            sample.latency = session.timing.sample(session.view.geometry.revision);
            sample.timing = session
                .timing
                .diagnostics(&session.view, self.streams.timing_diagnostics(session.view.peer));
        }
        sample.rtt_ms = self
            .node
            .links()?
            .links()
            .by_peer(session.view.peer)
            .and_then(direct_rtt);
        Ok(sample)
    }

    pub(super) fn playback(&mut self, id: String, sample: ViewerSample) -> ApiResult<()> {
        let Some(session) = self.session.as_mut().filter(|s| {
            s.view.id == id
                && s.view.direction == WindowDirection::Viewer
                && visible(&s.view)
                && !s.resizing
                && !s.recovery.pending()
                && sample.revision == s.view.geometry.revision
                && !lock(&self.handle.snapshot).input_blocked(&id)
        }) else {
            return Err(state_error("The viewer observation has expired"));
        };
        session.metrics.viewer = Some((Instant::now(), sample));
        // The next sample supersedes this one. Never retry across a generation.
        let _ = self.streams.send_playback(session.view.peer, id, sample);
        Ok(())
    }

    pub(super) fn observe_performance(&mut self, action: Action) {
        if let Some(session) = self.session.as_mut()
            && !session.resizing
            && !session.recovery.pending()
            && !lock(&self.handle.snapshot).input_blocked(&session.view.id)
        {
            session.metrics.remote(&session.view, action, Instant::now());
        }
    }

    /// Separate from optional performance reporting. Legacy viewers also
    /// benefit; no control packet is posted back to the peer.
    pub(super) fn observe_network(&mut self) {
        let Some(session) = self.session.as_mut() else { return };
        let view = &session.view;
        let Some(sender) = session.sender.as_ref() else { return };
        if view.state != WindowState::Ready
            || view.error.is_some()
            || session.resizing
            || view.workspace.as_ref().is_some_and(|w| !w.visible)
            || lock(&self.handle.snapshot).input_blocked(&view.id)
        {
            session.metrics.network = None;
            return;
        }
        let Ok(links) = self.node.links() else {
            session.metrics.network = None;
            return;
        };
        let table = links.links();
        let Some(link) = table
            .by_peer(view.peer)
            .filter(|l| l.state == LinkState::Ready && l.path == LinkPath::Direct)
        else {
            session.metrics.network = None;
            return;
        };
        let (rtt, loss, viewer) = session.metrics.link_sample(link, view.geometry.revision);
        // A poll between Pongs still provides an interval of media counters.
        sender.update_network(rtt, loss, viewer);
    }

    /// Called on the existing one-second owner tick, never on the frame or
    /// input path. Copy only already accepted, timestamped measurements.
    pub(super) fn sample_doctor(&self) {
        let Some(s) = self.session.as_ref() else { return };
        if !visible(&s.view)
            || s.resizing
            || s.recovery.pending()
            || !self
                .handle
                .snapshot
                .try_lock()
                .is_ok_and(|v| !v.input_blocked(&s.view.id))
        {
            return;
        }
        let peer = s.view.peer;
        let Some(link) = self.streams.active_link(peer) else {
            return;
        };
        let now = Instant::now();
        let revision = s.view.geometry.revision;
        let epoch = s.epoch();
        let matched = if epoch != 0 && self.streams.continuity(peer) {
            s.timing.matched_at(revision, now)
        } else {
            None
        };
        crate::doctor::sample_display(
            &self.node,
            peer,
            link,
            now,
            crate::doctor::Observation {
                opened: s.opened,
                epoch,
                revision,
                encoder: s.metrics.encoder,
                viewer: s.metrics.viewer,
                matched,
            },
        );
    }

    pub(super) fn measure_source(&mut self) {
        let Some(session) = self.session.as_mut() else { return };
        let view = &session.view;
        if !visible(view) || session.resizing || lock(&self.handle.snapshot).input_blocked(&view.id) {
            return;
        }
        let Some(sender) = session.sender.as_ref() else { return };
        if let Some(sample) = sender
            .encoder_sample()
            .filter(|s| s.revision == view.geometry.revision && s.valid())
        {
            session.metrics.encoder = Some((Instant::now(), sample));
            let _ = self.streams.send_encoder(view.peer, &view.id, sample);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_is_directional_revision_bound_and_never_relabels_an_old_picture() {
        let mut view = placeholder(DeviceId([4; 32]), "b".repeat(32), "Mac", WindowDirection::Source);
        view.state = WindowState::Ready;
        view.workspace = Some(DisplayWorkspace {
            enhanced: true,
            ..Default::default()
        });
        let now = Instant::now();
        let mut metrics = Measurements::default();
        let viewer = ViewerSample {
            revision: 1,
            presented_fps_x10: 599,
            decode_us: Some(7300),
            delivery: Some(DeliverySample {
                receive_us: Some(1_000),
                queue_us: Some(0),
                queue_max_us: Some(0),
                refresh_hz: Some(120),
                ..Default::default()
            }),
            ..Default::default()
        };
        let playback = Action::Playback {
            id: view.id.clone(),
            sample: viewer,
        };
        let encoded = EncoderSample {
            revision: 1,
            sent_fps_x10: 601,
            target_fps: 60,
            capture: Some(CaptureSample {
                panel_hz: Some(60),
                fresh_fps_x10: 599,
                submitted_fps_x10: 597,
                repeat_fps_x10: 4,
                ..Default::default()
            }),
            ..Default::default()
        };
        let encoder = Action::Encoder {
            id: view.id.clone(),
            sample: encoded,
        };
        metrics.remote(&view, encoder.clone(), now);
        metrics.remote(
            &view,
            Action::Playback {
                id: "c".repeat(32),
                sample: viewer,
            },
            now,
        );
        assert_eq!(metrics.current(&view, now), DisplayPerformance::default());
        metrics.remote(&view, playback.clone(), now);
        assert_eq!(metrics.current(&view, now).viewer, Some(viewer));
        assert!(metrics.current(&view, now + MEASUREMENT_LIFETIME).viewer.is_none());
        let mut session = Session::new(view.clone(), false);
        session.metrics.remote(&session.view, playback.clone(), now);
        let resolution = session.view.workspace.as_ref().unwrap().resolution;
        session.observe_viewer(false, resolution);
        session.metrics.remote(&session.view, playback.clone(), now);
        session.observe_viewer(true, resolution);
        assert!(session.metrics.current(&session.view, now).viewer.is_none());
        let legacy = ViewerSample {
            delivery: None,
            ..viewer
        };
        metrics.remote(
            &view,
            Action::Playback {
                id: view.id.clone(),
                sample: legacy,
            },
            now,
        );
        assert_eq!(metrics.current(&view, now).viewer, Some(legacy));
        view.geometry.revision += 1;
        metrics.remote(&view, playback.clone(), now);
        assert!(metrics.current(&view, now).viewer.is_none());
        let mut metrics = Measurements::default();
        view.direction = WindowDirection::Viewer;
        view.geometry.revision = 1;
        metrics.remote(&view, playback, now);
        assert!(metrics.current(&view, now).viewer.is_none());
        view.workspace.as_mut().unwrap().enhanced = false;
        metrics.remote(&view, encoder.clone(), now);
        view.workspace.as_mut().unwrap().enhanced = true;
        assert!(metrics.current(&view, now).encoder.is_none());
        metrics.remote(&view, encoder.clone(), now);
        assert_eq!(metrics.current(&view, now).encoder, Some(encoded));
        assert!(metrics.current(&view, now + MEASUREMENT_LIFETIME).encoder.is_none());
        view.workspace.as_mut().unwrap().visible = false;
        assert_eq!(metrics.current(&view, now), DisplayPerformance::default());
        view.workspace.as_mut().unwrap().visible = true;
        view.geometry.revision += 1;
        assert!(metrics.current(&view, now).encoder.is_none());
        let resized = EncoderSample {
            revision: view.geometry.revision,
            capture: None,
            ..encoded
        };
        metrics.remote(
            &view,
            Action::Encoder {
                id: view.id.clone(),
                sample: resized,
            },
            now,
        );
        metrics.remote(&view, encoder, now);
        assert_eq!(metrics.current(&view, now).encoder, Some(resized));
    }

    #[test]
    fn network_polls_consume_distinct_pongs_and_disjoint_packet_deltas() {
        let start = Instant::now();
        let mut window = None;
        let mut sample = |ms, pong, sent, lost| {
            NetworkWindow::sample(
                &mut window,
                (LinkId(42), 1, 1),
                start + Duration::from_millis(ms),
                Some(start + Duration::from_millis(pong)),
                Some(80),
                PacketCount { sent, lost },
            )
        };
        assert_eq!(sample(0, 0, 90_000, 6000), (None, None));
        assert_eq!(sample(200, 0, 90_002, 6001), (None, None));
        assert_eq!(sample(400, 0, 90_002, 6002), (None, None));
        assert_eq!(sample(600, 500, 90_002, 6002), (Some(80), None));
        assert_eq!(sample(800, 500, 90_002, 6003), (None, None));
        assert_eq!(sample(1000, 1000, 90_100, 6003), (Some(80), Some(3.)));
        assert_eq!(sample(1200, 500, 90_200, 6003), (None, Some(0.)));
        assert_eq!(sample(1400, 1000, 90_200, 6003), (None, None));
        assert_eq!(sample(1600, 1500, 3, 0), (None, None));
        assert_eq!(sample(1800, 1500, 103, 2), (None, Some(2.)));
        assert_eq!(sample(4000, 2000, 300, 100), (None, None));
        assert_eq!(sample(4200, 2500, 300, 100), (None, None));
    }

    #[test]
    fn playback_evidence_is_consumed_once_on_its_route_and_expires_before_the_panel() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut window = None;
        let poll = |window: &mut Option<NetworkWindow>, ms, link| {
            NetworkWindow::sample(
                window,
                (LinkId(link), 1, 7),
                at(ms),
                Some(at(ms)),
                Some(67),
                PacketCount { sent: ms, lost: 0 },
            )
        };
        let report = |ms, revision| {
            (
                at(ms),
                ViewerSample {
                    revision,
                    presented_fps_x10: 239,
                    ..Default::default()
                },
            )
        };
        poll(&mut window, 0, 1);
        let sample = report(100, 7);
        assert_eq!(poll(&mut window, 200, 1).0, Some(67));
        assert_eq!(window.as_mut().unwrap().take_viewer(Some(&sample)), Some(&sample.1));
        poll(&mut window, 700, 1);
        assert!(window.as_mut().unwrap().take_viewer(Some(&sample)).is_none());
        assert!(window.as_mut().unwrap().take_viewer(Some(&report(600, 6))).is_none());
        poll(&mut window, 1200, 1);
        assert!(window.as_mut().unwrap().take_viewer(Some(&report(250, 7))).is_none());
        assert_eq!(poll(&mut window, 1400, 2), (None, None));
        poll(&mut window, 1600, 2);
        assert!(window.as_mut().unwrap().take_viewer(Some(&report(1300, 7))).is_none());
        assert!(window.as_mut().unwrap().take_viewer(Some(&report(1550, 7))).is_some());
    }

    #[test]
    fn route_and_geometry_changes_rebaseline_even_if_counts_increase() {
        let now = Instant::now();
        let mut window = None;
        for (i, (link, route, geometry)) in [(1, 1, 1), (2, 1, 1), (2, 2, 1), (2, 2, 2)].into_iter().enumerate() {
            let at = now + Duration::from_millis(i as u64 * 200);
            let counts = PacketCount {
                sent: 100 * i as u64,
                lost: 10 * i as u64,
            };
            assert_eq!(
                NetworkWindow::sample(
                    &mut window,
                    (LinkId(link), route, geometry),
                    at,
                    Some(at),
                    Some(900),
                    counts
                ),
                (None, None)
            );
        }
    }
}
