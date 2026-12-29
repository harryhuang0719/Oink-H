//! W0 is a paired, capability-gated reliable control lane. Retire old input
//! and SDP on either half-close. Only transport loss permits a fresh handshake.
use super::{
    StreamModule,
    machine::{Admit, InboundOrdinal},
};
use crate::{
    config_module::ConfigModule,
    window_share::wire::{self, Action},
};
use oink_foundation::{
    DeviceId,
    window_share::{EncoderSample, ViewerSample},
};
use oink_network::link::{
    InboundLow, InboundStream, LinkId, LinkLayer, LinkLost, PostError, QueueSpec, RecvStream, SendStream, StreamClosed,
    StreamDir, StreamId,
};
use oink_protocol::{
    frame::{StreamCode, StreamKind, StreamTag},
    v1,
};
use std::{collections::HashMap, sync::Arc};

pub const KINDS: &[StreamKind] = &[StreamKind::WindowShare];

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum LaneLoss {
    Interrupted,
    Rejected,
}

impl From<StreamClosed> for LaneLoss {
    fn from(reason: StreamClosed) -> Self {
        match reason {
            StreamClosed::LinkLost
            | StreamClosed::Peer(
                StreamCode::NotReady | StreamCode::Resend | StreamCode::Cancelled | StreamCode::StaleOrdinal,
            ) => Self::Interrupted,
            StreamClosed::Local | StreamClosed::Peer(_) => Self::Rejected,
        }
    }
}

#[derive(Debug)]
struct Peer {
    link: LinkId,
    ordinal: u32,
    inbound: InboundOrdinal,
    tx: Option<SendStream>,
    rx: Option<RecvStream>,
}
#[derive(Debug)]
pub(crate) struct WindowStreams {
    links: LinkLayer,
    config: ConfigModule,
    peers: HashMap<DeviceId, Peer>,
    wake: Arc<tokio::sync::Notify>,
    closed: Vec<(DeviceId, LaneLoss)>,
    paused: bool,
}
impl WindowStreams {
    pub fn new(links: LinkLayer, config: ConfigModule) -> Self {
        Self {
            paused: config.applied().paused,
            links,
            config,
            peers: HashMap::new(),
            wake: Default::default(),
            closed: Vec::new(),
        }
    }
    pub fn wake(&self) -> Arc<tokio::sync::Notify> {
        self.wake.clone()
    }
    /// Check the exact live W0 link, not just the device. An earlier agreement,
    /// a relayed path or the legacy single-window capability cannot carry video.
    fn agreed(&self, peer: DeviceId, capability: Option<&str>) -> bool {
        let Some(state) = self.peers.get(&peer) else {
            return false;
        };
        self.config.display_member_current(peer)
            && self.links.links().by_peer(peer).is_some_and(|entry| {
                entry.link == state.link
                    && entry.state == oink_network::link::LinkState::Ready
                    && entry.path == oink_network::link::LinkPath::Direct
                    && entry.remote_address.is_some()
                    && entry.agreement.contains(oink_foundation::window_share::CAPABILITY)
                    && entry
                        .agreement
                        .contains(oink_foundation::window_share::DISPLAY_CAPABILITY)
                    && capability.is_none_or(|extra| entry.agreement.contains(extra))
            })
    }
    fn extends(&self, peer: DeviceId) -> bool {
        self.agreed(peer, None)
    }
    fn member_on(&self, peer: DeviceId, os: &str) -> bool {
        !self.paused
            && self.extends(peer)
            && self
                .config
                .members()
                .members
                .iter()
                .any(|m| !m.is_self && m.device == peer && m.online && m.os == os)
    }
    pub fn viewer_peer(&self, peer: DeviceId) -> bool {
        cfg!(target_os = "macos") && self.member_on(peer, "windows")
    }
    pub fn source_peer(&self, peer: DeviceId) -> bool {
        cfg!(windows) && self.member_on(peer, "macos")
    }
    pub fn display_refresh(&self, peer: DeviceId) -> bool {
        self.agreed(peer, Some(oink_foundation::window_share::REFRESH_CAPABILITY))
    }
    pub fn display_key(&self, peer: DeviceId) -> bool {
        self.agreed(peer, Some(oink_foundation::window_share::DISPLAY_KEY_CAPABILITY))
    }
    pub fn workspace(&self, peer: DeviceId) -> bool {
        !self.paused
            && self.display_key(peer)
            && self.agreed(peer, Some(oink_foundation::window_share::WORKSPACE_CAPABILITY))
    }
    fn adaptive(&self, peer: DeviceId) -> bool {
        self.workspace(peer)
            && self.display_refresh(peer)
            && self.flexible_video(peer)
            && self.agreed(peer, Some(oink_foundation::window_share::ADAPTIVE_DISPLAY_CAPABILITY))
    }
    fn capture_cadence(&self, peer: DeviceId) -> bool {
        self.agreed(peer, Some(oink_foundation::window_share::CAPTURE_CADENCE_CAPABILITY))
    }
    fn delivery(&self, peer: DeviceId) -> bool {
        self.agreed(peer, Some(oink_foundation::window_share::DELIVERY_CAPABILITY))
    }
    pub fn continuity(&self, peer: DeviceId) -> bool {
        self.adaptive(peer) && self.agreed(peer, Some(oink_foundation::window_share::CONTINUITY_CAPABILITY))
    }
    pub fn timing_diagnostics(&self, peer: DeviceId) -> bool {
        self.continuity(peer) && self.agreed(peer, Some(oink_foundation::window_share::TIMING_DIAGNOSTICS_CAPABILITY))
    }
    pub fn rejoin_ack(&self, peer: DeviceId) -> bool {
        self.continuity(peer) && self.agreed(peer, Some(oink_foundation::window_share::REJOIN_ACK_CAPABILITY))
    }
    pub fn active_link(&self, peer: DeviceId) -> Option<LinkId> {
        self.peers.get(&peer).map(|state| state.link)
    }
    pub fn workspace_state(&self, peer: DeviceId) -> Option<oink_foundation::window_share::DisplayWorkspace> {
        self.workspace(peer)
            .then(|| oink_foundation::window_share::DisplayWorkspace {
                enhanced: self.adaptive(peer),
                transport_epoch: u32::from(self.continuity(peer)),
                ..Default::default()
            })
    }
    pub fn display_request(&self, peer: DeviceId) -> bool {
        !self.paused && self.agreed(peer, Some(oink_foundation::window_share::DISPLAY_REQUEST_CAPABILITY))
    }
    pub fn display_source(&self, peer: DeviceId) -> bool {
        self.source_peer(peer) && self.display_request(peer)
    }
    pub fn display_sources(&self) -> Vec<DeviceId> {
        self.peers.keys().copied().filter(|p| self.display_source(*p)).collect()
    }
    fn permits(&self, peer: DeviceId, action: &Action) -> bool {
        match action {
            Action::RequestDisplay { .. } => self.display_request(peer),
            Action::Control { .. } | Action::ViewerState { .. } | Action::Dock { .. } => self.workspace(peer),
            Action::Encoder { sample, .. } => {
                self.adaptive(peer) && (sample.capture.is_none() || self.capture_cadence(peer))
            }
            Action::Playback { sample, .. } => {
                self.adaptive(peer) && (sample.delivery.is_none() || self.delivery(peer))
            }
            Action::RejoinAck { .. } => self.rejoin_ack(peer),
            Action::Trace { trace, .. } if trace.requires_diagnostics() => self.timing_diagnostics(peer),
            Action::Rejoin { .. } | Action::Reoffer { .. } | Action::Reanswer { .. } | Action::Trace { .. } => {
                self.continuity(peer)
            }
            Action::Geometry {
                source_display_key: Some(_),
                ..
            } => self.display_key(peer),
            _ => self.extends(peer),
        }
    }
    pub fn flexible_video(&self, peer: DeviceId) -> bool {
        self.agreed(peer, Some(oink_foundation::window_share::FLEXIBLE_VIDEO_CAPABILITY))
    }
    /// Peers that can show this Mac's extended display.
    pub fn display_peers(&self) -> Vec<DeviceId> {
        self.peers.keys().copied().filter(|p| self.viewer_peer(*p)).collect()
    }
    /// Older adaptive viewers reject unknown fields. Downgrade only the wire
    /// copy, using this link's agreement rather than the initial session's.
    pub fn send_encoder(&mut self, peer: DeviceId, id: &str, mut sample: EncoderSample) -> Result<(), PostError> {
        if sample.capture.is_some() && !self.capture_cadence(peer) {
            sample.capture = None;
        }
        self.send(
            peer,
            &Action::Encoder {
                id: id.to_owned(),
                sample,
            },
        )
    }
    /// Retain native measurements locally even when the paired source only
    /// understands the original adaptive playback fields.
    pub fn send_playback(&mut self, peer: DeviceId, id: String, mut sample: ViewerSample) -> Result<(), PostError> {
        if sample.delivery.is_some() && !self.delivery(peer) {
            sample.delivery = None;
        }
        self.send(peer, &Action::Playback { id, sample })
    }
    pub fn send(&mut self, peer: DeviceId, action: &Action) -> Result<(), PostError> {
        if self.paused || !self.permits(peer, action) {
            return Err(PostError::Closed);
        }
        // A sample must never open its own session, queue behind a drag, or
        // retire a healthy input path under backpressure. Drop it instead.
        if action.measurement()
            && self
                .peers
                .get(&peer)
                .and_then(|p| p.tx.as_ref())
                .is_none_or(|tx| tx.oldest_pending().is_some())
        {
            return Err(PostError::Full);
        }
        let bytes = v1::frame::encode(
            &wire::encode(action).map_err(|_| PostError::TooLarge)?,
            v1::limits::RELIABLE_FRAME,
        )
        .map_err(|_| PostError::TooLarge)?;
        let state = self.peers.get_mut(&peer).ok_or(PostError::Closed)?;
        if state.tx.is_none() {
            state.ordinal = state.ordinal.checked_add(1).ok_or(PostError::Closed)?;
            let (tx, _) = self
                .links
                .open_stream(
                    state.link,
                    StreamKind::WindowShare.priority(),
                    StreamTag {
                        kind: StreamKind::WindowShare,
                        ordinal: state.ordinal,
                    },
                    QueueSpec::reliable(StreamKind::WindowShare).0,
                    None,
                )
                .map_err(|_| PostError::Closed)?;
            state.tx = Some(tx);
        }
        let result = state.tx.as_ref().ok_or(PostError::Closed)?.post(bytes);
        if action.measurement() && result == Err(PostError::Full) {
            return result;
        }
        if result.is_err() {
            if let Some(tx) = state.tx.take() {
                self.links.close_stream(tx.id(), StreamCode::Cancelled);
            }
            self.closed.push((
                peer,
                if result == Err(PostError::TooLarge) {
                    LaneLoss::Rejected
                } else {
                    LaneLoss::Interrupted
                },
            ));
        }
        result
    }
    pub fn poll(&mut self) -> Vec<(DeviceId, Action)> {
        let mut delivered = Vec::new();
        for (&peer, state) in &mut self.peers {
            let mut fault = None;
            if let Some(rx) = state.rx.as_mut() {
                // A busy peer must not starve stop, revocation, or link events.
                for index in 0..32 {
                    match rx.take() {
                        Ok(Some(bytes)) => match super::wire::decode(
                            &self.links,
                            state.link,
                            StreamKind::WindowShare,
                            &bytes,
                            wire::decode,
                        ) {
                            Ok(action) if !self.paused => delivered.push((peer, action)),
                            Ok(_) => {}
                            Err(code) => {
                                fault = Some((rx.id(), code));
                                break;
                            }
                        },
                        Ok(None) => break,
                        // A queue observes teardown before its module event.
                        // Preserve the handle until StreamClosed/LinkLost so
                        // its actual reason, not a guessed Cancelled, wins.
                        Err(_) => break,
                    }
                    if index == 31 {
                        self.wake.notify_one();
                    }
                }
            }
            if let Some((id, code)) = fault {
                self.links.close_stream(id, code);
                state.rx = None;
                self.closed.push((peer, LaneLoss::Rejected));
                delivered.retain(|(p, _)| *p != peer);
            }
        }
        // Optional fields live inside the opaque W0 record, outside the v1
        // decoder. Check its negotiated extensions on this exact live link.
        delivered.retain(|(peer, action)| self.permits(*peer, action));
        delivered
    }
    /// A single session can own W0. Consume all lane events even while idle,
    /// and never downgrade a protocol rejection to a transient interruption.
    pub fn take_loss(&mut self, peer: Option<DeviceId>) -> Option<LaneLoss> {
        self.closed
            .drain(..)
            .filter_map(|(id, loss)| (Some(id) == peer).then_some(loss))
            .max()
    }
}
impl StreamModule for WindowStreams {
    const KINDS: &'static [StreamKind] = KINDS;
    fn link_ready(&mut self, link: LinkId, peer: DeviceId) {
        if let Some(current) = self.peers.get(&peer) {
            if current.link == link {
                return;
            }
            self.closed.push((peer, LaneLoss::Interrupted));
        }
        self.peers.insert(
            peer,
            Peer {
                link,
                ordinal: 0,
                inbound: Default::default(),
                tx: None,
                rx: None,
            },
        );
    }
    fn link_lost(&mut self, link: LinkId, peer: DeviceId, _: LinkLost) {
        if self.peers.get(&peer).is_some_and(|p| p.link == link) {
            self.peers.remove(&peer);
            self.closed.push((peer, LaneLoss::Interrupted));
        }
    }
    fn inbound(&mut self, stream: InboundStream) {
        if stream.tag.kind != StreamKind::WindowShare {
            stream.reject(StreamCode::Unsupported);
            return;
        }
        // Admission and module readiness are distinct events. An early W0
        // opening is not evidence that the paired app lacks this capability.
        if self.active_link(stream.peer) != Some(stream.link)
            || self
                .links
                .links()
                .by_peer(stream.peer)
                .is_none_or(|l| l.state != oink_network::link::LinkState::Ready || l.link != stream.link)
        {
            stream.reject(StreamCode::NotReady);
            return;
        }
        if !self.extends(stream.peer) {
            stream.reject(StreamCode::Unsupported);
            return;
        }
        let state = self.peers.get_mut(&stream.peer).expect("checked W0 owner");
        if matches!(state.inbound.admit(stream.tag.ordinal), Admit::Stale) {
            stream.reject(StreamCode::StaleOrdinal);
            return;
        }
        if let Some(old) = state.rx.take() {
            self.links.close_stream(old.id(), StreamCode::Cancelled);
            self.closed.push((stream.peer, LaneLoss::Interrupted));
        }
        let (mut rx, _) = stream.accept(
            QueueSpec::reliable(StreamKind::WindowShare).1,
            QueueSpec::datagram(StreamKind::WindowShare),
        );
        let wake = self.wake.clone();
        rx.set_wake(Arc::new(move || wake.notify_one()));
        self.wake.notify_one();
        state.rx = Some(rx);
    }
    fn inbound_low(&mut self, mut operation: InboundLow) {
        operation.stream.cancel();
    }
    fn stream_closed(&mut self, stream: StreamId, reason: StreamClosed) {
        let Some((peer, state)) = self.peers.iter_mut().find(|(_, p)| p.link == stream.link) else {
            return;
        };
        let matched = match stream.dir {
            StreamDir::In if state.rx.as_ref().is_some_and(|s| s.id() == stream) => {
                state.rx = None;
                true
            }
            StreamDir::Out if state.tx.as_ref().is_some_and(|s| s.id() == stream) => {
                state.tx = None;
                true
            }
            _ => false,
        };
        if matched {
            self.closed.push((*peer, reason.into()));
        }
    }
    fn pause_changed(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        if paused {
            for (&peer, state) in &mut self.peers {
                if let Some(tx) = state.tx.take() {
                    self.links.close_stream(tx.id(), StreamCode::Cancelled);
                }
                self.closed.push((peer, LaneLoss::Rejected));
            }
        }
    }
    fn facts_changed(&mut self, peer: DeviceId, capabilities_changed: bool) {
        if capabilities_changed && !self.extends(peer) {
            self.closed.push((peer, LaneLoss::Interrupted));
        }
    }
}
impl Drop for WindowStreams {
    fn drop(&mut self) {
        for state in self.peers.values_mut() {
            for stream in [state.tx.take().map(|s| s.id()), state.rx.take().map(|s| s.id())]
                .into_iter()
                .flatten()
            {
                self.links.close_stream(stream, StreamCode::Cancelled);
            }
        }
    }
}
