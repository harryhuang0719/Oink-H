//! Local-only controls. A batch token selects exactly one delivery, never
//! the clipboard that happens to be current when a command is processed.
use super::*;
use crate::api::{ApiError, ApiResult};
use crate::config_module::ConfigModule;
use oink_clipboard::store::BatchId;
use oink_foundation::GroupId;
use serde::{Deserialize, Serialize};
use std::{fmt, sync::mpsc};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum TransferAction {
    List {},
    ClearFinished {},
    Fetch { id: String },
    Cancel { id: String },
}
impl fmt::Debug for TransferAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::List {} => "List",
            Self::ClearFinished {} => "ClearFinished",
            Self::Fetch { .. } => "Fetch",
            Self::Cancel { .. } => "Cancel",
        })
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferQueue {
    pub active: bool,
    pub entries: Vec<TransferEntry>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Pending,
    Queued,
    Preparing,
    Downloading,
    Reconnecting,
    Ready,
    Failed,
    Cancelled,
}
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferEntry {
    pub id: String,
    pub from_name: String,
    pub phase: Phase,
    pub done: u64,
    pub total: u64,
    pub files_done: u64,
    pub files: u64,
    pub files_known: bool,
    pub can_fetch: bool,
    pub can_cancel: bool,
}
impl fmt::Debug for TransferEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransferEntry")
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}
impl TransferEntry {
    fn from_delivery(row: content::FileDelivery, online: bool) -> Self {
        use content::TransferPhase as P;
        let p = row.progress;
        let phase = match p.phase {
            P::Stored => Phase::Ready,
            P::Failed => Phase::Failed,
            P::Cancelled => Phase::Cancelled,
            _ if row.queued => Phase::Queued,
            P::Offered => Phase::Pending,
            _ if !online => Phase::Reconnecting,
            P::Preparing => Phase::Preparing,
            P::Receiving => Phase::Downloading,
            P::Reconnecting => Phase::Reconnecting,
        };
        Self {
            id: format!("{:032x}", u128::from_le_bytes(row.batch.0)),
            from_name: row.from_name,
            phase,
            done: p.bytes,
            total: p.total_bytes.unwrap_or(0),
            files_done: p.files_done,
            files: p.total_files.unwrap_or(row.roots as u64),
            files_known: p.total_files.is_some(),
            can_fetch: row.can_fetch && online,
            can_cancel: matches!(
                phase,
                Phase::Queued | Phase::Preparing | Phase::Downloading | Phase::Reconnecting
            ),
        }
    }
}
fn unavailable() -> ApiError {
    ApiError::Unavailable {
        message: "clipboard_transfers_unavailable".into(),
    }
}
fn batch(id: &str) -> ApiResult<BatchId> {
    if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(unavailable());
    }
    let value = u128::from_str_radix(id, 16).map_err(|_| unavailable())?;
    Ok(BatchId(value.to_le_bytes()))
}

pub(super) struct Transfers {
    group: ConfigModule,
    session: Mutex<Session>,
}
struct Session {
    roster: (GroupId, [u8; 32]),
    queue: Arc<content::FileQueue>,
}
impl Transfers {
    pub(super) fn new(group: ConfigModule) -> Self {
        let state = group.applied();
        Self {
            group,
            session: Mutex::new(Session {
                roster: (state.group, state.roster_digest),
                queue: Arc::default(),
            }),
        }
    }
    // Check the applied snapshot even if the actor has not yet received the
    // membership notification. Never cancel readers while holding this lock.
    pub(super) fn queue(&self) -> Arc<content::FileQueue> {
        let mut session = self.session.lock().unwrap();
        let state = self.group.applied();
        let roster = (state.group, state.roster_digest);
        if session.roster == roster {
            return session.queue.clone();
        }
        session.roster = roster;
        let old = std::mem::take(&mut session.queue);
        let current = session.queue.clone();
        drop(session);
        old.reset();
        current
    }
    pub(super) fn replace(&self) -> Arc<content::FileQueue> {
        std::mem::take(&mut self.session.lock().unwrap().queue)
    }
    pub(super) fn member(&self, peer: DeviceId) -> bool {
        self.group.applied().members.contains(&peer)
    }
}
impl Shared {
    fn transfers_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire) && !self.paused.load(Ordering::Acquire) && self.receive_policy.enabled()
    }
}
pub(super) struct Fetch {
    batch: BatchId,
    expires: Instant,
    reply: mpsc::SyncSender<bool>,
}
impl ClipHandle {
    pub fn transfers(&self, action: TransferAction) -> ApiResult<TransferQueue> {
        let inactive = || TransferQueue {
            active: false,
            entries: vec![],
        };
        if !self.shared.transfers_enabled() || self.tx.is_closed() {
            return match action {
                TransferAction::List {} => Ok(inactive()),
                _ => Err(unavailable()),
            };
        }
        let queue = self.shared.transfers.queue();
        match action {
            TransferAction::List {} => {}
            TransferAction::ClearFinished {} => queue.clear_finished(),
            TransferAction::Cancel { id } => {
                if !queue.cancel(batch(&id)?) {
                    return Err(unavailable());
                }
            }
            TransferAction::Fetch { id } => {
                // Local dispatch runs on a blocking IPC worker. Only demand
                // needs the actor's live ownership and native change fences.
                let (reply, result) = mpsc::sync_channel(1);
                let timeout = Duration::from_secs(3);
                self.tx
                    .send(Input::FetchTransfer(Fetch {
                        batch: batch(&id)?,
                        expires: Instant::now() + timeout,
                        reply,
                    }))
                    .map_err(|_| unavailable())?;
                if result.recv_timeout(timeout) != Ok(true) {
                    return Err(unavailable());
                }
            }
        }
        let members = self.shared.transfers.group.members();
        let entries = queue
            .snapshot()
            .into_iter()
            .map(|row| {
                let online = members
                    .members
                    .iter()
                    .any(|peer| peer.device == row.origin && peer.online);
                TransferEntry::from_delivery(row, online)
            })
            .collect();
        if !self.shared.transfers_enabled() || !Arc::ptr_eq(&queue, &self.shared.transfers.queue()) {
            return Ok(inactive());
        }
        Ok(TransferQueue { active: true, entries })
    }
}
impl Task {
    pub(super) fn fetch_transfer(&mut self, request: Fetch) {
        let accepted = self.current_id().is_some_and(|id| {
            self.current_batch(id) == Some(request.batch)
                && self.provider_retry != Some(id)
                && self.may_write(id)
                && self.shared.transfers.member(id.origin)
                && Instant::now() < request.expires
                && self.shared.transfers.queue().fetch(request.batch)
        });
        let _ = request.reply.send(accepted);
    }
    pub(super) fn current_batch(&self, id: ClipId) -> Option<BatchId> {
        self.shared
            .native_target
            .lock()
            .unwrap()
            .as_ref()
            .filter(|(clip, _)| *clip == id)
            .map(|(_, remote)| remote.batch_id())
    }
}
