//! Local-only, review-before-write protection for real monitors. Neither a
//! display notification nor an extension lifecycle event can initiate restore.
mod store;

use crate::{
    api::ApiResult,
    node::{Inner, Node, Profile, lock},
};
use oink_display::{
    DisplayBackend, DisplayError,
    physical::{self, Desktop, Screen},
};
use oink_protocol::v1::dto::LocalOption;
use serde::{Deserialize, Serialize};
use std::{
    path::Path,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use store::Record;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    List {},
    Save { revision: String },
    Keep { revision: String },
    Restore { revision: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Confirmed,
    BeforeExtension,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Drift {
    #[default]
    None,
    Changed,
    DuringExtension,
    Hardware,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Problem {
    Paused,
    Unavailable,
    Storage,
    InvalidSnapshot,
    Permission,
    Unsupported,
    Hardware,
    Stale,
    Failed,
    RollbackFailed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenView {
    pub id: String,
    pub name: String,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub rotation: u16,
    pub refresh_millihz: u32,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub revision: String,
    pub current: Vec<ScreenView>,
    pub saved: Vec<ScreenView>,
    pub source: Option<Source>,
    pub drift: Drift,
    pub can_save: bool,
    pub can_keep: bool,
    pub can_restore: bool,
    pub problem: Option<Problem>,
}

fn digest(value: &impl Serialize) -> [u8; 32] {
    let mut hash = blake3::Hasher::new();
    serde_json::to_writer(&mut hash, value).expect("guard records contain only serializable fields");
    *hash.finalize().as_bytes()
}

fn token(value: &impl Serialize) -> String {
    blake3::Hash::from(digest(value)).to_hex().to_string()
}

fn screens(owner: [u8; 32], rows: &[Screen]) -> Vec<ScreenView> {
    rows.iter()
        .map(|d| ScreenView {
            id: token(&(owner, &d.key, &d.hardware)),
            name: d.name.clone(),
            primary: d.primary,
            x: d.x,
            y: d.y,
            width: d.width,
            height: d.height,
            pixel_width: d.pixel_width,
            pixel_height: d.pixel_height,
            rotation: d.rotation,
            refresh_millihz: d.refresh_millihz,
        })
        .collect()
}

#[derive(Default)]
struct Evidence {
    extensions: usize,
    before: Vec<Screen>,
    anomaly: Option<[u8; 32]>,
}

impl Evidence {
    fn observe(&mut self, current: &[Screen]) -> bool {
        if self.extensions > 0 {
            self.anomaly = (physical::same_devices(&self.before, current)
                && !physical::same_layout(&self.before, current))
            .then(|| digest(&current));
        }
        self.anomaly.is_some_and(|hash| hash == digest(&current))
    }

    fn approved(&mut self, current: &[Screen]) {
        self.anomaly = None;
        if self.extensions > 0 {
            self.before = current.to_vec();
        }
    }
}

#[derive(Default)]
struct Runtime {
    generation: AtomicU64,
    issued: Mutex<Option<(String, Instant)>>,
    evidence: Mutex<Evidence>,
}

#[derive(Clone, Default)]
pub(crate) struct State(Arc<Runtime>);

impl State {
    /// Called from the native change callback. A remove/replug cycle must
    /// invalidate a preview even if the resulting desktop looks identical.
    pub(crate) fn invalidate(&self) {
        self.0.generation.fetch_add(1, Ordering::AcqRel);
    }

    fn generation(&self) -> u64 {
        self.0.generation.load(Ordering::Acquire)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Policy {
    pause: u64,
    emergency: u64,
    arrangement: Option<u64>,
    allow_native: bool,
    docked: bool,
}

fn policy(node: &Node) -> Result<Policy, Problem> {
    if node.profile() != Profile::User || *node.stop_receiver().borrow() || node.remote_desktop() {
        return Err(Problem::Unavailable);
    }
    let applied = node.link_config().map_err(|_| Problem::Unavailable)?.applied();
    let status = node.input_status().map_err(|_| Problem::Unavailable)?;
    let pause = {
        let controls = lock(&node.inner.controls);
        if controls.pause.paused()
            || controls.safety_pending()
            || status.local_paused
            || applied.paused
            || applied.emergency
        {
            return Err(Problem::Paused);
        }
        controls.pause.revision()
    };
    if status.paused
        || status.update_locked
        || status.update_suspended
        || status.display_enumeration_fault.is_some()
        || node.input_backend().session_locked() != Some(false)
    {
        return Err(Problem::Unavailable);
    }
    let docked = node.display_position_locked();
    let config = lock(&node.inner.config);
    Ok(Policy {
        pause,
        emergency: status.emergency_sequence,
        arrangement: config.owner().revision(LocalOption::SyncSystemArrangement),
        allow_native: config.settings.sync_system_arrangement,
        docked,
    })
}

struct Context<'a> {
    state: &'a State,
    backend: &'a dyn DisplayBackend,
    owner: [u8; 32],
    boot: [u8; 16],
    root: &'a Path,
    policy: &'a dyn Fn() -> Result<Policy, Problem>,
}

struct Observation {
    policy: Policy,
    generation: u64,
    current: Desktop,
    record: Option<Record>,
}

impl<'a> Context<'a> {
    fn new(node: &'a Node, policy: &'a dyn Fn() -> Result<Policy, Problem>) -> Result<Self, Problem> {
        Ok(Self {
            state: &node.inner.screen_guard,
            backend: node.inner.display_backend.as_deref().ok_or(Problem::Unavailable)?,
            owner: node.id().0,
            boot: node.boot().nonce,
            root: &node.inner.data_dir,
            policy,
        })
    }

    fn desktop(&self) -> Result<Desktop, Problem> {
        let desktop = self.backend.physical_desktop().map_err(|error| match error {
            DisplayError::Unsupported => Problem::Unsupported,
            _ => Problem::Unavailable,
        })?;
        if desktop.mirrored() || !physical::valid(&desktop.screens) {
            return Err(Problem::Unavailable);
        }
        Ok(desktop)
    }

    fn observe(&self) -> Result<Observation, Problem> {
        let policy = (self.policy)()?;
        let generation = self.state.generation();
        let current = self.desktop()?;
        let record = Record::load(self.root, self.owner)?;
        if generation != self.state.generation() || policy != (self.policy)()? {
            return Err(Problem::Stale);
        }
        Ok(Observation {
            policy,
            generation,
            current,
            record,
        })
    }

    fn snapshot(&self, obs: &Observation) -> Snapshot {
        let current = &obs.current.screens;
        let saved = obs.record.as_ref().map_or(&[][..], |r| r.saved.as_slice());
        let source = obs.record.as_ref().map(|r| r.source);
        let anomaly = lock(&self.state.0.evidence).observe(current);
        let drift = if saved.is_empty() || physical::same_layout(current, saved) {
            Drift::None
        } else if !physical::same_devices(current, saved) {
            Drift::Hardware
        } else if anomaly {
            Drift::DuringExtension
        } else {
            Drift::Changed
        };
        let problem = match drift {
            Drift::None => None,
            Drift::Hardware => Some(Problem::Hardware),
            _ if !obs.policy.allow_native => Some(Problem::Permission),
            _ if obs.policy.docked => Some(Problem::Unavailable),
            _ if obs.current.validate_target(saved).is_err() => Some(Problem::Hardware),
            _ if self.backend.physical_strategy(&obs.current, saved).is_err() => Some(Problem::Unsupported),
            _ => None,
        };
        Snapshot {
            revision: token(&(
                self.owner,
                self.boot,
                obs.generation,
                obs.policy,
                &obs.current,
                &obs.record,
                drift,
                problem,
            )),
            current: screens(self.owner, current),
            saved: screens(self.owner, saved),
            source,
            drift,
            can_save: drift == Drift::None && source != Some(Source::Confirmed),
            can_keep: drift != Drift::None,
            can_restore: drift != Drift::None && problem.is_none(),
            problem,
        }
    }

    fn fresh(&self, obs: &Observation) -> Result<(), Problem> {
        if self.desktop()? != obs.current
            || Record::load(self.root, self.owner)? != obs.record
            || self.state.generation() != obs.generation
            || (self.policy)()? != obs.policy
        {
            return Err(Problem::Stale);
        }
        Ok(())
    }

    fn capture_before(&self) -> Result<(), Problem> {
        let obs = self.observe()?;
        self.fresh(&obs)?;
        let current = obs.current.screens;
        // A reconnect or second virtual panel must not turn the first
        // panel's unexplained drift into the next pre-extension reference.
        let mut evidence = lock(&self.state.0.evidence);
        if evidence.extensions != 0 || evidence.anomaly.is_some_and(|hash| hash == digest(&current)) {
            evidence.extensions += 1;
            self.state.invalidate();
            return Ok(());
        }
        match obs.record {
            None => Record::new(self.owner, Source::BeforeExtension, current.clone()).save(self.root)?,
            Some(mut record) => {
                let different = !physical::same_layout(&record.saved, &current);
                let before = different.then(|| current.clone());
                if record.before_extension != before {
                    record.before_extension = before;
                    record.save(self.root)?;
                }
            }
        }
        evidence.before = current;
        evidence.anomaly = None;
        evidence.extensions = 1;
        self.state.invalidate();
        Ok(())
    }

    fn perform(&self, action: Action, obs: Observation, view: &Snapshot, submitted: &mut bool) -> Result<(), Problem> {
        let revision = match &action {
            Action::List {} => unreachable!(),
            Action::Save { revision } | Action::Keep { revision } | Action::Restore { revision } => revision,
        };
        let issued = lock(&self.state.0.issued).take();
        if revision != &view.revision
            || !issued.is_some_and(|(token, at)| token == *revision && at.elapsed() < Duration::from_secs(120))
        {
            return Err(Problem::Stale);
        }
        match action {
            Action::Save { .. } if view.can_save => (),
            Action::Keep { .. } if view.can_keep => (),
            Action::Restore { .. } if view.can_restore => {
                let record = obs.record.as_ref().ok_or(Problem::Stale)?;
                self.fresh(&obs)?;
                *submitted = true;
                let authorized = || (self.policy)() == Ok(obs.policy);
                physical::restore(self.backend, &obs.current, &record.saved, &authorized).map_err(|failure| {
                    match failure {
                        physical::Failure::Stale => Problem::Stale,
                        physical::Failure::Unsupported => Problem::Unsupported,
                        physical::Failure::Failed => Problem::Failed,
                        physical::Failure::RollbackFailed => Problem::RollbackFailed,
                    }
                })?;
                if !authorized() {
                    return Err(Problem::Stale);
                }
                lock(&self.state.0.evidence).approved(&record.saved);
                return Ok(());
            }
            _ => return Err(view.problem.unwrap_or(Problem::Stale)),
        }
        self.fresh(&obs)?;
        let current = obs.current.screens;
        Record::new(self.owner, Source::Confirmed, current.clone()).save(self.root)?;
        lock(&self.state.0.evidence).approved(&current);
        Ok(())
    }

    fn query(&self, action: Action, submitted: &mut bool) -> Result<Snapshot, Problem> {
        let obs = self.observe()?;
        let mut view = self.snapshot(&obs);
        if !matches!(action, Action::List {}) {
            let result = self.perform(action, obs, &view, submitted);
            self.state.invalidate();
            view = match self.observe() {
                Ok(actual) => self.snapshot(&actual),
                Err(problem) => return Err(result.err().unwrap_or(problem)),
            };
            if let Err(problem) = result {
                view.problem = Some(problem);
            }
        }
        *lock(&self.state.0.issued) = Some((view.revision.clone(), Instant::now()));
        Ok(view)
    }
}

pub(crate) fn query(node: &Node, action: Action) -> ApiResult<Snapshot> {
    // Same order as native owner writes and the platform observer. No
    // config, session or controls mutex spans a helper or a driver call.
    let _observation = lock(&node.inner.profiles.native.observation_gate);
    let _owner = node.owner_gate();
    let policy = || policy(node);
    let mut submitted = false;
    let result = Context::new(node, &policy).and_then(|guard| guard.query(action, &mut submitted));
    if submitted && policy().is_ok() {
        // Even on failure, publish only what the OS actually exposes.
        let _ = node.refresh_active_input_displays();
        // Preserve Oink's disabled Windows catalog; never promote a
        // synthetic restore plan to the local layout.
        if let (Ok(group), Some(backend)) = (node.link_config(), node.inner.display_backend.as_ref())
            && let Ok(displays) = backend.displays()
        {
            group.local_displays_changed(displays);
        }
    }
    Ok(result.unwrap_or_else(|problem| {
        node.inner.screen_guard.invalidate();
        Snapshot {
            problem: Some(problem),
            ..Default::default()
        }
    }))
}

/// Called by the blocking source open worker under observation_gate. Failure
/// cannot grant access, change the desktop or replace an invalid record.
pub(crate) fn before_extension(node: &Node) -> Option<Extension> {
    let _owner = node.owner_gate();
    if !lock(&node.inner.config).settings.screen_shared {
        return None;
    }
    let policy = || policy(node);
    let result = Context::new(node, &policy).and_then(|guard| guard.capture_before());
    match result {
        Ok(()) => Some(Extension(Arc::downgrade(&node.inner))),
        Err(problem) => {
            tracing::warn!(?problem, "Physical screen snapshot unavailable before extension");
            None
        }
    }
}

/// Dropped after the native display. Keep a final observed anomaly for the
/// next review, without guessing that a later unrelated change was ours.
pub(crate) struct Extension(Weak<Inner>);
impl Drop for Extension {
    fn drop(&mut self) {
        let Some(inner) = self.0.upgrade() else { return };
        let node = Node { inner };
        let state = &node.inner.screen_guard;
        let actual = policy(&node)
            .ok()
            .and_then(|_| node.inner.display_backend.as_ref()?.physical_desktop().ok());
        let mut evidence = lock(&state.0.evidence);
        if let Some(desktop) = actual {
            evidence.observe(&desktop.screens);
        }
        evidence.extensions -= 1;
        if evidence.extensions == 0 && evidence.anomaly.is_none() {
            evidence.before.clear();
        }
        state.invalidate();
    }
}

#[cfg(test)]
mod tests;
