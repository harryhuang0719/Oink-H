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
    packets: Option<PacketCount>,
    last_heartbeat: Option<Instant>,
}

#[derive(Clone, Copy)]
struct PacketCount {
    link: LinkId,
    sent: u64,
    lost: u64,
}

impl PacketCount {
    fn loss_since(self, previous: Self) -> Option<f64> {
        if self.link != previous.link {
            return None;
        }
        let sent = self.sent.checked_sub(previous.sent)?;
        let lost = self.lost.checked_sub(previous.lost)?;
        (sent > 0).then(|| lost.min(sent) as f64 * 100.0 / sent as f64)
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
    fn link_sample(&mut self, link: &LinkEntry) -> (Option<u32>, Option<f64>) {
        let packets = PacketCount {
            link: link.link,
            sent: link.sent_packets,
            lost: link.lost_packets,
        };
        let loss = self.packets.replace(packets).and_then(|prev| packets.loss_since(prev));
        let rtt = if link.rtt_measured_at != self.last_heartbeat {
            direct_rtt(link)
        } else {
            None
        };
        self.last_heartbeat = link.rtt_measured_at;
        (rtt, loss)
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
        if session.epoch() != 0 {
            sample.latency = session.timing.sample(session.view.geometry.revision);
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
                && sample.revision == s.view.geometry.revision
                && !lock(&self.handle.snapshot).input_blocked(&id)
        }) else {
            return Err(state_error("The viewer observation has expired"));
        };
        session.metrics.viewer = Some((Instant::now(), sample));
        // The next sample supersedes this one. Never retry across a generation.
        let _ = self.streams.send(session.view.peer, &Action::Playback { id, sample });
        Ok(())
    }

    pub(super) fn observe_performance(&mut self, action: Action) {
        if let Some(session) = self.session.as_mut()
            && !lock(&self.handle.snapshot).input_blocked(&session.view.id)
        {
            session.metrics.remote(&session.view, action, Instant::now());
        }
    }

    pub(super) fn measure_source(&mut self) {
        let Some(session) = self.session.as_mut() else { return };
        let view = &session.view;
        if view.state != WindowState::Ready
            || view.workspace.as_ref().is_some_and(|w| !w.visible)
            || lock(&self.handle.snapshot).input_blocked(&view.id)
        {
            return;
        }
        let Some(sender) = session.sender.as_ref() else { return };
        let Ok(links) = self.node.links() else { return };
        let table = links.links();
        let Some(link) = table.by_peer(view.peer) else { return };
        let (rtt, loss) = session.metrics.link_sample(link);
        sender.update_network(rtt, loss);
        if !visible(view) || session.resizing {
            return;
        }
        if let Some(sample) = sender
            .encoder_sample()
            .filter(|s| s.revision == view.geometry.revision && s.valid())
        {
            session.metrics.encoder = Some((Instant::now(), sample));
            let _ = self.streams.send(
                view.peer,
                &Action::Encoder {
                    id: view.id.clone(),
                    sample,
                },
            );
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
        metrics.remote(&view, encoder, now);
        assert_eq!(metrics.current(&view, now).encoder, Some(encoded));
        view.workspace.as_mut().unwrap().visible = false;
        assert_eq!(metrics.current(&view, now), DisplayPerformance::default());
    }

    #[test]
    fn loss_pressure_uses_current_interval_only_and_survives_counter_restart() {
        let old = PacketCount {
            link: LinkId(42),
            sent: 90_000,
            lost: 6000,
        };
        let fresh = PacketCount { sent: 90_100, ..old };
        assert_eq!(fresh.loss_since(old), Some(0.));
        assert_eq!(PacketCount { lost: 6003, ..fresh }.loss_since(old), Some(3.));
        assert_eq!(
            PacketCount {
                link: LinkId(44),
                ..fresh
            }
            .loss_since(old),
            None
        );
        assert_eq!(old.loss_since(fresh), None);
        assert_eq!(fresh.loss_since(fresh), None);
    }
}
