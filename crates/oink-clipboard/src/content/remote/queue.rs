//! One receiver's clipboard hydration budget. A declaration is not demand.
//! The native provider and the delivery task own the content; this index only
//! has weak controls and progress, never grants, inventories or file names.
use super::*;
use crate::content::{TransferPhase, TransferProgress};
use std::collections::VecDeque;
use tokio::sync::oneshot;

#[cfg(test)]
mod tests;

const RUNNING: usize = 2;
const WAITING: usize = 8;
const FINISHED: usize = 20;

#[derive(Default)]
pub struct FileQueue(Mutex<State>);
impl std::fmt::Debug for FileQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileQueue").finish_non_exhaustive()
    }
}
#[derive(Default)]
struct State {
    closed: bool,
    pending: Option<Job>,
    jobs: VecDeque<Job>,
    finished: VecDeque<FileDelivery>,
}
struct Job {
    batch: BatchId,
    origin: oink_foundation::DeviceId,
    // None for private deliveries. They share the physical budget only.
    name: Option<String>,
    roots: usize,
    remote: Weak<Inner>,
    progress: tokio::sync::watch::Receiver<TransferProgress>,
    published: bool,
    wake: Option<oneshot::Sender<()>>,
}
#[derive(Clone)]
pub struct FileDelivery {
    pub batch: BatchId,
    pub origin: oink_foundation::DeviceId,
    pub from_name: String,
    pub roots: usize,
    pub progress: TransferProgress,
    pub queued: bool,
    pub can_fetch: bool,
}
impl std::fmt::Debug for FileDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileDelivery")
            .field("phase", &self.progress.phase)
            .field("queued", &self.queued)
            .finish_non_exhaustive()
    }
}
impl Job {
    fn snapshot(&self) -> Option<FileDelivery> {
        Some(FileDelivery {
            batch: self.batch,
            origin: self.origin,
            from_name: self.name.clone()?,
            roots: self.roots,
            progress: self.progress.borrow().clone(),
            queued: self.wake.is_some(),
            can_fetch: false,
        })
    }
}
impl State {
    fn record(&mut self, job: &Job, phase: TransferPhase) {
        if let Some(mut row) = job.snapshot() {
            row.progress.phase = phase;
            row.queued = false;
            if self.finished.len() == FINISHED {
                self.finished.pop_back();
            }
            self.finished.push_front(row);
        }
    }
}
impl FileQueue {
    /// Install before handing the provider to the OS. Only start_delivery
    /// moves a job into the FIFO, including eager and native demand.
    pub fn offer(self: &Arc<Self>, remote: &Remote, roots: usize, name: Option<String>) {
        if remote.0.report_drag || remote.0.files.is_none() || roots == 0 {
            return;
        }
        let job = Job {
            batch: remote.batch_id(),
            origin: remote.0.inventory.id.clip.origin,
            name,
            roots,
            remote: Arc::downgrade(&remote.0),
            progress: remote.progress(),
            published: false,
            wake: None,
        };
        let mut state = self.0.lock().unwrap();
        if remote.0.queue.set(Arc::downgrade(self)).is_err() {
            return;
        }
        if state.closed {
            drop(state);
            remote.cancel();
            return;
        }
        state.pending = Some(job);
    }
    pub fn retire_offer(&self) {
        self.0.lock().unwrap().pending = None;
    }
    pub fn publication(&self, batch: BatchId, accepted: bool) {
        let mut state = self.0.lock().unwrap();
        if let Some(job) = state.pending.as_mut().filter(|job| job.batch == batch) {
            if accepted {
                job.published = true;
            } else {
                let job = state.pending.take().unwrap();
                state.record(&job, TransferPhase::Failed);
            }
        }
    }
    pub fn snapshot(&self) -> Vec<FileDelivery> {
        let state = self.0.lock().unwrap();
        let mut rows =
            Vec::with_capacity(state.jobs.len() + state.finished.len() + usize::from(state.pending.is_some()));
        for job in &state.jobs {
            if let Some(mut row) = job.snapshot() {
                // Admission precedes the async worker's first poll.
                if row.progress.phase == TransferPhase::Offered {
                    row.progress.phase = TransferPhase::Preparing;
                }
                rows.push(row);
            }
        }
        let mut pending = None;
        if let Some(job) = &state.pending
            && let Some(mut row) = job.snapshot()
        {
            // Metadata enumeration and companion representations aren't demand.
            row.progress = TransferProgress::new();
            if job.published && state.jobs.len() < RUNNING + WAITING {
                pending = job.remote.upgrade().map(|inner| (rows.len(), Remote(inner)));
            }
            rows.push(row);
        }
        rows.extend(state.finished.iter().cloned());
        drop(state);
        if let Some((index, remote)) = pending {
            rows[index].can_fetch =
                remote.valid().is_ok() && remote.0.files.as_ref().is_some_and(|files| files.has_native());
        }
        rows
    }
    pub fn clear_finished(&self) {
        self.0.lock().unwrap().finished.clear();
    }
    pub fn reset(&self) {
        let finish = self.begin_reset();
        finish();
    }

    /// Seal admission and claim cancellation before the owner withdraws its
    /// policy or transport. Run the returned cleanup outside the owner's locks:
    /// publication and native readers may call back into the clipboard.
    #[must_use = "finish receiver cleanup after releasing the policy lock"]
    pub fn begin_reset(&self) -> impl FnOnce() + use<> {
        let mut state = self.0.lock().unwrap();
        // At most one unrequested offer in addition to the bounded FIFO.
        // Pin each winner until its final progress notification is published.
        let mut cancelled = [const { None }; RUNNING + WAITING + 1];
        for (index, job) in state.jobs.iter().chain(&state.pending).enumerate() {
            cancelled[index] = job.remote.upgrade().map(Remote).filter(Remote::claim_cancel);
        }
        let retired = std::mem::replace(
            &mut *state,
            State {
                closed: true,
                ..State::default()
            },
        );
        drop(state);
        // Dropping a waiter's sender can itself wake scheduled_delivery.
        drop(retired);
        move || {
            for remote in cancelled.into_iter().flatten() {
                remote.finish_cancel();
            }
        }
    }
    pub fn cancel(&self, batch: BatchId) -> bool {
        let target = self
            .0
            .lock()
            .unwrap()
            .jobs
            .iter()
            .find(|job| job.batch == batch && job.name.is_some())
            .and_then(|job| job.remote.upgrade());
        target.is_some_and(|inner| Remote(inner).cancel())
    }
    /// The owner must additionally verify its current clipboard/stream scope.
    pub fn fetch(&self, batch: BatchId) -> bool {
        let target = {
            let state = self.0.lock().unwrap();
            if state.jobs.len() >= RUNNING + WAITING {
                return false;
            }
            state
                .pending
                .as_ref()
                .filter(|job| job.batch == batch && job.name.is_some() && job.published)
                .and_then(|job| job.remote.upgrade())
        };
        target.is_some_and(|inner| Remote(inner).start_delivery())
    }
    fn admit(&self, batch: BatchId) -> Result<Option<oneshot::Receiver<()>>, Unavailable> {
        let mut state = self.0.lock().unwrap();
        if state.pending.as_ref().is_none_or(|job| job.batch != batch) {
            return Err(Unavailable::Superseded);
        }
        if state.jobs.len() >= RUNNING + WAITING {
            return Err(Unavailable::LimitExceeded);
        }
        let mut job = state.pending.take().unwrap();
        let wait = (state.jobs.len() >= RUNNING).then(|| {
            let (wake, wait) = oneshot::channel();
            job.wake = Some(wake);
            wait
        });
        state.jobs.push_back(job);
        Ok(wait)
    }
    fn finish(&self, batch: BatchId, phase: TransferPhase) {
        let mut state = self.0.lock().unwrap();
        if state.pending.as_ref().is_some_and(|job| job.batch == batch) {
            let job = state.pending.take().unwrap();
            state.record(&job, phase);
            return;
        }
        let Some(index) = state.jobs.iter().position(|job| job.batch == batch) else {
            return;
        };
        let job = state.jobs.remove(index).unwrap();
        state.record(&job, phase);
        let wake = state.jobs.get_mut(RUNNING - 1).and_then(|next| next.wake.take());
        drop(state);
        // Dropping a cancelled waiter's sender can wake it too.
        drop(job);
        if let Some(wake) = wake {
            let _ = wake.send(());
        }
    }
}
impl Remote {
    pub(super) fn admission(&self) -> Result<Option<oneshot::Receiver<()>>, Unavailable> {
        match self.0.queue.get() {
            Some(queue) => queue.upgrade().ok_or(Unavailable::Cancelled)?.admit(self.batch_id()),
            None => Ok(None),
        }
    }
    pub(super) fn finish_queue(&self, phase: TransferPhase) {
        if let Some(queue) = self.0.queue.get().and_then(Weak::upgrade) {
            queue.finish(self.batch_id(), phase);
        }
    }
}
