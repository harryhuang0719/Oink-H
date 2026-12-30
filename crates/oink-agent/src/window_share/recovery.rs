//! Preserve the native display, not the old transport. Both agents must
//! still own this exact session and explicitly join its next generation on
//! the same fresh direct link. No message in this module can create a view.
use super::*;
use crate::config_module::DockStatus;
use oink_foundation::GroupId;
use oink_network::link::{LinkEntry, LinkId, LinkPath, LinkState};
use tokio::time::Instant as Deadline;

mod join;
use join::{Join, Signal};

#[cfg(test)]
mod tests;
#[cfg(all(test, debug_assertions))]
mod transport_tests;

// Local upper bound, not a lease promised by the peer. Older owners can
// close earlier. A replacement link, media epoch or answer never restarts it.
const GRACE: Duration = Duration::from_secs(30);

pub(super) fn recoverable_link_loss(reason: oink_network::link::LinkLost) -> bool {
    use oink_network::link::LinkLost;
    matches!(
        reason,
        LinkLost::ConnectionLost | LinkLost::HeartbeatTimeout | LinkLost::CutoverTimeout
    )
}
const EXPIRED: &str = "display_reconnect_timeout: the original display could not reconnect in time";

pub(super) fn epoch(view: &WindowSession) -> u32 {
    view.workspace.as_ref().map_or(0, |w| w.transport_epoch)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Identity {
    group: GroupId,
    roster: [u8; 32],
    boot: Boot,
}

#[derive(Clone, Copy)]
struct Binding {
    identity: Identity,
    link: LinkId,
    explicit_ack: bool,
}

impl Binding {
    fn check_replacement(&self, entry: &LinkEntry, viewer_initiated: bool) -> Result<(), &'static str> {
        if entry.peer != self.identity.boot.device_id
            || entry.peer_boot != self.identity.boot
            || entry.path != LinkPath::Direct
        {
            return Err(request::INTERRUPTED);
        }
        if (self.explicit_ack && !entry.agreement.contains(REJOIN_ACK_CAPABILITY))
            || (viewer_initiated && !entry.agreement.contains(DISPLAY_REQUEST_CAPABILITY))
        {
            return Err(request::UNSUPPORTED);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Progress {
    DirectLink,
    PeerReceipt,
    Offer,
    Capture,
    Answer,
    Picture,
}

/// A receipt is valid only on the very link on which we saw it. Deadlines
/// survive further link flaps, even if SDP has already been exchanged.
struct Hold {
    expires: Deadline,
    join: Join,
    negotiating: Option<LinkId>,
    source_confirmed: bool,
    progress: Progress,
}

impl Hold {
    fn new(expires: Deadline, direction: WindowDirection, explicit_ack: bool) -> Self {
        Self {
            expires,
            join: Join::new(direction, explicit_ack),
            negotiating: None,
            source_confirmed: false,
            progress: Progress::DirectLink,
        }
    }
    fn agreed(&self, link: LinkId, now: Deadline) -> bool {
        now < self.expires && self.join.agreed(link)
    }
    fn exchange(&mut self, link: LinkId, now: Deadline, id: &str, epoch: u32, mut post: impl FnMut(&Action) -> bool) {
        if now >= self.expires || self.negotiating.is_some() {
            return;
        }
        let Some(signal) = self.join.next(link, now) else {
            return;
        };
        let id = id.to_owned();
        let action = match signal {
            Signal::Rejoin => Action::Rejoin { id, epoch },
            Signal::Ack => Action::RejoinAck { id, epoch },
        };
        if post(&action) {
            self.join.posted(signal);
        }
    }
    fn advance(&mut self, progress: Progress) {
        if self.progress != progress {
            self.progress = progress;
            tracing::info!(
                ?progress,
                remaining_ms = self.expires.saturating_duration_since(Deadline::now()).as_millis(),
                "extended display recovery progress"
            );
        }
    }
    fn wake(&self) -> Deadline {
        self.join
            .retry_at
            .filter(|_| self.negotiating.is_none())
            .map_or(self.expires, |at| at.min(self.expires))
    }
    fn requires_new_epoch(&self, direction: WindowDirection) -> bool {
        // Once an Ack was posted the source might already have consumed
        // it. Neither side can safely replay the one-shot SDP on a new lane.
        self.negotiating.is_some() || (direction == WindowDirection::Viewer && self.join.exchanged())
    }
    fn begin_negotiation(&mut self, link: LinkId, stage: Progress) {
        self.negotiating = Some(link);
        self.join.retry_at = None;
        self.advance(stage);
    }
}

#[derive(Default)]
pub(super) struct Recovery {
    binding: Option<Binding>,
    hold: Option<Hold>,
    pub(super) last_mode: Option<StartupMode>,
    pub(super) draining: Option<tokio::task::JoinHandle<()>>,
}

impl Recovery {
    pub(super) fn pending(&self) -> bool {
        self.hold.is_some()
    }
    pub(super) fn confirm_source(&mut self) -> bool {
        let Some(h) = &mut self.hold else { return false };
        !std::mem::replace(&mut h.source_confirmed, true)
    }
    pub(super) fn deadline(&self) -> Option<Deadline> {
        self.hold.as_ref().map(|h| h.expires)
    }
}

impl Session {
    pub(super) fn epoch(&self) -> u32 {
        epoch(&self.view)
    }

    pub(super) fn pin_transport(&mut self, node: &Node) -> ApiResult<()> {
        if self.epoch() == 0 {
            return Ok(());
        }
        let state = node.link_config()?.applied();
        let links = node.links()?.links();
        let peer = self.view.peer;
        let entry = links
            .by_peer(peer)
            .filter(|l| {
                l.state == LinkState::Ready
                    && l.path == LinkPath::Direct
                    && l.peer_boot.device_id == peer
                    && l.agreement.contains(CONTINUITY_CAPABILITY)
            })
            .ok_or_else(|| unavailable(request::INTERRUPTED))?;
        self.recovery.binding = Some(Binding {
            identity: Identity {
                group: state.group,
                roster: state.roster_digest,
                boot: entry.peer_boot,
            },
            link: entry.link,
            explicit_ack: entry.agreement.contains(REJOIN_ACK_CAPABILITY),
        });
        Ok(())
    }

    /// A disconnected peer is not permission to restart. Keep only an
    /// already negotiated workspace with an acknowledged native identity.
    fn suspend(&mut self, local: DeviceId, now: Deadline) -> Option<InputCommand> {
        let binding = self.recovery.binding?;
        if self.epoch() == 0
            || self.view.error.is_some()
            || !self.view.display
            || (self.view.state != WindowState::Ready && !self.recovery.pending())
        {
            return None;
        }
        let key = self
            .view
            .source_display_key
            .as_ref()
            .filter(|key| valid_source_display_key(key))?
            .clone();
        let expires = self.recovery.deadline().unwrap_or(now + GRACE);
        if now >= expires {
            return None;
        }
        if let Some(mode) = StartupMode::confirmed(self) {
            self.recovery.last_mode = Some(mode);
        }
        let workspace = self.view.workspace.as_mut()?;
        workspace.transport_epoch = workspace.transport_epoch.checked_add(1)?;
        self.recovery.hold = Some(Hold::new(expires, self.view.direction, binding.explicit_ack));
        self.view.state = WindowState::Reconnecting;
        self.view.offer_sdp = None;
        self.view.geometry.rtp_timestamp = None;
        self.input_active = false;
        self.drag.finish(Instant::now());
        self.metrics = Default::default();
        self.timing = Default::default();
        self.viewer_reported = false;
        if self.view.direction == WindowDirection::Viewer {
            self.viewer = None;
        }
        if let Some(task) = self.preparing.take() {
            task.abort();
        }
        let (source, viewer) = match self.view.direction {
            WindowDirection::Source => (local, self.view.peer),
            WindowDirection::Viewer => (self.view.peer, local),
        };
        Some(InputCommand::WindowShareHold {
            session_id: self.view.id.clone(),
            source,
            source_display: key,
            viewer,
            revision: self.view.geometry.revision,
            peer_boot: binding.identity.boot,
        })
    }

    fn recovery_ready(&self) -> bool {
        let Some(hold) = self.recovery.hold.as_ref() else {
            return false;
        };
        // The retained visibility predates this answer. In particular a
        // previously minimized viewer may now require a real anchored frame.
        self.view.state == WindowState::Ready
            && match self.view.direction {
                WindowDirection::Viewer => hold.source_confirmed,
                WindowDirection::Source => self.viewer_reported,
            }
            && self
                .view
                .workspace
                .as_ref()
                .is_some_and(|w| !w.visible || self.view.geometry.rtp_timestamp.is_some())
    }

    fn eligible_offer(&self, link: LinkId, epoch: u32, geometry: WindowGeometry, now: Deadline) -> bool {
        self.view.direction == WindowDirection::Viewer
            && self.view.state == WindowState::Reconnecting
            && self.epoch() == epoch
            && geometry.revision > self.view.geometry.revision
            && geometry.rtp_timestamp.is_none()
            && self.recovery.hold.as_ref().is_some_and(|h| h.agreed(link, now))
    }
}

impl Owner {
    pub(super) fn recovery_wake(&self) -> Option<Deadline> {
        self.session.as_ref()?.recovery.hold.as_ref().map(Hold::wake)
    }

    pub(super) fn recovery_deadline(&self) -> Option<Deadline> {
        self.session.as_ref().and_then(|s| s.recovery.deadline())
    }

    pub(super) fn complete_recovery(&mut self) {
        let Some(session) = self.session.as_ref() else { return };
        let Some(hold) = session.recovery.hold.as_ref() else {
            return;
        };
        if !session.recovery_ready() || !self.can_confirm() {
            return;
        }
        let Some(link) = hold.negotiating else { return };
        let elapsed_ms = GRACE
            .saturating_sub(hold.expires.saturating_duration_since(Deadline::now()))
            .as_millis();
        let session = self.session.as_mut().expect("confirmed session");
        if let Some(binding) = session.recovery.binding.as_mut() {
            binding.link = link;
        }
        session.recovery.hold = None;
        tracing::info!(
            epoch = session.epoch(),
            elapsed_ms,
            "extended display recovered on the original screen"
        );
        if session.view.direction == WindowDirection::Source && session.viewer.is_some() {
            self.resize_deadline = Some(Deadline::now() + RESIZE_SETTLE);
        }
        self.input(InputCommand::WindowShareOpening);
    }

    /// Return None while a replacement link is still exchanging current
    /// facts. A changed boot, revoked permission or replaced device is terminal.
    fn gate(&self) -> Result<Option<LinkId>, &'static str> {
        let session = self.session.as_ref().ok_or(request::INTERRUPTED)?;
        let binding = session.recovery.binding.ok_or(request::INTERRUPTED)?;
        let expected = binding.identity;
        let peer = session.view.peer;
        if session.recovery.deadline().is_some_and(|end| Deadline::now() >= end) {
            return Err(EXPIRED);
        }
        let config = self.node.link_config().map_err(|_| request::INTERRUPTED)?;
        let state = config.applied();
        if state.paused
            || state.emergency
            || (session.view.direction == WindowDirection::Viewer && request::peer_paused(&self.node, peer))
        {
            return Err(request::PAUSED);
        }
        let snapshot = lock(&self.handle.snapshot);
        if snapshot.request_revoked() {
            return Err(request::REVOKED);
        }
        if snapshot.revoked() {
            return Err(request::INTERRUPTED);
        }
        drop(snapshot);
        if state.group != expected.group
            || state.roster_digest != expected.roster
            || !config.display_member_current(peer)
            || peer != expected.boot.device_id
        {
            return Err(request::REVOKED);
        }
        if session.view.direction == WindowDirection::Source {
            if request::source_paused(&self.node) {
                return Err(request::PAUSED);
            }
            if session.viewer_initiated
                && !session.source_scope.as_ref().is_some_and(|scope| {
                    lock(&self.node.inner.config)
                        .settings
                        .display_request_scopes
                        .contains(scope)
                })
            {
                return Err(request::REVOKED);
            }
        } else if let Some(target) = session.view.workspace.as_ref().and_then(|w| w.docked_to.as_deref())
            && !self.local_viewer_display(target)
        {
            return Err(screen::IDENTITY_LOST);
        }
        let proof = match config.display_workspace_link(expected.boot) {
            Ok(link) => link,
            Err(DockStatus::Waiting) => return Ok(None),
            Err(_) => return Err(request::INTERRUPTED),
        };
        let links = self.node.links().map_err(|_| request::INTERRUPTED)?.links();
        let Some(entry) = links.by_peer(peer) else {
            return Ok(None);
        };
        binding.check_replacement(entry, session.viewer_initiated)?;
        if entry.link != proof || entry.state != LinkState::Ready || self.streams.active_link(peer) != Some(entry.link)
        {
            return Ok(None);
        }
        if !self.streams.continuity(peer) {
            // A replacement can race the multiple capability reads in W0.
            // Do not classify a disappearing link as an incompatible peer.
            return if config.display_workspace_link(expected.boot) == Ok(proof) {
                Err(request::UNSUPPORTED)
            } else {
                Ok(None)
            };
        }
        if session.view.direction == WindowDirection::Source
            && let Some(target) = session.view.workspace.as_ref().and_then(|w| w.docked_to.as_deref())
        {
            let key = session
                .view
                .source_display_key
                .as_deref()
                .ok_or(screen::IDENTITY_LOST)?;
            match config.display_dock_status(peer, key, target) {
                DockStatus::Revoked => return Err(screen::IDENTITY_LOST),
                DockStatus::Waiting => return Ok(None),
                DockStatus::Current => {}
            }
        }
        match self.access_failure() {
            Some(request::INTERRUPTED) => Ok(None),
            Some(reason) => Err(reason),
            // The dock and permission snapshots above are separate reads. A
            // seamless replacement during them must supply its own evidence.
            None if config.display_workspace_link(expected.boot) == Ok(proof) => Ok(Some(proof)),
            None => Ok(None),
        }
    }

    pub(super) fn can_confirm(&self) -> bool {
        let Some(s) = self.session.as_ref() else { return false };
        let Some(h) = &s.recovery.hold else { return true };
        matches!(self.gate(), Ok(Some(link)) if h.negotiating == Some(link)
            && lock(&self.handle.snapshot).transport_current(&s.view.id, s.epoch())
            && h.agreed(link, Deadline::now()))
    }

    pub(super) async fn terminate_or_hold(&mut self, reason: &'static str) {
        if reason == request::INTERRUPTED {
            self.transport_lost().await;
        } else {
            self.close(Some(reason.into()), true).await;
        }
    }

    /// Replacements may be delivered as LinkReady without an intervening
    /// LinkLost. Never carry media authority directly onto the new link.
    pub(super) async fn reconcile_transport(&mut self, inspect_dock: bool, loss: Option<LaneLoss>, terminal: bool) {
        let Some(session) = self.session.as_ref() else { return };
        if lock(&self.handle.snapshot).stopping(&session.view.id) {
            self.close(None, true).await;
            return;
        }
        if terminal || loss == Some(LaneLoss::Rejected) {
            self.close(Some(request::INTERRUPTED.into()), false).await;
            return;
        }
        if let Some(hold) = session.recovery.hold.as_ref() {
            if loss.is_some() {
                if hold.requires_new_epoch(session.view.direction) {
                    self.hold_desktop().await;
                } else if let Some(hold) = self.session.as_mut().and_then(|s| s.recovery.hold.as_mut()) {
                    hold.join.reset_lane();
                }
            }
            return;
        }
        if let Some(reason) = self.access_failure() {
            self.terminate_or_hold(reason).await;
            return;
        }
        if let Some(binding) = session.recovery.binding
            && self.streams.active_link(session.view.peer) != Some(binding.link)
        {
            self.transport_lost().await;
            return;
        }
        if loss.is_some() {
            // A control reader can close before N0 publishes LinkLost. Only
            // already-bound screens qualify; explicit Close stays terminal.
            self.transport_lost().await;
        } else if inspect_dock && !self.dock_current() {
            if let Some(binding) = session.recovery.binding
                && self
                    .node
                    .link_config()
                    .is_ok_and(|config| config.display_workspace_status(binding.identity.boot) == DockStatus::Waiting)
            {
                self.transport_lost().await;
            } else {
                self.close(Some(screen::IDENTITY_LOST.into()), true).await;
            }
        }
    }

    pub(super) async fn verify_answer_screen(&self) -> Result<(), String> {
        let Some(s) = self.session.as_ref() else {
            return Err(request::INTERRUPTED.into());
        };
        let screen = s.screen.clone().ok_or(screen::IDENTITY_LOST)?;
        let Some(expires) = s.recovery.deadline() else {
            return verify_screen(&screen).await;
        };
        if !self.can_confirm() {
            return Err(request::INTERRUPTED.into());
        }
        let check = s
            .layout
            .as_ref()
            .ok_or(screen::IDENTITY_LOST)?
            .recovery_inventory_check();
        let expected = s.view.geometry.rect;
        let verified = tokio::task::spawn_blocking(move || {
            if !check() {
                return Err(screen::IDENTITY_LOST.to_string());
            }
            request::verify_local_source()?;
            let panel = lock(&screen);
            panel.verify_binding()?;
            if panel.bounds()? != expected {
                return Err(screen::IDENTITY_LOST.to_string());
            }
            Ok(())
        });
        tokio::time::timeout_at(expires, verified)
            .await
            .map_err(|_| EXPIRED.to_string())?
            .map_err(|error| error.to_string())?
    }

    pub(super) async fn transport_lost(&mut self) {
        if self
            .session
            .as_ref()
            .is_some_and(|s| s.view.state == WindowState::Reconnecting && s.preparing.is_none())
        {
            return;
        }
        self.hold_desktop().await;
    }

    pub(super) async fn hold_desktop(&mut self) {
        let Some(session) = self.session.as_mut() else { return };
        let id = session.view.id.clone();
        if lock(&self.handle.snapshot).stopping(&id) {
            self.close(None, true).await;
            return;
        }
        let now = Deadline::now();
        let Some(hold) = session.suspend(self.node.id(), now) else {
            let expired = session.recovery.deadline().is_some_and(|end| now >= end);
            let reason = if expired { EXPIRED } else { request::INTERRUPTED };
            self.close(Some(reason.into()), expired).await;
            return;
        };
        tracing::info!(
            epoch = session.epoch(),
            "holding the extended desktop without media or input"
        );
        self.updates = Default::default();
        self.resize_deadline = None;
        if let Some(sender) = session.sender.take() {
            let _ = sender.set_viewer_visible(false);
            session.recovery.draining = Some(tokio::spawn(async move {
                sender.close().await;
            }));
        }
        {
            let _gate = lock(&self.handle.surface_gate);
            self.handle
                .surface_generation
                .fetch_add(1, std::sync::atomic::Ordering::AcqRel);
            self.input(InputCommand::WindowShareRelease { session_id: id });
            self.input(hold);
        }
        self.publish();
    }

    pub(super) async fn interrupted(&mut self, id: &str, epoch: u32) -> ApiResult<()> {
        let Some(s) = self.session.as_ref().filter(|s| {
            s.view.id == id && s.view.direction == WindowDirection::Viewer && epoch > 0 && epoch <= s.epoch()
        }) else {
            return Err(state_error("Retired viewer connection"));
        };
        // RTC and W0 observe loss independently. A second notice cannot
        // start another generation, stop the window or extend the deadline.
        if epoch < s.epoch() || s.view.state == WindowState::Reconnecting {
            return Ok(());
        }
        if !(s.view.state == WindowState::Ready || (s.view.state == WindowState::Connecting && s.recovery.pending()))
            || !lock(&self.handle.snapshot).viewer_at(id, epoch)
        {
            return Err(state_error("Retired viewer connection"));
        }
        self.transport_lost().await;
        Ok(())
    }

    pub(super) async fn peer_rejoin(&mut self, peer: DeviceId, epoch: u32) {
        let Some(session) = self.session.as_ref() else { return };
        if session.view.peer != peer || session.epoch() == 0 {
            return;
        }
        if session.epoch().checked_add(1) == Some(epoch)
            && (session.view.state == WindowState::Ready || session.recovery.pending())
        {
            self.hold_desktop().await;
        }
        self.join_signal(peer, epoch, Signal::Rejoin);
    }

    pub(super) fn peer_receipt(&mut self, peer: DeviceId, epoch: u32) {
        self.join_signal(peer, epoch, Signal::Ack);
    }

    fn join_signal(&mut self, peer: DeviceId, epoch: u32, signal: Signal) {
        let Some(session) = self
            .session
            .as_mut()
            .filter(|s| s.view.peer == peer && s.epoch() == epoch && s.view.state == WindowState::Reconnecting)
        else {
            return;
        };
        let Some(hold) = session
            .recovery
            .hold
            .as_mut()
            .filter(|h| h.negotiating.is_none() && Deadline::now() < h.expires)
        else {
            return;
        };
        if let Some(link) = self.streams.active_link(peer) {
            hold.join.receive(link, signal);
        }
    }

    pub(super) async fn continue_recovery(&mut self) {
        let link = match self.gate() {
            Err(reason) => {
                if let Some(s) = self.session.as_ref()
                    && let Some(h) = s.recovery.hold.as_ref()
                {
                    tracing::warn!(stage=?h.progress,epoch=s.epoch(),reason,"extended display recovery ended");
                }
                self.close(Some(reason.into()), true).await;
                return;
            }
            Ok(link) => link,
        };
        let Some(session) = self.session.as_mut() else { return };
        let epoch = session.epoch();
        let Some(hold) = session.recovery.hold.as_mut() else {
            return;
        };
        if hold.negotiating.is_some() {
            if link != hold.negotiating {
                self.hold_desktop().await;
            } else if session.view.state == WindowState::Ready {
                hold.advance(Progress::Picture);
                if session.recovery_ready() {
                    // Facts can settle between the answer's publish and this
                    // turn. Do not wait for another frame on an idle desktop.
                    self.publish();
                }
            }
            return;
        }
        let Some(link) = link else {
            // Park the retry while awaiting C0; config events and the normal
            // owner tick recheck readiness without spinning on a past timer.
            if hold.join.retry_at.is_some_and(|at| at <= Deadline::now()) {
                hold.join.retry_at = None;
            }
            hold.advance(Progress::DirectLink);
            return;
        };
        let now = Deadline::now();
        let source = session.view.direction == WindowDirection::Source;
        if !hold.agreed(link, now) || !source {
            let peer = session.view.peer;
            hold.exchange(link, now, &session.view.id, epoch, |action| {
                self.streams.send(peer, action).is_ok()
            });
        }
        if !hold.agreed(link, Deadline::now()) {
            hold.advance(Progress::PeerReceipt);
        } else if !source {
            hold.advance(Progress::Offer);
        } else {
            hold.join.retry_at = None;
            if session.resizing {
                return;
            }
            hold.begin_negotiation(link, Progress::Capture);
            if let Err(error) = self.prepare_reoffer(link) {
                if error == request::INTERRUPTED {
                    self.hold_desktop().await;
                } else {
                    self.close(Some(error.into()), true).await;
                }
            }
        }
    }

    fn prepare_reoffer(&mut self, link: LinkId) -> Result<(), &'static str> {
        let s = self.session.as_ref().ok_or(request::INTERRUPTED)?;
        let screen = s.screen.clone().ok_or(screen::IDENTITY_LOST)?;
        let inventory = s
            .layout
            .as_ref()
            .ok_or(screen::IDENTITY_LOST)?
            .recovery_inventory_check();
        let id = s.view.id.clone();
        let epoch = s.epoch();
        let peer = s.view.peer;
        let address = self
            .node
            .links()
            .ok()
            .and_then(|links| {
                links
                    .links()
                    .by_peer(peer)
                    .filter(|entry| entry.link == link)
                    .and_then(|entry| entry.remote_address)
            })
            .ok_or(request::INTERRUPTED)?;
        let start = request::SourceStart {
            node: self.node.clone(),
            peer,
            id: id.clone(),
            link,
            address,
            epoch,
            viewer_initiated: s.viewer_initiated,
        };
        let geometry = WindowGeometry {
            revision: s.view.geometry.revision.checked_add(1).ok_or(screen::IDENTITY_LOST)?,
            rtp_timestamp: None,
            ..s.view.geometry
        };
        let visible = s.view.workspace.as_ref().is_some_and(|w| w.visible);
        let fps = s.target_fps;
        let media = self.media_start(&id, epoch).map_err(|_| request::INTERRUPTED)?;
        let draining = self.session.as_mut().expect("held source").recovery.draining.take();
        let tx = self.handle.tx.clone();
        let task = tokio::spawn(async move {
            let result = async {
                if let Some(task) = draining {
                    task.await.map_err(|e| e.to_string())?;
                }
                let (display, start) = tokio::task::spawn_blocking(move || {
                    start.check()?;
                    if !inventory() {
                        return Err(screen::IDENTITY_LOST.to_string());
                    }
                    request::verify_local_source()?;
                    let panel = lock(&screen);
                    panel.verify_binding()?;
                    if panel.bounds()? != geometry.rect {
                        return Err(screen::IDENTITY_LOST.to_string());
                    }
                    Ok((panel.display_id(), start))
                })
                .await
                .map_err(|e| e.to_string())??;
                start.check()?;
                media.open(display, geometry, fps, address, visible).await
            }
            .await;
            if let Err(mpsc::error::SendError(Command::Reoffered { result: Ok(media), .. })) =
                tx.send(Command::Reoffered { id, epoch, result }).await
            {
                media.sender.close().await;
            }
        });
        let session = self.session.as_mut().expect("held source");
        session.view.geometry = geometry;
        session.preparing = Some(task);
        Ok(())
    }

    pub(super) async fn reoffered(&mut self, id: String, epoch: u32, result: Result<media::Media, String>) {
        if !self.session.as_ref().is_some_and(|s| {
            s.view.id == id
                && s.epoch() == epoch
                && s.view.state == WindowState::Reconnecting
                && s.view.direction == WindowDirection::Source
                && s.recovery.pending()
        }) {
            if let Ok(media) = result {
                media.sender.close().await;
            }
            return;
        }
        let session = self.session.as_mut().expect("held source");
        session.preparing = None;
        if !self.can_confirm() {
            if let Ok(media) = result {
                media.sender.close().await;
            }
            // This capture result was consumed. Even if C0 catches up while
            // it drains, this generation cannot produce a second offer.
            self.hold_desktop().await;
            return;
        }
        let media = match result {
            Ok(value) => value,
            Err(reason) if reason == request::INTERRUPTED || media::transient(&reason) => {
                self.hold_desktop().await;
                return;
            }
            Err(reason) => {
                self.close(Some(reason), true).await;
                return;
            }
        };
        let session = self.session.as_mut().expect("held source");
        session.sender = Some(media.sender);
        session.view.state = WindowState::Connecting;
        session
            .recovery
            .hold
            .as_mut()
            .expect("negotiated source")
            .advance(Progress::Answer);
        let action = Action::Reoffer {
            id,
            epoch,
            geometry: session.view.geometry,
            sdp: media.sdp,
        };
        if self.streams.send(session.view.peer, &action).is_err() {
            self.transport_lost().await;
            return;
        }
        self.publish();
    }

    pub(super) async fn accept_reoffer(&mut self, epoch: u32, geometry: WindowGeometry, sdp: String) {
        let Some(session) = self.session.as_ref() else { return };
        let Some(link) = self.streams.active_link(session.view.peer) else {
            return;
        };
        if !session.eligible_offer(link, epoch, geometry, Deadline::now()) {
            return;
        }
        match self.gate() {
            Ok(Some(current)) if current == link => {}
            Ok(_) => {
                // Current facts disappeared after the receipt. Never cache
                // or replay SDP, but ask for a fresh epoch when proof returns.
                self.hold_desktop().await;
                return;
            }
            Err(reason) => {
                self.close(Some(reason.into()), true).await;
                return;
            }
        }
        let session = self.session.as_mut().expect("eligible viewer");
        session
            .recovery
            .hold
            .as_mut()
            .expect("agreed")
            .begin_negotiation(link, Progress::Answer);
        session.view.geometry = geometry;
        session.view.source_window.rect = geometry.rect;
        session.view.state = WindowState::Connecting;
        session.view.offer_sdp = Some(sdp);
        self.publish();
    }
}
