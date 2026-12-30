//! Optional W0 controls. The source owns the virtual monitor and its position;
//! the existing Windows viewer owns actual visibility and stream preferences.
//! Neither role can create a session, retarget a screen or infer a switch from focus.
use super::*;

impl Handle {
    pub(crate) fn docked(&self) -> bool {
        lock(&self.snapshot).docked()
    }

    pub fn control(&self, id: String, command: DisplayCommand) -> ApiResult<()> {
        if !valid_session_id(&id) {
            return Err(invalid("Invalid session"));
        }
        self.request(|reply| Command::Control { id, command, reply })
    }

    pub fn report(&self, id: String, visible: bool, resolution: DisplayResolution) -> ApiResult<()> {
        if !valid_session_id(&id) {
            return Err(invalid("Invalid session"));
        }
        self.request(|reply| Command::Report {
            id,
            visible,
            resolution,
            reply,
        })
    }
}

/// Never turn a stale/retired binding or an unrelated monitor into an input target.
pub(super) fn dock(view: &WindowSession, local: DeviceId) -> Option<DisplayDock> {
    if !view.display || view.state != WindowState::Ready || view.error.is_some() || view.peer == local {
        return None;
    }
    let workspace = view.workspace.as_ref()?;
    let viewer_display = workspace.docked_to.as_ref()?;
    let source_display = view
        .source_display_key
        .as_ref()
        .filter(|key| valid_source_display_key(key))?;
    let (source, viewer) = match view.direction {
        WindowDirection::Source => (local, view.peer),
        WindowDirection::Viewer => (view.peer, local),
    };
    Some(DisplayDock {
        session_id: view.id.clone(),
        source,
        source_display: source_display.clone(),
        viewer,
        viewer_display: viewer_display.clone(),
        visible: workspace.visible,
    })
}

impl Session {
    pub(super) fn accepts_workspace(&self, id: &str, ready: bool) -> bool {
        self.view.id == id
            && self.view.display
            && self.view.error.is_none()
            && self.view.workspace.is_some()
            && (self.view.state == WindowState::Ready
                || (!ready && self.view.state == WindowState::Connecting && !self.pending_offer()))
    }

    /// Visibility changes invalidate coalesced drag events and the source's
    /// input registration. The next valid event must establish a new route.
    pub(super) fn observe_viewer(&mut self, visible: bool, resolution: DisplayResolution) -> bool {
        let Some(workspace) = self.view.workspace.as_mut() else {
            return false;
        };
        if workspace.visible == visible && workspace.resolution == resolution {
            return false;
        }
        if workspace.visible != visible {
            self.metrics = Default::default();
            self.timing = Default::default();
        }
        if workspace.visible && !visible {
            self.drag.finish(Instant::now());
            self.input_active = false;
        }
        workspace.visible = visible;
        workspace.resolution = resolution;
        true
    }
}

impl Owner {
    pub(super) fn workspace_session(&self, id: &str, ready: bool) -> Option<&Session> {
        let session = self.session.as_ref()?;
        (session.accepts_workspace(id, ready)
            && !lock(&self.handle.snapshot).input_blocked(id)
            && self.streams.workspace(session.view.peer)
            && self.access_failure().is_none())
        .then_some(session)
    }

    pub(super) fn control(&mut self, id: String, command: DisplayCommand) -> ApiResult<()> {
        let session = self
            .workspace_session(&id, true)
            .filter(|s| !s.recovery.pending())
            .ok_or_else(|| state_error("No live display controls"))?;
        match session.view.direction {
            WindowDirection::Source => {
                let peer = session.view.peer;
                self.streams
                    .send(peer, &Action::Control { id, command })
                    .map_err(|_| unavailable(request::INTERRUPTED))
            }
            WindowDirection::Viewer => {
                self.node.emit(ApiEvent::WindowDisplayControl {
                    session_id: id,
                    command,
                });
                Ok(())
            }
        }
    }

    pub(super) fn receive_control(&self, id: String, command: DisplayCommand) {
        if self
            .workspace_session(&id, true)
            .is_some_and(|s| s.view.direction == WindowDirection::Viewer && !s.recovery.pending())
        {
            self.node.emit(ApiEvent::WindowDisplayControl {
                session_id: id,
                command,
            });
        }
    }

    /// May run before the answer if the native viewer is still attaching. In
    /// that case send the actual, most recent state just after the answer.
    pub(super) fn report(&mut self, id: &str, visible: bool, resolution: DisplayResolution) -> ApiResult<()> {
        let session = self
            .workspace_session(id, false)
            .filter(|s| s.view.direction == WindowDirection::Viewer)
            .ok_or_else(|| state_error("No active Windows viewer"))?;
        let workspace = session.view.workspace.as_ref().expect("negotiated workspace");
        let hiding = workspace.visible && !visible;
        if workspace.visible == visible && workspace.resolution == resolution {
            return Ok(());
        }
        if session.view.state == WindowState::Ready {
            let peer = session.view.peer;
            self.streams
                .send(
                    peer,
                    &Action::ViewerState {
                        id: id.into(),
                        visible,
                        resolution,
                    },
                )
                .map_err(|_| unavailable(request::INTERRUPTED))?;
        }
        self.session
            .as_mut()
            .expect("validated viewer")
            .observe_viewer(visible, resolution);
        if hiding {
            self.input(InputCommand::WindowShareRelease { session_id: id.into() });
        }
        self.publish();
        Ok(())
    }

    pub(super) fn announce_viewer_state(&mut self) -> ApiResult<()> {
        let view = &self.session.as_ref().expect("answered viewer").view;
        if let Some(workspace) = &view.workspace {
            self.streams
                .send(
                    view.peer,
                    &Action::ViewerState {
                        id: view.id.clone(),
                        visible: workspace.visible,
                        resolution: workspace.resolution,
                    },
                )
                .map_err(|_| unavailable(request::INTERRUPTED))?;
        }
        Ok(())
    }

    /// The answer and the following observation travel in order, but the SDP
    /// worker can still be finishing. Never lose a minimize during that gap.
    pub(super) fn receive_viewer_state(
        &mut self,
        id: &str,
        visible: bool,
        resolution: DisplayResolution,
    ) -> Result<(), String> {
        let Some(session) = self.workspace_session(id, false).filter(|s| {
            s.view.direction == WindowDirection::Source && (s.view.state == WindowState::Ready || s.preparing.is_some())
        }) else {
            return Ok(());
        };
        let Some(sender) = &session.sender else { return Ok(()) };
        let changed_visibility = session.view.workspace.as_ref().is_some_and(|w| w.visible != visible);
        if changed_visibility {
            if !visible {
                self.input(InputCommand::WindowShareRelease { session_id: id.into() });
            }
            sender.set_viewer_visible(visible).map_err(|error| error.to_string())?;
        }
        let session = self.session.as_mut().expect("validated source");
        let first_report = !std::mem::replace(&mut session.viewer_reported, true);
        if session.observe_viewer(visible, resolution) || (first_report && session.recovery.pending()) {
            self.publish();
        }
        Ok(())
    }

    /// Sent once after the source UUID, on the same ordered channel.
    pub(super) fn announce_dock(&mut self) -> bool {
        let view = &self.session.as_ref().expect("answered source").view;
        let Some(target) = view.workspace.as_ref().and_then(|w| w.docked_to.as_ref()) else {
            return true;
        };
        !lock(&self.handle.snapshot).input_blocked(&view.id)
            && self
                .streams
                .send(
                    view.peer,
                    &Action::Dock {
                        id: view.id.clone(),
                        viewer_display: target.clone(),
                    },
                )
                .is_ok()
    }

    pub(super) fn local_viewer_display(&self, target: &str) -> bool {
        self.node
            .link_config()
            .ok()
            .and_then(|config| config.local_facts().single_native_display().ok().flatten())
            .is_some_and(|key| key.0 == target)
    }

    pub(super) fn accept_dock(&mut self, id: &str, target: String) -> bool {
        let Some(session) = self
            .workspace_session(id, true)
            .filter(|s| s.view.direction == WindowDirection::Viewer)
        else {
            return true;
        };
        let view = &session.view;
        if view.source_display_key.is_none() || !self.local_viewer_display(&target) {
            return false;
        }
        if let Some(current) = view.workspace.as_ref().and_then(|w| w.docked_to.as_ref()) {
            return *current == target;
        }
        // A replacement can only reconfirm the original dock. An undocked
        // session must not acquire a new placement during rejoin.
        if session.epoch() > 1 {
            return false;
        }
        let workspace = self
            .session
            .as_mut()
            .and_then(|s| s.view.workspace.as_mut())
            .expect("validated viewer");
        workspace.docked_to = Some(target);
        self.publish();
        true
    }

    /// Validate native identity at configuration boundaries, not on the
    /// pointer hot path. A transient source mode change is checked on settle.
    pub(super) fn dock_current(&self) -> bool {
        let Some(session) = &self.session else { return true };
        let view = &session.view;
        let Some(target) = view.workspace.as_ref().and_then(|w| w.docked_to.as_deref()) else {
            return true;
        };
        if view.state != WindowState::Ready || session.resizing {
            return true;
        }
        let Some(source) = view.source_display_key.as_deref() else {
            return false;
        };
        match view.direction {
            WindowDirection::Source => self
                .node
                .link_config()
                .is_ok_and(|config| config.display_dock_current(view.peer, source, target)),
            WindowDirection::Viewer => self.local_viewer_display(target),
        }
    }
}
