//! Process-local, successfully announced/applied copies only. The newest 20
//! share 32 MiB of standard representation bytes. File selections retain only
//! the native authority's resolver (at most 64 roots), never file contents,
//! source leases or a transport. Neither payloads nor paths are IPC inputs.
use super::*;
use crate::{
    api::{ApiError, ApiResult},
    config_module::ConfigModule,
};
use oink_clipboard::{
    ClipData, Sensitivity,
    content::namespace::{HistoryFiles, Namespace},
    dedupe::HISTORY_BYTES,
    model::{ContentSize, NativeFormat, RepresentationData, StandardFormat},
};
use oink_foundation::{GroupId, clipboard::ClipPlatform};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    sync::{Weak, mpsc},
};

const ITEMS: usize = 20;
const PREVIEW: usize = 160;
const BUSY: &str = "clipboard_history_busy";
const EXPIRED: &str = "clipboard_history_expired";
const UNAVAILABLE: &str = "clipboard_history_unavailable";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum HistoryAction {
    List {},
    Clear {},
    Remove { id: String },
    Restore { id: String },
}
impl fmt::Debug for HistoryAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::List {} => "List",
            Self::Clear {} => "Clear",
            Self::Remove { .. } => "Remove",
            Self::Restore { .. } => "Restore",
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryState {
    pub entries: Vec<HistoryEntry>,
    pub active: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryKind {
    Text,
    Image,
    Files,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub at_ms: i64,
    pub from_name: String,
    pub kind: HistoryKind,
    pub preview: String,
    pub bytes: u64,
    pub available: bool,
}
impl fmt::Debug for HistoryEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HistoryEntry")
            .field("kind", &self.kind)
            .field("available", &self.available)
            .finish_non_exhaustive()
    }
}

fn error(message: &'static str) -> ApiError {
    ApiError::Unavailable {
        message: message.into(),
    }
}
pub(super) fn plain(value: &str, max: usize) -> String {
    value
        .chars()
        .take(max)
        .map(|ch| {
            if ch.is_control() || matches!(ch, '\u{2028}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                ch
            }
        })
        .collect()
}

/// Treat even a malformed or unrecognized privacy control as a refusal. A
/// foreign peer can label an excluded format as ordinary in its summary.
pub(super) fn allowed(inventory: &Inventory, sensitivity: Sensitivity) -> bool {
    sensitivity == Sensitivity::Normal
        && !oink_clipboard::dedupe::external(inventory)
        && !inventory.items.iter().flat_map(|i| &i.representations).any(|rep| {
            rep.standard == Some(StandardFormat::Privacy)
                || match &rep.format {
                    NativeFormat::Mac(name) => oink_clipboard::formats::is_marker(ClipPlatform::Mac, name),
                    NativeFormat::WindowsRegistered(name) => {
                        oink_clipboard::formats::is_marker(ClipPlatform::Windows, name)
                    }
                    _ => false,
                }
        })
}

#[derive(Clone)]
enum Data {
    Pending,
    Received(Arc<content::Received>),
    Ready(Arc<ClipData>),
    Files(HistoryFiles),
}
struct Record {
    entry: HistoryEntry,
    data: Data,
    remote: bool,
}
impl Record {
    fn cost(&self) -> u64 {
        match self.data {
            Data::Ready(_) | Data::Received(_) => self.entry.bytes,
            _ => 0,
        }
    }
    fn standard(&mut self, sample: ClipData) -> bool {
        let (kind, preview, bytes) = match &sample {
            ClipData::Text(text) if !text.is_empty() => (HistoryKind::Text, plain(text, PREVIEW), text.len()),
            ClipData::Png(png) if !png.is_empty() => (HistoryKind::Image, "PNG".into(), png.len()),
            _ => return false,
        };
        if bytes > HISTORY_BYTES {
            return false;
        }
        self.entry.kind = kind;
        self.entry.preview = preview;
        self.entry.bytes = bytes as u64;
        self.entry.available = true;
        self.data = Data::Ready(Arc::new(sample));
        true
    }
    fn files(&mut self, inventory: &Inventory, files: Option<HistoryFiles>) {
        self.entry.kind = HistoryKind::Files;
        let roots = &inventory.roots;
        if let Some(root) = roots.first() {
            let name = root.name.rsplit(['/', '\\']).next().unwrap_or_default();
            self.entry.preview = plain(name, PREVIEW);
            if roots.len() > 1 {
                self.entry.preview.push_str(&format!(" +{}", roots.len() - 1));
            }
        }
        self.entry.bytes = roots.iter().fold(0u64, |total, root| match root.size {
            ContentSize::Known(bytes) => total.saturating_add(bytes),
            ContentSize::Unknown => total,
        });
        if let Some(files) = files {
            self.data = Data::Files(files);
        }
    }
}

struct Journal {
    entries: VecDeque<Record>,
    epoch: u64,
    roster: (GroupId, [u8; 32]),
}
impl Journal {
    fn clear(&mut self) {
        self.entries.clear();
        self.epoch = self.epoch.wrapping_add(1);
    }
    fn trim(&mut self, byte_limit: u64) {
        let mut bytes = 0;
        let keep = self
            .entries
            .iter()
            .take(ITEMS)
            .take_while(|record| {
                bytes += record.cost();
                bytes <= byte_limit
            })
            .count();
        self.entries.truncate(keep);
    }
    fn find(&self, id: &str) -> ApiResult<&Record> {
        self.entries
            .iter()
            .find(|record| record.entry.id == id)
            .ok_or_else(|| error(EXPIRED))
    }
}

pub(super) struct Store {
    group: ConfigModule,
    backend: Weak<dyn ClipboardBackend>,
    journal: Mutex<Journal>,
    decoding: Mutex<()>,
}
impl Store {
    pub(super) fn new(group: ConfigModule, backend: &Arc<dyn ClipboardBackend>) -> Self {
        let state = group.applied();
        Self {
            group,
            backend: Arc::downgrade(backend),
            journal: Mutex::new(Journal {
                entries: VecDeque::new(),
                epoch: 0,
                roster: (state.group, state.roster_digest),
            }),
            decoding: Mutex::new(()),
        }
    }
    fn lock(&self) -> std::sync::MutexGuard<'_, Journal> {
        let mut journal = self.journal.lock().unwrap();
        let state = self.group.applied();
        let roster = (state.group, state.roster_digest);
        if roster != journal.roster {
            journal.clear();
            journal.roster = roster;
        }
        journal
    }
    pub(super) fn epoch(&self) -> u64 {
        self.lock().epoch
    }
    pub(super) fn clear(&self) {
        self.lock().clear();
    }

    fn insert(&self, epoch: u64, record: Record) -> bool {
        let mut journal = self.lock();
        if journal.epoch != epoch {
            return false;
        }
        journal.entries.push_front(record);
        journal.trim(HISTORY_BYTES as u64);
        true
    }

    fn received(&self, id: &str, received: content::Received) {
        let bytes = received.size();
        if bytes == 0 || bytes > HISTORY_BYTES as u64 {
            return;
        }
        let mut journal = self.lock();
        if let Some(record) = journal.entries.iter_mut().find(|r| r.entry.id == id) {
            record.entry.bytes = bytes;
            record.data = Data::Received(Arc::new(received));
            journal.trim(HISTORY_BYTES as u64);
        }
    }

    /// Lazy decoding keeps native image conversion off the actor and network
    /// threads. Only the IPC worker converts completed representations, once.
    fn decode(&self) -> ApiResult<()> {
        let _serial = self.decoding.lock().unwrap();
        let backend = self.backend.upgrade().ok_or_else(|| error(UNAVAILABLE))?;
        for _ in 0..ITEMS {
            let next = self.lock().entries.iter().find_map(|r| match &r.data {
                Data::Received(bytes) => Some((r.entry.id.clone(), bytes.clone())),
                _ => None,
            });
            let Some((id, bytes)) = next else { break };
            let sample = bytes.decode(backend.as_ref());
            let mut journal = self.lock();
            if let Some(record) = journal.entries.iter_mut().find(|r| r.entry.id == id) {
                record.data = Data::Pending;
                if let Ok(sample) = sample {
                    record.standard(sample);
                }
                journal.trim(HISTORY_BYTES as u64);
            }
        }
        Ok(())
    }
}

impl Task {
    fn history_record(&self, from: DeviceId) -> Option<Record> {
        let token = oink_clipboard::store::BatchId::random().ok()?;
        Some(Record {
            entry: HistoryEntry {
                id: format!("{:032x}", u128::from_le_bytes(token.0)),
                at_ms: crate::layout_sync::now_ms() as i64,
                from_name: plain(&(self.name_of)(from), 80),
                preview: String::new(),
                kind: HistoryKind::Text,
                bytes: 0,
                available: false,
            },
            data: Data::Pending,
            remote: from != self.me,
        })
    }
    pub(super) fn remember_local(
        &self,
        epoch: u64,
        inventory: &Inventory,
        sample: Option<ClipData>,
        files: Option<HistoryFiles>,
    ) {
        if !self.sending() || !self.streams.has_peers() {
            return;
        }
        let Some(mut record) = self.history_record(self.me) else {
            return;
        };
        if !inventory.roots.is_empty() || inventory.has_promises() {
            record.files(inventory, files);
        } else if !sample.is_some_and(|sample| record.standard(sample)) {
            return;
        }
        self.shared.history.insert(epoch, record);
    }
    pub(super) fn remember_incoming(&self, epoch: u64, inventory: &Inventory, sensitivity: Sensitivity) {
        if !allowed(inventory, sensitivity) || !self.receiving() {
            return;
        }
        let clip = inventory.id.clip;
        if !self.shared.history.group.applied().members.contains(&clip.origin) {
            return;
        }
        let Some(remote) = self
            .shared
            .native_target
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(id, _)| *id == clip)
            .map(|(_, remote)| remote.clone())
        else {
            return;
        };
        let Some(mut record) = self.history_record(clip.origin) else {
            return;
        };
        if !inventory.roots.is_empty() || inventory.has_promises() {
            record.files(inventory, remote.history_files());
            self.shared.history.insert(epoch, record);
            return;
        }
        let mut format = None;
        for rep in inventory
            .items
            .iter()
            .filter(|i| i.file.is_none())
            .flat_map(|i| &i.representations)
        {
            if !matches!(
                rep.data,
                RepresentationData::Reader { .. } | RepresentationData::Inline(_)
            ) {
                continue;
            }
            match rep.standard {
                Some(StandardFormat::Text) => format = rep.standard,
                Some(StandardFormat::Png) => {
                    record.entry.kind = HistoryKind::Image;
                    format = rep.standard;
                    break;
                }
                _ => {}
            }
        }
        let Some(format) = format else { return };
        let id = record.entry.id.clone();
        if !self.shared.history.insert(epoch, record) {
            return;
        }
        let shared = Arc::downgrade(&self.shared);
        remote.on_history_data(format, move |data| {
            if let Some(shared) = shared.upgrade() {
                shared.history.received(&id, data);
            }
        });
    }
}

impl Shared {
    fn history_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
            && !self.paused.load(Ordering::Acquire)
            && (self.policy.enabled() || self.receive_policy.enabled())
    }
    fn history_state(&self) -> ApiResult<HistoryState> {
        let inactive = || HistoryState {
            entries: Vec::new(),
            active: false,
        };
        if !self.history_enabled() {
            return Ok(inactive());
        }
        self.history.decode()?;
        let (epoch, mut entries, files) = {
            let journal = self.history.lock();
            let entries: Vec<_> = journal.entries.iter().map(|r| r.entry.clone()).collect();
            let files: Vec<_> = journal
                .entries
                .iter()
                .enumerate()
                .filter_map(|(index, r)| match &r.data {
                    Data::Files(files) => Some((index, files.clone())),
                    _ => None,
                })
                .collect();
            (journal.epoch, entries, files)
        };
        // File identity probes may touch a slow volume. Never hold the history
        // lock (or delay emergency pause) while doing any IO.
        for (index, files) in files {
            entries[index].available = files.resolve().is_ok();
        }
        let journal = self.history.lock();
        if !self.history_enabled() {
            return Ok(inactive());
        }
        if journal.epoch != epoch {
            entries.clear();
        } else {
            entries.retain(|entry| journal.find(&entry.id).is_ok());
        }
        Ok(HistoryState { entries, active: true })
    }
}

impl ClipHandle {
    /// Local IPC calls this on its blocking dispatch worker. Only restore
    /// crosses back to the actor; neither list nor clear touches the clipboard.
    pub fn history(&self, action: HistoryAction) -> ApiResult<HistoryState> {
        match action {
            HistoryAction::List {} => {}
            HistoryAction::Clear {} => self.shared.history.clear(),
            HistoryAction::Remove { id } => {
                let mut journal = self.shared.history.lock();
                let index = journal
                    .entries
                    .iter()
                    .position(|r| r.entry.id == id)
                    .ok_or_else(|| error(EXPIRED))?;
                journal.entries.remove(index);
            }
            HistoryAction::Restore { id } => {
                if !self.shared.history_enabled() {
                    return Err(error(UNAVAILABLE));
                }
                let backend = self
                    .shared
                    .history
                    .backend
                    .upgrade()
                    .ok_or_else(|| error(UNAVAILABLE))?;
                let before = backend.change_count();
                self.shared.history.decode()?;
                self.shared.history.lock().find(&id)?;
                let (reply, receive) = mpsc::sync_channel(1);
                let request = Arc::new(Restore {
                    id,
                    before,
                    reply,
                    valid: AtomicBool::new(true),
                });
                self.tx
                    .send(Input::Restore(request.clone()))
                    .map_err(|_| error(UNAVAILABLE))?;
                match receive.recv_timeout(Duration::from_secs(5)) {
                    Ok(result) => result?,
                    Err(_) => {
                        request.valid.store(false, Ordering::Release);
                        return Err(error(BUSY));
                    }
                }
            }
        }
        self.shared.history_state()
    }
}

pub(super) struct Restore {
    id: String,
    before: u64,
    reply: mpsc::SyncSender<ApiResult<()>>,
    valid: AtomicBool,
}
impl Task {
    pub(super) fn restore(&mut self, request: Arc<Restore>) {
        let before = self.backend.change_count();
        self.observe(before);
        if request.before != before
            || self.restoring.is_some()
            || self.native_write.is_some()
            || self.queued_write.is_some()
            || self.capture.is_some()
            || self.ordering.deadline().is_some()
            || !request.valid.load(Ordering::Acquire)
        {
            let _ = request.reply.send(Err(error(BUSY)));
            return;
        }
        let (data, remote) = {
            let journal = self.shared.history.lock();
            let Ok(record) = journal.find(&request.id) else {
                let _ = request.reply.send(Err(error(EXPIRED)));
                return;
            };
            (record.data.clone(), record.remote)
        };
        self.restoring = Some(request.clone());
        let backend = self.backend.clone();
        let tx = self.tx.clone();
        let shared = self.shared.clone();
        let policy = if remote { &shared.receive_policy } else { &shared.policy }.publication_guard();
        tokio::task::spawn_blocking(move || {
            let result = (|| {
                let item = match &data {
                    Data::Ready(item) => item.clone(),
                    Data::Files(files) => Arc::new(ClipData::Files(files.resolve().map_err(|_| error(UNAVAILABLE))?)),
                    _ => return Err(error(UNAVAILABLE)),
                };
                let current = request.clone();
                let clipboard = backend.clone();
                let check_files = item.clone();
                let guard: content::ReaderGuard = Arc::new(move || {
                    if let Data::Files(files) = &data {
                        let entries = files.resolve()?;
                        if !matches!(check_files.as_ref(), ClipData::Files(original) if *original == entries) {
                            return Err(content::unavailable(Unavailable::Superseded));
                        }
                    }
                    policy()?;
                    if current.valid.load(Ordering::Acquire)
                        && shared.history_enabled()
                        && shared.history.lock().find(&current.id).is_ok()
                        && clipboard.change_count() == before
                    {
                        Ok(())
                    } else {
                        Err(content::unavailable(Unavailable::Cancelled))
                    }
                });
                backend.write_history(item.as_ref(), guard).map_err(|err| match err {
                    oink_clipboard::ClipboardError::Busy => error(BUSY),
                    _ => error(UNAVAILABLE),
                })
            })();
            let _ = tx.send(Input::Restored { result, remote });
        });
    }
    pub(super) fn restored(&mut self, result: ApiResult<u64>, remote: bool) {
        let Some(request) = self.restoring.take() else { return };
        if let Ok(count) = result.as_ref() {
            self.identity = None;
            self.echo_base = None;
            if remote {
                // This was an inbound copy. Replacing its native slot must
                // neither issue a new outbound offer nor renew a source grant.
                self.observed = *count;
                self.last_write = Some(*count);
                self.ordering.restore(None);
                self.ordering.written(*count);
                self.remote_scope = None;
                self.retire_offer();
                self.fetch_requested = None;
                self.provider_retry = None;
                self.native_source = None;
                self.streams.set_offer(None);
                self.set_transfer(None);
            }
        }
        // A local restore is a deliberate normal copy. Watch callbacks can
        // precede the write result, and another user copy can already be newer.
        self.observe(self.backend.change_count());
        if std::mem::take(&mut self.capture_again) && self.ordering.deadline().is_none() {
            self.capture();
        }
        let _ = request.reply.send(result.map(|_| ()));
    }
}

#[cfg(all(test, debug_assertions))]
mod tests;
