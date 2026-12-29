//! Management-only work. Accessibility can block; no display transaction,
//! snapshot mutex or input command is held across a window operation.
use super::*;
use oink_network::link::{LinkId, LinkPath, LinkState};
use windows::Windows;

pub(super) struct LocalWindows {
    tools: Arc<Windows>,
    worker: Option<tokio::task::JoinHandle<()>>,
    restored: bool,
}

impl LocalWindows {
    pub(super) fn new(node: &Node, scope: String, local: bool, display: u32) -> Self {
        Self {
            tools: Arc::new(Windows::new(node, scope, local, display)),
            worker: None,
            restored: false,
        }
    }

    pub(super) fn busy(&self) -> bool {
        self.worker.as_ref().is_some_and(|job| !job.is_finished())
    }

    /// Blocking workers cannot be aborted. The owner revoked the lease before
    /// shutting down video. Drain the worker before returning any windows.
    pub(super) async fn retire(self, screen: &Arc<Mutex<ExtendedScreen>>, rect: WindowRect) {
        if let Some(worker) = self.worker {
            let _ = worker.await;
        }
        let screen = Arc::clone(screen);
        let _ = tokio::task::spawn_blocking(move || {
            if lock(&screen).verify_binding().is_ok() {
                self.tools.finish(rect);
            }
        })
        .await;
    }
}

/// This never crosses the wire. A late job cannot move a user's window
/// after minimize, a key change, permission withdrawal or a new session.
struct Lease {
    node: Node,
    snapshot: Arc<Mutex<Snapshot>>,
    id: String,
    peer: DeviceId,
    link: LinkId,
    revision: u64,
    epoch: u64,
    key: String,
    viewer_initiated: bool,
}

impl Lease {
    fn active(&self) -> bool {
        let published = {
            let snapshot = lock(&self.snapshot);
            snapshot.window_epoch == self.epoch
                && snapshot.window_authorized(&self.id, self.peer, self.revision, &self.key)
        };
        published
            && !request::source_paused(&self.node)
            && self
                .node
                .link_config()
                .is_ok_and(|g| g.display_member_current(self.peer))
            && self.node.links().is_ok_and(|links| {
                links.links().by_peer(self.peer).is_some_and(|link| {
                    link.link == self.link && link.state == LinkState::Ready && link.path == LinkPath::Direct
                })
            })
            && (!self.viewer_initiated || self.node.allows_display_request(self.peer))
    }
}

impl Owner {
    /// Called only on a local request or the once-per-session restore tick.
    fn window_lease(&self, id: &str) -> Option<Lease> {
        let session = self.workspace_session(id, true)?;
        let view = &session.view;
        if view.direction != WindowDirection::Source
            || !view.workspace.as_ref()?.visible
            || view.geometry.rtp_timestamp.is_none()
            || session.resizing
            || session.local_windows.as_ref()?.busy()
            || !self.dock_current()
        {
            return None;
        }
        Some(Lease {
            node: self.node.clone(),
            snapshot: self.handle.snapshot.clone(),
            id: view.id.clone(),
            peer: view.peer,
            link: self.node.links().ok()?.links().by_peer(view.peer)?.link,
            revision: view.geometry.revision,
            epoch: lock(&self.handle.snapshot).window_epoch,
            key: view.source_display_key.clone()?,
            viewer_initiated: session.viewer_initiated,
        })
    }

    pub(super) fn move_active(&mut self, id: &str, reply: Reply<WindowTransfer>) {
        let Some(lease) = self.window_lease(id) else {
            let _ = reply.send(Err(state_error("The extended Mac desktop is no longer available")));
            return;
        };
        let session = self.session.as_mut().expect("live lease");
        let windows = session.local_windows.as_mut().expect("Mac window owner");
        let tools = Arc::clone(&windows.tools);
        let rect = session.view.geometry.rect;
        windows.worker = Some(tokio::task::spawn_blocking(move || {
            let _ = reply.send(tools.toggle(rect, || lease.active()));
        }));
    }

    /// Do not restore onto the placeholder display, into an unconfirmed
    /// viewer or during a Follow resize. A remote start only records homes.
    pub(super) fn restore_windows(&mut self) {
        let Some(session) = self.session.as_ref() else { return };
        if self.resize_deadline.is_some()
            || session.local_windows.as_ref().is_none_or(|w| w.restored)
            || StartupMode::confirmed(session).is_none()
        {
            return;
        }
        let Some(lease) = self.window_lease(&session.view.id) else {
            return;
        };
        let session = self.session.as_mut().expect("live lease");
        let windows = session.local_windows.as_mut().expect("Mac window owner");
        let tools = Arc::clone(&windows.tools);
        let rect = session.view.geometry.rect;
        windows.restored = true;
        windows.worker = Some(tokio::task::spawn_blocking(move || {
            tools.restore(rect, || lease.active())
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_move_loses_authority_on_hide_resize_scope_change_or_stop() {
        let peer = DeviceId([4; 32]);
        let key = "7330608A-B103-4CCA-B6F9-47E5F9F153BC";
        let mut view = placeholder(peer, "a".repeat(32), "Mac", WindowDirection::Source);
        view.state = WindowState::Ready;
        view.workspace = Some(DisplayWorkspace::default());
        view.source_display_key = Some(key.into());
        let mut snapshot = Snapshot::default();
        let allowed = |s: &Snapshot| s.window_authorized(&"a".repeat(32), peer, 1, key);
        snapshot.publish(&view, false);
        assert!(!allowed(&snapshot), "no picture yet");
        view.geometry.rtp_timestamp = Some(34);
        snapshot.publish(&view, false);
        assert!(allowed(&snapshot));
        assert!(!snapshot.window_authorized(&view.id, DeviceId([3; 32]), 1, key));
        assert!(!snapshot.window_authorized(&view.id, peer, 1, "external"));
        let queued = snapshot.window_epoch;
        view.workspace.as_mut().unwrap().visible = false;
        snapshot.publish(&view, false);
        assert!(!allowed(&snapshot));
        view.workspace.as_mut().unwrap().visible = true;
        snapshot.publish(&view, false);
        assert_ne!(
            queued, snapshot.window_epoch,
            "an older job stays revoked on fast return"
        );
        assert!(allowed(&snapshot));
        view.geometry.revision = 2;
        snapshot.publish(&view, false);
        assert!(!allowed(&snapshot));
        view.direction = WindowDirection::Viewer;
        snapshot.publish(&view, false);
        assert!(!snapshot.window_authorized(&view.id, peer, 2, key));
        view.direction = WindowDirection::Source;
        snapshot.publish(&view, false);
        assert!(snapshot.stop(&view.id).unwrap());
        assert!(!snapshot.window_authorized(&view.id, peer, 2, key));
    }
}
