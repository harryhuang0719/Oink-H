//! Management-only work. Accessibility can block; no display transaction,
//! snapshot mutex or input command is held across a window operation.
use super::*;
use oink_network::link::{LinkId, LinkPath, LinkState};
use windows::Windows;

/// Capture the visible generation at local admission, not after the queue.
/// A click must not move the next foreground window after a long stall.
pub(super) struct Ticket {
    id: String,
    generation: (u64, u64),
    start_by: Instant,
}

pub(super) enum Job {
    Move(Reply<WindowTransfer>),
    Snap(WindowTile, Reply<WindowSnap>),
    Scenes(WindowSceneAction, Reply<WindowSceneReport>),
}

impl Job {
    fn reject(self, error: ApiError) {
        match self {
            Self::Move(reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Snap(_, reply) => {
                let _ = reply.send(Err(error));
            }
            Self::Scenes(_, reply) => {
                let _ = reply.send(Err(error));
            }
        }
    }
}

fn checked_scene(mut action: WindowSceneAction) -> ApiResult<WindowSceneAction> {
    use WindowSceneAction::*;
    match &action {
        Update { id } | Rename { id, .. } | Delete { id } | Apply { id } | ApplyByApp { id }
            if !valid_session_id(id) =>
        {
            return Err(invalid("window_scene_missing"));
        }
        Arrange { layout, tokens }
            if !layout.accepts(tokens.len())
                || tokens
                    .iter()
                    .enumerate()
                    .any(|(i, token)| !valid_session_id(token) || tokens[..i].contains(token)) =>
        {
            return Err(invalid("window_scene_selection"));
        }
        _ => {}
    }
    if let Save { name } | Rename { name, .. } = &mut action {
        if name.chars().any(char::is_control) || !valid_scene_name(name.trim()) {
            return Err(invalid("window_scene_name"));
        }
        if name.trim().len() != name.len() {
            *name = name.trim().to_owned();
        }
    }
    Ok(action)
}

impl Handle {
    fn window_request<T>(&self, id: String, make: impl FnOnce(Reply<T>) -> Job) -> ApiResult<T> {
        if !valid_session_id(&id) {
            return Err(invalid("Invalid display session"));
        }
        let generation = lock(&self.snapshot)
            .window_generation(&id)
            .ok_or_else(|| state_error("No visible Mac desktop"))?;
        let ticket = Ticket {
            id,
            generation,
            start_by: Instant::now() + Duration::from_secs(2),
        };
        self.request(|reply| Command::LocalWindow {
            ticket,
            job: make(reply),
        })
    }

    pub fn move_active(&self, id: String) -> ApiResult<WindowTransfer> {
        self.window_request(id, Job::Move)
    }

    pub fn snap_active(&self, id: String, tile: WindowTile) -> ApiResult<WindowSnap> {
        self.window_request(id, |reply| Job::Snap(tile, reply))
    }

    pub fn scenes(&self, id: String, action: WindowSceneAction) -> ApiResult<WindowSceneReport> {
        let action = checked_scene(action)?;
        self.window_request(id, |reply| Job::Scenes(action, reply))
    }
}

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
    roster: [u8; 32],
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
            && !request::peer_paused(&self.node, self.peer)
            && self
                .node
                .link_config()
                .is_ok_and(|g| g.applied().roster_digest == self.roster && g.display_member_current(self.peer))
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
        let roster = self.node.link_config().ok()?.applied().roster_digest;
        if session.source_scope.as_ref()? != &self.node.display_session_scope(view.peer)? {
            return None;
        }
        Some(Lease {
            node: self.node.clone(),
            snapshot: self.handle.snapshot.clone(),
            id: view.id.clone(),
            peer: view.peer,
            link: self.node.links().ok()?.links().by_peer(view.peer)?.link,
            roster,
            revision: view.geometry.revision,
            epoch: lock(&self.handle.snapshot).window_epoch,
            key: view.source_display_key.clone()?,
            viewer_initiated: session.viewer_initiated,
        })
    }

    pub(super) fn local_window(&mut self, ticket: Ticket, job: Job) {
        if Instant::now() > ticket.start_by
            || lock(&self.handle.snapshot).window_generation(&ticket.id) != Some(ticket.generation)
        {
            job.reject(state_error("The window request expired"));
            return;
        }
        let Some(session) = self.session.as_ref().filter(|s| s.view.id == ticket.id) else {
            job.reject(state_error("No matching display session"));
            return;
        };
        if session.viewer_initiated && matches!(job, Job::Scenes(..)) {
            // Do not reveal whether any saved workspaces exist to a remotely
            // started session. A local snap is still an explicit user action.
            if let Job::Scenes(WindowSceneAction::List, reply) = job {
                let _ = reply.send(Ok(WindowSceneReport::default()));
            } else {
                job.reject(unavailable("window_scene_local_only"));
            }
            return;
        }
        let needs_desktop = matches!(
            job,
            Job::Scenes(
                WindowSceneAction::Save { .. }
                    | WindowSceneAction::Update { .. }
                    | WindowSceneAction::Apply { .. }
                    | WindowSceneAction::ApplyByApp { .. }
                    | WindowSceneAction::Candidates {}
                    | WindowSceneAction::Arrange { .. }
                    | WindowSceneAction::Undo,
                _
            )
        );
        if self.resize_deadline.is_some()
            || session.resizing
            || session
                .local_windows
                .as_ref()
                .is_some_and(|windows| windows.busy() || (needs_desktop && !windows.restored))
        {
            job.reject(unavailable("window_scene_busy"));
            return;
        }
        let Some(lease) = self.window_lease(&ticket.id) else {
            job.reject(state_error("The extended Mac desktop is no longer available"));
            return;
        };
        let session = self.session.as_mut().expect("live lease");
        let windows = session.local_windows.as_mut().expect("Mac window owner");
        let tools = Arc::clone(&windows.tools);
        let rect = session.view.geometry.rect;
        windows.worker = Some(tokio::task::spawn_blocking(move || {
            if Instant::now() > ticket.start_by || !lease.active() {
                job.reject(state_error("The window request expired"));
                return;
            }
            let active = || lease.active();
            match job {
                Job::Move(reply) => {
                    let _ = reply.send(tools.toggle(rect, active));
                }
                Job::Snap(tile, reply) => {
                    let _ = reply.send(tools.snap(rect, tile, active));
                }
                Job::Scenes(action, reply) => {
                    let _ = reply.send(tools.scenes(rect, ticket.generation, action, active));
                }
            }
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
    fn window_scene_commands_require_exact_ids_and_valid_user_labels_before_admission() {
        use WindowSceneAction::*;
        let id = "5".repeat(32);
        assert_eq!(
            checked_scene(Save {
                name: "  研究  ".into()
            })
            .unwrap(),
            Save { name: "研究".into() }
        );
        assert_eq!(
            checked_scene(Rename {
                id: id.clone(),
                name: " Meeting ".into()
            })
            .unwrap(),
            Rename {
                id,
                name: "Meeting".into()
            }
        );
        for action in [
            Save {
                name: "\tResearch".into(),
            },
            Save { name: " ".into() },
            Save {
                name: "a\u{202e}b".into(),
            },
            Apply { id: "../state".into() },
            ApplyByApp { id: "../state".into() },
            Delete { id: "A".repeat(32) },
            Rename {
                id: "7".repeat(31),
                name: "hi".into(),
            },
            Update { id: "".into() },
        ] {
            assert!(matches!(checked_scene(action), Err(ApiError::InvalidArgument { .. })));
        }
    }

    #[test]
    fn arrangement_rejects_invalid_shapes_duplicate_or_malformed_tokens_before_admission() {
        use WindowSceneLayout::*;
        let token = |n| format!("{n:032x}");
        for layout in [Halves, Grid, Primary] {
            for n in 0..=5 {
                let accepted = match layout {
                    Halves => n == 2,
                    Grid => n == 4,
                    Primary => (2..=4).contains(&n),
                };
                let action = WindowSceneAction::Arrange {
                    layout,
                    tokens: (0..n).map(token).collect(),
                };
                assert_eq!(checked_scene(action).is_ok(), accepted);
            }
        }
        for other in [token(1), "A".repeat(32), "a".repeat(33), "1".into(), "42:1".into()] {
            let action = WindowSceneAction::Arrange {
                layout: Halves,
                tokens: vec![token(1), other],
            };
            assert!(matches!(checked_scene(action), Err(ApiError::InvalidArgument { .. })));
        }
    }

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
        let queued = snapshot.window_generation(&view.id).unwrap();
        view.workspace.as_mut().unwrap().visible = false;
        snapshot.publish(&view, false);
        assert!(!allowed(&snapshot));
        view.workspace.as_mut().unwrap().visible = true;
        snapshot.publish(&view, false);
        assert_ne!(
            Some(queued),
            snapshot.window_generation(&view.id),
            "an older job stays revoked on fast return"
        );
        assert!(allowed(&snapshot));
        let before_resize = snapshot.window_generation(&view.id).unwrap();
        view.geometry.revision = 2;
        snapshot.publish(&view, false);
        assert_ne!(snapshot.window_generation(&view.id), Some(before_resize));
        assert!(!allowed(&snapshot));
        view.direction = WindowDirection::Viewer;
        snapshot.publish(&view, false);
        assert!(!snapshot.window_authorized(&view.id, peer, 2, key));
        view.direction = WindowDirection::Source;
        snapshot.publish(&view, false);
        assert!(snapshot.stop(&view.id).unwrap());
        assert!(!snapshot.window_authorized(&view.id, peer, 2, key));
        assert!(snapshot.window_generation(&view.id).is_none());
    }
}
