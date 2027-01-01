//! Passive, local-only observations. No connection, transfer, input or permission
//! request is initiated here. Observation clocks belong to the existing owners.
mod display;
mod network;
mod report;

use crate::{
    agent_api,
    api::{ApiError, ApiResult, DeviceKey, FileProviderState, PermissionItem, SharingState},
    config_module::AppliedState,
    node::{Node, lock},
};
use oink_autostart::LaunchAtLoginState;
use oink_foundation::{DeviceId, GroupId, input::InputMode};
use oink_network::link::{LinkEntry, LinkPath, LinkState, LinkTable};
use oink_protocol::v1::{dto, registry};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant},
};

pub(crate) use display::{Observation, sample_display};
use report::Status::{Paused, Unknown};
pub use report::{Finding, Metric, MetricKind, Reason, Stage, Statistic, Status, Unit};

const WINDOW: Duration = Duration::from_secs(30);
// Both owners tick once a second and skip missed ticks. Leave room for timer phase changes.
const CAPACITY: usize = 36;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Check { peer: Option<DeviceKey> },
    Recent { peer: Option<DeviceKey> },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Path {
    Direct,
    Relay,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub peer: Option<DeviceKey>,
    pub online: bool,
    pub local_version: String,
    pub peer_version: Option<String>,
    pub direct_recheck: Option<bool>,
    pub direct_drop: Option<bool>,
    pub path: Option<Path>,
    pub bulk_available: Option<bool>,
    pub paused: bool,
    pub peer_paused: Option<bool>,
    pub emergency: bool,
    pub settling: bool,
    pub secure_input: bool,
    pub alerts: usize,
    pub capture_active: Option<bool>,
    pub local_mouse: Option<InputMode>,
    pub local_keyboard: Option<InputMode>,
    pub peer_mouse: Option<InputMode>,
    pub peer_keyboard: Option<InputMode>,
    pub sharing: SharingState,
    pub permissions: Vec<PermissionItem>,
    pub file_provider: FileProviderState,
    pub login: Option<LaunchAtLoginState>,
    pub window_seconds: u64,
    pub network: Finding,
    pub recent: Option<Vec<Finding>>,
}

// Slots are meaningful only within one canonical signed roster. Never store
// device keys, addresses, sessions, input events, screen contents or names.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    roster: [u8; 32],
    pause_revision: u64,
}

impl Scope {
    fn new(state: &AppliedState, pause_revision: u64) -> Self {
        Self {
            roster: *blake3::keyed_hash(&state.roster_digest, &state.group.0).as_bytes(),
            pause_revision,
        }
    }
}

#[derive(Default)]
pub(crate) struct State {
    network: Mutex<network::History>,
    display: Mutex<display::History>,
}

fn fresh(now: Instant, at: Instant, lifetime: Duration) -> bool {
    now.checked_duration_since(at).is_some_and(|age| age < lifetime)
}

fn push<T>(trail: &mut VecDeque<T>, sample: T) {
    if trail.len() == CAPACITY {
        trail.pop_front();
    }
    trail.push_back(sample);
}

fn ready(link: &LinkEntry) -> bool {
    link.state == LinkState::Ready && link.peer_boot.device_id == link.peer
}

fn slot(state: &AppliedState, peer: DeviceId) -> Option<usize> {
    state.members.iter().position(|id| *id == peer)
}

// Piggyback on the existing link-statistics tick, even without subscribers.
// Never delay either owner if a concurrent UI read is using an observation.
pub(crate) fn sample_links(node: &Node, table: &LinkTable) {
    let Some(group) = node.inner.group.get() else { return };
    let applied = group.applied();
    let Ok(controls) = node.inner.controls.try_lock() else {
        return;
    };
    let revision = controls.pause.revision();
    let paused = controls.pause.paused() || applied.paused || applied.emergency;
    drop(controls);
    let scope = Scope::new(&applied, revision);
    let now = Instant::now();
    if let Ok(mut history) = node.inner.doctor.network.try_lock() {
        history.expire(scope, paused, now);
        if !paused {
            for link in table.links.iter().filter(|l| ready(l)) {
                if let Some(index) = slot(&applied, link.peer) {
                    history.record(index, link, now);
                }
            }
        }
    }
    if let Ok(mut history) = node.inner.doctor.display.try_lock() {
        history.expire(scope, paused, now);
    }
}

fn mode(value: Option<dto::SharingMode>) -> Option<InputMode> {
    match value? {
        dto::SharingMode::Shared => Some(InputMode::Shared),
        dto::SharingMode::Local => Some(InputMode::Local),
        dto::SharingMode::Unknown(2) => Some(InputMode::Disabled),
        _ => None,
    }
}

// A historical facts shell may carry the old version. Match the live boot
// before reporting any remote field, including the pause and input modes.
fn project_peer(snapshot: &mut Snapshot, group: GroupId, link: &LinkEntry, facts: Option<&dto::DeviceFacts>) {
    snapshot.online = true;
    snapshot.direct_recheck = Some(link.agreement.contains(registry::DIRECT_RECHECK));
    snapshot.direct_drop = Some(link.agreement.contains(registry::DIRECT_DROP));
    snapshot.bulk_available = Some(link.low_available);
    snapshot.path = Some(match link.path {
        LinkPath::Direct => Path::Direct,
        LinkPath::Relayed { .. } => Path::Relay,
    });
    let Some(facts) = facts.filter(|f| {
        f.group().is_ok_and(|g| g.0 == group.0)
            && f.boot().and_then(|b| oink_network::wire_identity::read_boot(&b)) == Ok(link.peer_boot)
    }) else {
        return;
    };
    snapshot.peer_version = facts.app_version().ok().map(|v| v.0).filter(|v| {
        !v.is_empty() && v.len() <= 96 && v.bytes().all(|b| b.is_ascii_alphanumeric() || b".-+_".contains(&b))
    });
    snapshot.peer_paused = facts.pause().ok().flatten().and_then(|p| p.paused().ok());
    let resources = facts.resources().ok().flatten();
    snapshot.peer_mouse = mode(resources.as_ref().and_then(|r| r.mouse_mode().ok().flatten()));
    snapshot.peer_keyboard = if facts.local_options().and_then(|o| o.keyboard_disabled()) == Ok(true) {
        Some(InputMode::Disabled)
    } else {
        mode(resources.as_ref().and_then(|r| r.keyboard_mode().ok().flatten()))
    };
}

pub(crate) fn query(node: &Node, action: Action) -> ApiResult<Snapshot> {
    let (peer, recent) = match action {
        Action::Check { peer } => (peer, false),
        Action::Recent { peer } => (peer, true),
    };
    let selected = if let Some(DeviceKey(id)) = peer {
        let group = node.link_config()?;
        let state = group.applied();
        let index = slot(&state, id)
            .filter(|_| id != node.id())
            .ok_or(ApiError::NotMember)?;
        Some((group, state, id, index))
    } else {
        None
    };
    // Only read the user login item. Do not contact the Windows pre-login service.
    let login = node
        .native_services_enabled()
        .then(|| oink_autostart::status(&oink_autostart::NoMachineLayer).state);
    #[cfg(target_os = "macos")]
    let file_provider = lock(&node.inner.file_provider).snapshot().state;
    #[cfg(not(target_os = "macos"))]
    let file_provider = FileProviderState::Unsupported;
    let rights = node.input_backend().permissions();
    let permissions = agent_api::permission_items_for(node, &rights);
    let capture_active = node.capture_active();
    let alerts = agent_api::alerts(node, &rights, capture_active, permissions.clone()).len();
    let pause = node.pause_status();
    let input = node.input_status().ok();
    let modes = input.as_ref().filter(|s| s.source_modes_revision != 0);
    let mut snapshot = Snapshot {
        peer,
        online: false,
        local_version: env!("OINK_RELEASE_VERSION").into(),
        peer_version: None,
        direct_recheck: None,
        direct_drop: None,
        path: None,
        bulk_available: None,
        paused: pause.paused,
        peer_paused: None,
        emergency: pause.emergency,
        settling: pause.settling,
        secure_input: rights.secure_input_active,
        alerts,
        capture_active,
        local_mouse: modes.map(|s| s.mouse_mode),
        local_keyboard: modes.map(|s| s.keyboard_mode),
        peer_mouse: None,
        peer_keyboard: None,
        sharing: SharingState::NotSharing,
        permissions,
        file_provider,
        login,
        window_seconds: WINDOW.as_secs(),
        network: Finding::empty(Stage::Network, Unknown),
        recent: None,
    };
    let Some((group, state, id, index)) = selected else {
        snapshot.recent = recent.then(|| display::empty(Unknown));
        return Ok(snapshot);
    };
    let current = group.applied();
    let scope = Scope::new(&current, pause.revision);
    if state.group != current.group || state.roster_digest != current.roster_digest || slot(&current, id) != Some(index)
    {
        return Err(ApiError::NotMember);
    }
    let table = node.links()?.links();
    let link = table.by_peer(id).filter(|l| ready(l));
    if let Some(link) = link {
        let members = group.members();
        let facts = members
            .members
            .iter()
            .find(|m| m.device == id && m.online)
            .and_then(|m| m.facts.as_deref());
        project_peer(&mut snapshot, current.group, link, facts);
    }
    let paused =
        pause.paused || pause.settling || current.paused || current.emergency || snapshot.peer_paused == Some(true);
    let attached = input.is_some_and(|s| !s.paused && s.peers.iter().any(|p| p.peer == id && p.attached));
    snapshot.sharing = SharingState::derive(snapshot.online, paused, attached);
    let now = Instant::now();
    snapshot.network = if paused {
        Finding::empty(Stage::Network, Paused)
    } else {
        lock(&node.inner.doctor.network).report(scope, index, link, now)
    };
    snapshot.recent = recent.then(|| {
        if paused {
            display::empty(Paused)
        } else {
            lock(&node.inner.doctor.display).report(scope, index, link, now)
        }
    });
    Ok(snapshot)
}

#[cfg(test)]
mod tests;
