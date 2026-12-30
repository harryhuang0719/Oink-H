//! The read side is also used to authorize native display positioning. A stop
//! or capture fault must withdraw the binding before the async cleanup runs.
use super::*;

#[derive(Debug, Default)]
pub(super) struct Snapshot {
    latest: Option<WindowSession>,
    stop_requested: bool,
    revoked: bool,
    source_requested_by_viewer: bool,
    request_revoked: bool,
    // A transport fault retires input immediately but, unlike consent
    // withdrawal, can be cleared by a new authenticated media generation.
    transport_blocked: bool,
    #[cfg(target_os = "macos")]
    pub(super) window_epoch: u64,
}

fn awaiting_picture(view: &WindowSession) -> bool {
    view.state == WindowState::Ready
        && view.geometry.rtp_timestamp.is_none()
        && view
            .workspace
            .as_ref()
            .is_some_and(|w| w.transport_epoch > 1 && w.visible)
}

impl Snapshot {
    pub(super) fn docked(&self) -> bool {
        self.latest.as_ref().is_some_and(|s| {
            s.workspace.as_ref().is_some_and(|w| {
                w.docked_to.is_some()
                    || s.state == WindowState::Reconnecting
                    || (s.state == WindowState::Connecting && w.transport_epoch > 1)
                    || awaiting_picture(s)
            })
        })
    }

    pub(super) fn sessions(&self) -> Vec<WindowSession> {
        self.latest.iter().cloned().collect()
    }

    pub(super) fn outgoing_key(&self, view: &WindowSession, negotiated: bool) -> Option<String> {
        if !negotiated
            || self.revoked
            || self.transport_blocked
            || view.state != WindowState::Ready
            || !view.display
            || view.direction != WindowDirection::Source
            || view.error.is_some()
            || !self
                .latest
                .as_ref()
                .is_some_and(|s| s.id == view.id && s.peer == view.peer && s.direction == WindowDirection::Source)
        {
            return None;
        }
        view.source_display_key.clone()
    }

    pub(super) fn publish(&mut self, view: &WindowSession, viewer_initiated: bool) -> WindowSession {
        if self.latest.as_ref().is_none_or(|s| s.id != view.id) {
            self.stop_requested = false;
            self.revoked = false;
            self.request_revoked = false;
            self.source_requested_by_viewer = viewer_initiated && view.direction == WindowDirection::Source;
        }
        let new_transport = self
            .latest
            .as_ref()
            .is_none_or(|old| old.id != view.id || recovery::epoch(old) != recovery::epoch(view));
        if new_transport {
            self.transport_blocked = false;
        }
        let mut visible = view.clone();
        if self.revoked
            || !view.display
            || view.error.is_some()
            || matches!(view.state, WindowState::Closed | WindowState::Failed)
        {
            visible.source_display_key = None;
            visible.workspace = None;
        } else if view.state != WindowState::Ready || self.transport_blocked || awaiting_picture(view) {
            visible.source_display_key = None;
            // While held, the slot stays read-only. Never expose an edit grant.
            if view.state == WindowState::Connecting
                && recovery::epoch(view) <= 1
                && let Some(workspace) = &mut visible.workspace
            {
                workspace.docked_to = None;
            }
        }
        #[cfg(target_os = "macos")]
        if self
            .latest
            .as_ref()
            .and_then(|s| s.workspace.as_ref())
            .is_some_and(|w| w.visible)
            && (new_transport || visible.workspace.as_ref().is_none_or(|w| !w.visible))
        {
            // A rapid hide/show must not reactivate a queued AX operation.
            self.window_epoch = self.window_epoch.wrapping_add(1);
        }
        self.latest = Some(visible.clone());
        visible
    }

    pub(super) fn capture_fault(&mut self, id: &str, epoch: u32, transient: bool) {
        let Some(view) = self
            .latest
            .as_mut()
            .filter(|s| s.id == id && recovery::epoch(s) == epoch)
        else {
            return;
        };
        if epoch > 0 && transient {
            view.source_display_key = None;
            self.transport_blocked = true;
        } else {
            self.revoke(id);
        }
    }

    pub(super) fn transport_current(&self, id: &str, epoch: u32) -> bool {
        !self.input_blocked(id) && self.latest.as_ref().is_some_and(|view| recovery::epoch(view) == epoch)
    }

    pub(super) fn revoked(&self) -> bool {
        self.revoked
    }
    pub(super) fn viewer_can_post(&self, peer: DeviceId, input: &WindowInput) -> bool {
        !self.input_blocked(&input.session_id)
            && self.latest.as_ref().is_some_and(|s| {
                s.direction == WindowDirection::Viewer
                    && s.state == WindowState::Ready
                    && s.peer == peer
                    && s.geometry.revision == input.geometry_revision
                    && s.geometry.rtp_timestamp.is_some()
                    && s.workspace.as_ref().is_none_or(|w| w.visible)
            })
    }

    pub(super) fn viewer_at(&self, id: &str, epoch: u32) -> bool {
        epoch > 0
            && self
                .latest
                .as_ref()
                .is_some_and(|s| s.id == id && s.direction == WindowDirection::Viewer && recovery::epoch(s) == epoch)
    }

    pub(super) fn revoke(&mut self, id: &str) {
        if let Some(view) = self.latest.as_mut().filter(|s| s.id == id) {
            view.source_display_key = None;
            view.workspace = None;
            self.revoked = true;
        }
    }

    pub(super) fn revoke_request(&mut self, peer: DeviceId) -> Option<String> {
        if !self.source_requested_by_viewer || self.request_revoked {
            return None;
        }
        let view = self.latest.as_ref().filter(|s| {
            s.peer == peer
                && matches!(
                    s.state,
                    WindowState::Connecting | WindowState::Reconnecting | WindowState::Ready
                )
        })?;
        let id = view.id.clone();
        self.request_revoked = true;
        self.revoke(&id);
        Some(id)
    }

    pub(super) fn request_revoked(&self) -> bool {
        self.request_revoked
    }

    /// A request waiting behind other owner work may not attach to a newer
    /// coordinate space, even when the session ID is retained during rejoin.
    #[cfg(target_os = "macos")]
    pub(super) fn window_generation(&self, id: &str) -> Option<(u64, u64)> {
        let view = self.latest.as_ref()?;
        let key = view.source_display_key.as_deref()?;
        self.window_authorized(id, view.peer, view.geometry.revision, key)
            .then_some((self.window_epoch, view.geometry.revision))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn window_authorized(&self, id: &str, peer: DeviceId, revision: u64, key: &str) -> bool {
        !self.revoked
            && !self.transport_blocked
            && valid_source_display_key(key)
            && self.latest.as_ref().is_some_and(|view| {
                view.id == id
                    && view.peer == peer
                    && view.display
                    && view.state == WindowState::Ready
                    && view.direction == WindowDirection::Source
                    && view.error.is_none()
                    && view.geometry.revision == revision
                    && view.geometry.rtp_timestamp.is_some()
                    && view.source_display_key.as_deref() == Some(key)
                    && view.workspace.as_ref().is_some_and(|w| w.visible)
            })
    }

    pub(super) fn input_blocked(&self, id: &str) -> bool {
        self.revoked || self.transport_blocked || self.latest.as_ref().is_none_or(|s| s.id != id)
    }

    pub(super) fn stop(&mut self, id: &str) -> ApiResult<bool> {
        let view = self
            .latest
            .as_ref()
            .filter(|s| s.id == id)
            .ok_or_else(|| state_error("Unknown window session"))?;
        if matches!(view.state, WindowState::Closed | WindowState::Failed) || self.stop_requested {
            return Ok(false);
        }
        self.stop_requested = true;
        self.revoke(id);
        Ok(true)
    }

    pub(super) fn stopping(&self, id: &str) -> bool {
        self.stop_requested && self.latest.as_ref().is_some_and(|s| s.id == id)
    }
}
