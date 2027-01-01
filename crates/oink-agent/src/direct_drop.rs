//! Explicit file handoff. The clipboard contributes its owner policy and
//! revocation epoch only: neither native clipboard nor publication is involved.
use crate::{
    api::{AgentApi, ApiError, ApiEvent, ApiResult, DeviceKey},
    node::{Node, lock},
};
use oink_foundation::{DeviceId, GroupId, session::Boot};
use oink_network::link::{LinkId, LinkState};
use oink_protocol::v1::registry::DIRECT_DROP;
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tokio::sync::{Notify, mpsc};

mod delivery;
mod probe;
mod runtime;
mod storage;
#[cfg(all(test, debug_assertions))]
mod tests;
mod wire;
pub(crate) use runtime::start;

const MAX_ACTIVE: usize = 8;
const MAX_HISTORY: usize = 32;
const CONSENT: Duration = Duration::from_secs(300);
const RESUME: Duration = Duration::from_secs(120);
const UNAVAILABLE: &str = "drop_unavailable";
const UNSUPPORTED: &str = "drop_unsupported";
const PERMISSION: &str = "drop_permission";
const BUSY: &str = "drop_busy";
const SOURCE: &str = "drop_source";
const DESTINATION: &str = "drop_destination";
const INTEGRITY: &str = "drop_integrity";
const TIMEOUT: &str = "drop_timeout";
const CANCELLED: &str = "drop_cancelled";

type Id = [u8; 16];
type Result<T, E = &'static str> = std::result::Result<T, E>;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    List {},
    /// Native selection over the authenticated local socket. The webview
    /// policy rejects this variant even when the caller is the main window.
    Stage {
        paths: Vec<PathBuf>,
    },
    Dismiss {
        selection: String,
    },
    Send {
        selection: String,
        peer: DeviceKey,
    },
    Probe {
        peer: DeviceKey,
    },
    Accept {
        id: String,
    },
    Decline {
        id: String,
    },
    Cancel {
        id: String,
    },
    Reveal {
        id: String,
    },
    ClearFinished {},
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::List {} => "List",
            Self::Stage { .. } => "Stage",
            Self::Dismiss { .. } => "Dismiss",
            Self::Send { .. } => "Send",
            Self::Probe { .. } => "Probe",
            Self::Accept { .. } => "Accept",
            Self::Decline { .. } => "Decline",
            Self::Cancel { .. } => "Cancel",
            Self::Reveal { .. } => "Reveal",
            Self::ClearFinished {} => "ClearFinished",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Incoming,
    Outgoing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Preparing,
    Waiting,
    Transferring,
    Reconnecting,
    Ready,
    Declined,
    Failed,
    Cancelled,
}
impl Phase {
    fn terminal(self) -> bool {
        matches!(self, Self::Ready | Self::Declined | Self::Failed | Self::Cancelled)
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub peer: DeviceKey,
    pub peer_name: String,
    pub direction: Direction,
    pub phase: Phase,
    pub names: Vec<String>,
    pub done: u64,
    pub total: u64,
    pub files: u32,
    pub folders: u32,
    pub probe: bool,
    pub problem: Option<String>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Peer {
    pub device: DeviceKey,
    pub name: String,
    pub supported: bool,
    pub online: bool,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    pub id: String,
    pub names: Vec<String>,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub active: bool,
    pub can_send: bool,
    pub can_receive: bool,
    pub peers: Vec<Peer>,
    pub selections: Vec<Selection>,
    pub entries: Vec<Entry>,
}
impl fmt::Debug for Entry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DropEntry")
            .field("phase", &self.phase)
            .field("direction", &self.direction)
            .finish_non_exhaustive()
    }
}
impl fmt::Debug for Peer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DropPeer")
            .field("online", &self.online)
            .field("supported", &self.supported)
            .finish_non_exhaustive()
    }
}
impl fmt::Debug for Selection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DropSelection")
            .field("roots", &self.names.len())
            .finish_non_exhaustive()
    }
}
impl fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OinkDrop")
            .field("active", &self.active)
            .field("selections", &self.selections.len())
            .field("entries", &self.entries.len())
            .finish_non_exhaustive()
    }
}

/// The native menu and the Explorer/Finder helper may only stage, not send.
pub fn stage_paths(paths: Vec<PathBuf>) -> std::result::Result<(), String> {
    validate_paths(&paths).map_err(str::to_owned)?;
    crate::remote::RemoteApi::new(oink_foundation::paths::data_dir())
        .oink_drop(Action::Stage { paths })
        .map(|_| ())
        .map_err(|_| UNAVAILABLE.to_owned())
}

fn validate_paths(paths: &[PathBuf]) -> Result<()> {
    if paths.is_empty() || paths.len() > storage::MAX_ROOTS {
        return Err(SOURCE);
    }
    let mut remaining = 128 * 1024usize;
    for path in paths {
        let native = path
            .to_str()
            .filter(|s| path.is_absolute() && !s.contains('\0'))
            .ok_or(SOURCE)?;
        remaining = remaining.checked_sub(native.len()).ok_or(SOURCE)?;
        storage::check_name(path.file_name().and_then(|n| n.to_str()).ok_or(SOURCE)?).map_err(|_| SOURCE)?;
    }
    Ok(())
}
fn nonce() -> Result<Id> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| UNAVAILABLE)?;
    Ok(id)
}
fn ticket() -> Result<String> {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    Ok(URL_SAFE_NO_PAD.encode(nonce()?))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    group: GroupId,
    roster: [u8; 32],
    epoch: u64,
}
impl Scope {
    fn capture(node: &Node, send: bool, receive: bool) -> Result<Self> {
        let applied = node.inner.group.get().ok_or(UNAVAILABLE)?.applied();
        let (epoch, tx, rx) = node.clipboard().ok_or(UNAVAILABLE)?.drop_access();
        if node.fully_paused()
            || applied.paused
            || applied.emergency
            || (send && !tx)
            || (receive && !rx)
            || oink_foundation::maintenance::process().closed()
        {
            return Err(PERMISSION);
        }
        Ok(Self {
            group: applied.group,
            roster: applied.roster_digest,
            epoch,
        })
    }
}

/// A network path may change. A group, user grant or process may not.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Grant {
    scope: Scope,
    peer: Boot,
    direction: Direction,
    probe: bool,
}
impl Grant {
    fn new(node: &Node, peer: DeviceId, direction: Direction, probe: bool) -> Result<(Self, LinkId)> {
        let scope = Scope::capture(
            node,
            probe || direction == Direction::Outgoing,
            probe || direction == Direction::Incoming,
        )?;
        if peer == node.id()
            || !node
                .inner
                .group
                .get()
                .ok_or(UNAVAILABLE)?
                .applied()
                .members
                .contains(&peer)
        {
            return Err(PERMISSION);
        }
        let links = node.inner.links.get().ok_or(UNAVAILABLE)?.links();
        let entry = links
            .by_peer(peer)
            .filter(|l| l.state == LinkState::Ready && l.peer_boot.device_id == peer)
            .ok_or(UNAVAILABLE)?;
        if !entry.agreement.contains(DIRECT_DROP) {
            return Err(UNSUPPORTED);
        }
        Ok((
            Self {
                scope,
                peer: entry.peer_boot,
                direction,
                probe,
            },
            entry.link,
        ))
    }
    fn current(self, node: &Node) -> Result<LinkId> {
        let (now, link) = Self::new(node, self.peer.device_id, self.direction, self.probe)?;
        if self != now {
            return Err(PERMISSION);
        }
        Ok(link)
    }
    fn allowed(self, node: &Node) -> bool {
        match self.current(node) {
            Ok(_) => true,
            Err(UNAVAILABLE) => {
                Scope::capture(
                    node,
                    self.probe || self.direction == Direction::Outgoing,
                    self.probe || self.direction == Direction::Incoming,
                ) == Ok(self.scope)
            }
            Err(_) => false,
        }
    }
}

struct Staged {
    selection: Selection,
    paths: Vec<PathBuf>,
    scope: Scope,
    created: Instant,
}
struct Progress {
    row: Entry,
    updated: Instant,
    published: Option<PathBuf>,
    hidden: bool,
}
struct Job {
    grant: Grant,
    transfer: Id,
    /// Populated exactly once for outgoing work, immutable from consent on.
    offer: OnceLock<wire::Summary>,
    progress: Mutex<Progress>,
    wake: Notify,
    /// Exclusive per-transfer ownership spans a whole data operation, not a
    /// network path. A racing reconnect cannot open a second writer.
    incoming: tokio::sync::Mutex<Option<storage::Incoming>>,
}
impl Job {
    fn new(node: &Node, grant: Grant, transfer: Id, names: Vec<String>) -> Result<Arc<Self>> {
        let row = Entry {
            id: ticket()?,
            peer: grant.peer.device_id.into(),
            peer_name: node.device_name(grant.peer.device_id),
            direction: grant.direction,
            phase: Phase::Preparing,
            names,
            done: 0,
            total: 0,
            files: 0,
            folders: 0,
            probe: grant.probe,
            problem: None,
        };
        Ok(Arc::new(Self {
            grant,
            transfer,
            offer: OnceLock::new(),
            progress: Mutex::new(Progress {
                row,
                updated: Instant::now(),
                published: None,
                hidden: false,
            }),
            wake: Notify::new(),
            incoming: Default::default(),
        }))
    }
    fn describe(&self, offer: wire::Summary) -> Result<()> {
        let mut p = lock(&self.progress);
        if p.row.phase != Phase::Preparing {
            return Err(CANCELLED);
        }
        p.row.total = offer.total;
        p.row.files = offer.files;
        p.row.folders = offer.folders;
        p.row.names.clone_from(&offer.names);
        p.row.phase = Phase::Waiting;
        p.updated = Instant::now();
        self.offer.set(offer).map_err(|_| INTEGRITY)
    }
    fn phase(&self) -> Phase {
        lock(&self.progress).row.phase
    }
    fn check(&self, node: &Node, link: LinkId) -> Result<()> {
        if self.phase().terminal() {
            return Err(CANCELLED);
        }
        if self.grant.current(node)? != link {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }
    fn advance(&self, node: &Node, phase: Phase, done: Option<u64>) {
        let mut p = lock(&self.progress);
        if p.row.phase.terminal() {
            return;
        }
        let changed = p.row.phase != phase;
        if changed || done.is_some() {
            p.updated = Instant::now();
        }
        p.row.phase = phase;
        if let Some(bytes) = done {
            p.row.done = bytes;
        }
        drop(p);
        if changed {
            node.emit(ApiEvent::OinkDropChanged);
        }
    }
    fn end(&self, node: &Node, phase: Phase, problem: Option<&str>) {
        let mut p = lock(&self.progress);
        if p.row.phase.terminal() {
            return;
        }
        p.row.phase = phase;
        p.row.problem = problem.map(str::to_owned);
        if phase == Phase::Ready {
            p.row.done = p.row.total;
        }
        p.updated = Instant::now();
        drop(p);
        self.wake.notify_one();
        node.emit(ApiEvent::OinkDropChanged);
    }
}

#[derive(Default)]
struct Book {
    staged: VecDeque<Staged>,
    jobs: VecDeque<Arc<Job>>,
    probes: HashMap<DeviceId, Instant>,
}
impl Book {
    fn find(&self, id: &str) -> Result<Arc<Job>> {
        self.jobs
            .iter()
            .find(|j| {
                let p = lock(&j.progress);
                !p.hidden && p.row.id == id
            })
            .cloned()
            .ok_or(UNAVAILABLE)
    }
    fn remote(&self, grant: Grant, transfer: Id) -> Option<Arc<Job>> {
        self.jobs
            .iter()
            .find(|j| j.grant == grant && j.transfer == transfer)
            .cloned()
    }
    fn room(&self, grant: Grant) -> Result<()> {
        let mut active = 0;
        for job in self.jobs.iter().filter(|j| !j.phase().terminal()) {
            if job.grant == grant {
                return Err(BUSY);
            }
            active += 1;
        }
        if active >= MAX_ACTIVE {
            return Err(BUSY);
        }
        Ok(())
    }
    fn insert(&mut self, job: Arc<Job>) {
        self.jobs.push_front(job);
        let mut finished = 0;
        self.jobs.retain(|j| {
            if !j.phase().terminal() {
                return true;
            }
            finished += 1;
            finished <= MAX_HISTORY
        });
    }
}
#[derive(Default)]
pub(crate) struct State {
    book: Mutex<Book>,
    changed: Notify,
    tx: OnceLock<mpsc::Sender<runtime::Work>>,
}
impl State {
    fn queue(&self, work: runtime::Work) -> Result<()> {
        self.tx.get().ok_or(UNAVAILABLE)?.try_send(work).map_err(|_| BUSY)
    }
    fn snapshot(&self, node: &Node) -> Snapshot {
        let scope = Scope::capture(node, true, false).ok();
        let running = self.tx.get().is_some_and(|tx| !tx.is_closed());
        let can_send = running && scope.is_some();
        let can_receive = running && Scope::capture(node, false, true).is_ok();
        let active = can_send || can_receive;
        let links = node.inner.links.get().map(|l| l.links());
        let peers = node
            .group_members()
            .into_iter()
            .filter(|d| *d != node.id())
            .map(|device| {
                let link = links.as_ref().and_then(|l| l.by_peer(device));
                Peer {
                    device: device.into(),
                    name: node.device_name(device),
                    online: link.is_some_and(|e| e.state == LinkState::Ready),
                    supported: link.is_some_and(|e| e.agreement.contains(DIRECT_DROP)),
                }
            })
            .collect();
        let mut book = lock(&self.book);
        book.staged
            .retain(|s| Some(s.scope) == scope && s.created.elapsed() < CONSENT);
        let selections = book.staged.iter().map(|s| s.selection.clone()).collect();
        let entries = book
            .jobs
            .iter()
            .filter_map(|job| {
                let p = lock(&job.progress);
                (!p.hidden).then(|| p.row.clone())
            })
            .collect();
        Snapshot {
            active,
            can_send,
            can_receive,
            peers,
            selections,
            entries,
        }
    }
    fn issue(&self, node: &Node, action: Action) -> Result<()> {
        match action {
            Action::List {} => return Ok(()),
            Action::Stage { paths } => {
                let scope = Scope::capture(node, true, false)?;
                validate_paths(&paths)?;
                let names = paths
                    .iter()
                    .map(|p| p.file_name().unwrap().to_str().unwrap().to_owned())
                    .collect();
                let selection = Selection { id: ticket()?, names };
                let mut book = lock(&self.book);
                book.staged
                    .retain(|s| s.scope == scope && s.created.elapsed() < CONSENT);
                if book.staged.len() >= MAX_ACTIVE {
                    return Err(BUSY);
                }
                book.staged.push_front(Staged {
                    selection,
                    paths,
                    scope,
                    created: Instant::now(),
                });
                drop(book);
                self.changed.notify_one();
                node.emit(ApiEvent::ShowWindow);
            }
            Action::Dismiss { selection } => {
                lock(&self.book).staged.retain(|s| s.selection.id != selection);
            }
            Action::Send { selection, peer } => {
                let (grant, _) = Grant::new(node, peer.0, Direction::Outgoing, false)?;
                let mut book = lock(&self.book);
                book.room(grant)?;
                let index = book
                    .staged
                    .iter()
                    .position(|s| {
                        s.selection.id == selection && s.scope == grant.scope && s.created.elapsed() < CONSENT
                    })
                    .ok_or(SOURCE)?;
                let slot = self.tx.get().ok_or(UNAVAILABLE)?.try_reserve().map_err(|_| BUSY)?;
                let job = Job::new(node, grant, nonce()?, book.staged[index].selection.names.clone())?;
                let staged = book.staged.remove(index).unwrap();
                book.insert(job.clone());
                slot.send(runtime::Work::Send(job, staged.paths));
            }
            Action::Probe { peer } => {
                let (grant, _) = Grant::new(node, peer.0, Direction::Outgoing, true)?;
                let job = Job::new(node, grant, nonce()?, Vec::new())?;
                let mut book = lock(&self.book);
                book.room(grant)?;
                self.queue(runtime::Work::Probe(job.clone()))?;
                book.insert(job);
            }
            Action::Accept { ref id } | Action::Decline { ref id } | Action::Cancel { ref id } => {
                let job = lock(&self.book).find(id)?;
                let incoming = job.grant.direction == Direction::Incoming;
                let allowed = job.grant.allowed(node);
                let mut p = lock(&job.progress);
                let prompt = incoming && p.row.phase == Phase::Waiting;
                p.row.phase = match action {
                    Action::Accept { .. } if prompt && p.updated.elapsed() < CONSENT && allowed => Phase::Transferring,
                    Action::Decline { .. } if prompt => Phase::Declined,
                    Action::Cancel { .. } if !prompt && !p.row.phase.terminal() => Phase::Cancelled,
                    _ => return Err(PERMISSION),
                };
                p.updated = Instant::now();
                drop(p);
                job.wake.notify_one();
                if incoming {
                    // This is just an accelerator. A lost wake-up is repaired by
                    // the sender's periodic, idempotent offer query.
                    let _ = self.queue(runtime::Work::Notify(job));
                }
            }
            Action::Reveal { id } => {
                let job = lock(&self.book).find(&id)?;
                let path = lock(&job.progress).published.clone().ok_or(DESTINATION)?;
                return reveal(node, &path);
            }
            Action::ClearFinished {} => {
                // Preserve the bounded receipt cache: a lost final reply must
                // still resolve to Stored after the user clears the visible row.
                for job in &lock(&self.book).jobs {
                    let mut p = lock(&job.progress);
                    if p.row.phase.terminal() {
                        p.hidden = true;
                        p.published = None;
                    }
                }
            }
        }
        node.emit(ApiEvent::OinkDropChanged);
        Ok(())
    }
}

pub(crate) fn query(node: &Node, action: Action) -> ApiResult<Snapshot> {
    let state = &node.inner.direct_drop;
    state.issue(node, action).map_err(|code| ApiError::Unavailable {
        message: code.to_owned(),
    })?;
    Ok(state.snapshot(node))
}

fn destination(node: &Node) -> Result<PathBuf> {
    if !node.native_services_enabled() {
        return Ok(node.data_dir().join("Oink Drop"));
    }
    #[cfg(windows)]
    let downloads = {
        use std::{ffi::OsString, os::windows::ffi::OsStringExt};
        use windows::Win32::{System::Com::CoTaskMemFree, UI::Shell::*};
        // SAFETY: the shell returns an allocated, NUL-terminated UTF-16 path.
        let raw =
            unsafe { SHGetKnownFolderPath(&FOLDERID_Downloads, KF_FLAG_DEFAULT, None) }.map_err(|_| DESTINATION)?;
        // SAFETY: copy before releasing the single shell allocation.
        let dir = unsafe { OsString::from_wide(raw.as_wide()) };
        // SAFETY: the known-folder result is COM-allocated and no longer borrowed.
        unsafe { CoTaskMemFree(Some(raw.0.cast())) };
        PathBuf::from(dir)
    };
    #[cfg(not(windows))]
    let downloads = std::env::home_dir().ok_or(DESTINATION)?.join("Downloads");
    Ok(downloads.join("Oink Drop"))
}

fn reveal(node: &Node, path: &Path) -> Result<()> {
    let root = destination(node)?;
    if path.parent() != Some(root.as_path())
        || !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && !m.is_symlink())
    {
        return Err(DESTINATION);
    }
    if !node.native_services_enabled() {
        return Err(UNAVAILABLE);
    }
    #[cfg(target_os = "macos")]
    let program = PathBuf::from("/usr/bin/open");
    #[cfg(windows)]
    let program = PathBuf::from(std::env::var_os("SystemRoot").ok_or(DESTINATION)?).join("explorer.exe");
    #[cfg(any(target_os = "macos", windows))]
    {
        if !program.is_absolute() {
            return Err(DESTINATION);
        }
        let mut child = std::process::Command::new(program)
            .arg(path)
            .spawn()
            .map_err(|_| DESTINATION)?;
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    Err(UNAVAILABLE)
}
