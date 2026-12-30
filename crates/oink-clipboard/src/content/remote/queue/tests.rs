use super::*;
use crate::content::namespace::Namespace;
use crate::model::{FileNode, NodeId, NodeKind};
use crate::sync::files::BoxFuture;
use oink_foundation::{DeviceId, content::ClipId};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

// A grant request is observable before a native provider or disk is needed.
// Hold it open until cancelled so concurrent delivery order is deterministic.
struct Stalled(u8, UnboundedSender<u8>, tokio::sync::watch::Sender<bool>);
impl BulkLink for Stalled {
    fn bind(self: Arc<Self>, _: DeviceId, _: ClipId) -> Arc<dyn BulkLink> {
        self
    }
    fn supports_cloud_links(&self) -> bool {
        true
    }
    fn is_cancelled(&self) -> bool {
        *self.2.borrow()
    }
    fn cancelled(&self) -> BoxFuture<'_, ()> {
        let mut stop = self.2.subscribe();
        Box::pin(async move {
            let _ = stop.wait_for(|cancelled| *cancelled).await;
        })
    }
    fn open(&self, _: DeviceId) -> BoxFuture<'_, io::Result<Box<dyn BulkChannel>>> {
        Box::pin(async {
            self.1.send(self.0).unwrap();
            std::future::pending().await
        })
    }
}
impl namespace::NativeFiles for Stalled {
    fn persist_link(&self, _: &crate::content::linked::Descriptor) -> io::Result<()> {
        unreachable!("grant request is still pending")
    }
    fn open(&self, _: NodeId, _: u64) -> io::Result<FileReader> {
        unreachable!("grant request is still pending")
    }
    fn metadata(&self, _: NodeId) -> io::Result<crate::FileMetadata> {
        unreachable!("grant request is still pending")
    }
    fn download(
        &self,
        _: &ReaderGuard,
        _: &(dyn Fn(u64, u64) + Send + Sync),
    ) -> io::Result<Vec<namespace::StoredFile>> {
        unreachable!("no hydration before authority is granted")
    }
}
fn offer(queue: &Arc<FileQueue>, opened: &UnboundedSender<u8>, n: u8, visible: bool) -> Remote {
    offer_on(queue, opened, n, visible, tokio::sync::watch::channel(false).0)
}
fn offer_on(
    queue: &Arc<FileQueue>,
    opened: &UnboundedSender<u8>,
    n: u8,
    visible: bool,
    stop: tokio::sync::watch::Sender<bool>,
) -> Remote {
    let link = Arc::new(Stalled(n, opened.clone(), stop));
    let remote = Remote::new(
        Path::new("unused"),
        BatchId([n; 16]),
        Inventory {
            id: OfferId {
                clip: ClipId {
                    origin: DeviceId([1; 32]),
                    seq: 1,
                },
                generation: n.into(),
            },
            platform: ClipPlatform::Mac,
            items: vec![],
            roots: vec![FileNode {
                id: NodeId(1),
                parent: None,
                name: "not-for-ipc".into(),
                kind: NodeKind::File,
                size: ContentSize::Known(10),
                modified_ms: None,
                exec_bits: None,
                version: 1,
            }],
        },
        ClipPlatform::Windows,
        link.clone(),
        Demand::Clipboard,
    )
    .unwrap();
    remote.set_receiver(DeviceId([2; 32]));
    queue.offer(&remote, 1, visible.then(|| "source".into()));
    queue.publication(remote.batch_id(), true);
    remote.automatic_pull();
    assert!(!queue.fetch(remote.batch_id()), "unbound placeholder");
    let owner: Arc<dyn namespace::NativeFiles> = link;
    remote.bind_native(Arc::downgrade(&owner)).unwrap();
    remote
}
async fn next(opened: &mut UnboundedReceiver<u8>) -> u8 {
    tokio::time::timeout(Duration::from_secs(1), opened.recv())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn native_and_explicit_demand_share_fifo_without_starting_undemanded_offers() {
    let (tx, mut opened) = unbounded_channel();
    let queue = Arc::new(FileQueue::default());
    let previous = offer(&queue, &tx, 1, true);
    let first = offer(&queue, &tx, 2, true);
    assert!(!queue.fetch(previous.batch_id()));
    assert!(!queue.cancel(previous.batch_id()));
    assert!(queue.snapshot()[0].can_fetch);
    tokio::task::yield_now().await;
    assert!(opened.try_recv().is_err());
    first.start_native_delivery();
    first.start_native_delivery();
    assert_eq!(next(&mut opened).await, 2);
    let second = offer(&queue, &tx, 3, true);
    assert!(queue.fetch(second.batch_id()));
    assert_eq!(next(&mut opened).await, 3);
    let third = offer(&queue, &tx, 4, true);
    third.start_native_delivery();
    let fourth = offer(&queue, &tx, 5, true);
    assert!(queue.fetch(fourth.batch_id()));
    let fifth = offer(&queue, &tx, 6, true);
    assert!(queue.fetch(fifth.batch_id()));
    assert!(queue.cancel(fourth.batch_id()));
    assert!(!queue.cancel(fourth.batch_id()));
    assert_eq!(fourth.progress().borrow().phase, TransferPhase::Cancelled);
    let cancelled = queue
        .snapshot()
        .into_iter()
        .find(|row| row.batch == fourth.batch_id())
        .unwrap();
    assert_eq!(cancelled.progress.failure, Some(Unavailable::Cancelled));
    assert!(!cancelled.progress.enumerating);
    assert!(queue.snapshot()[2].queued);
    assert!(queue.snapshot()[3].queued);
    tokio::task::yield_now().await;
    assert!(opened.try_recv().is_err());
    assert!(queue.cancel(first.batch_id()));
    assert_eq!(next(&mut opened).await, 4);
    assert!(!queue.cancel(first.batch_id()));
    assert!(queue.cancel(second.batch_id()));
    assert_eq!(next(&mut opened).await, 6);
    queue.clear_finished();
    assert_eq!(
        queue.snapshot().iter().map(|row| row.batch).collect::<Vec<_>>(),
        [third.batch_id(), fifth.batch_id()]
    );
    queue.reset();
    assert_eq!(third.progress().borrow().phase, TransferPhase::Cancelled);
    assert_eq!(fifth.progress().borrow().phase, TransferPhase::Cancelled);
    assert!(queue.snapshot().is_empty());
}

#[tokio::test(start_paused = true)]
async fn pause_owns_running_waiting_private_and_pending_batches_before_transport_withdrawal() {
    let (tx, mut opened) = unbounded_channel();
    let stop = tokio::sync::watch::channel(false).0;
    let queue = Arc::new(FileQueue::default());
    let first = offer_on(&queue, &tx, 1, true, stop.clone());
    assert!(queue.fetch(first.batch_id()));
    assert_eq!(next(&mut opened).await, 1);
    let private = offer_on(&queue, &tx, 2, false, stop.clone());
    private.start_native_delivery();
    assert_eq!(next(&mut opened).await, 2);
    let waiting = offer_on(&queue, &tx, 3, true, stop.clone());
    assert!(queue.fetch(waiting.batch_id()));
    let pending = offer_on(&queue, &tx, 4, true, stop.clone());
    assert!(first.in_use() && private.in_use() && waiting.in_use());
    assert!(stop.receiver_count() > 0);

    let finish = queue.begin_reset();
    // Run the actual worker cancellation branch before the owner is allowed
    // to clean up native readers. This is a barrier, not a scheduling delay.
    stop.send_replace(true);
    tokio::time::timeout(Duration::from_secs(1), stop.closed())
        .await
        .unwrap();
    assert!(queue.snapshot().is_empty());
    assert!(!queue.fetch(pending.batch_id()));
    assert!(!queue.cancel(first.batch_id()));
    assert!(opened.try_recv().is_err());

    let resumed = Arc::new(FileQueue::default());
    let fresh = offer(&resumed, &tx, 5, true);
    assert!(resumed.fetch(fresh.batch_id()));
    assert_eq!(next(&mut opened).await, 5);
    finish();
    for remote in [&first, &private, &waiting, &pending] {
        let progress = remote.progress().borrow().clone();
        assert_eq!(progress.phase, TransferPhase::Cancelled);
        assert_eq!(progress.failure, Some(Unavailable::Cancelled));
        assert!(!progress.enumerating);
        assert!(remote.receipt().is_none());
        assert!(!remote.cancel());
        assert!(!remote.start_delivery());
    }
    assert_eq!(resumed.snapshot().len(), 1);
    assert!(fresh.in_use());
    assert!(resumed.cancel(fresh.batch_id()));
    let late = offer(&queue, &tx, 6, true);
    assert!(!late.start_delivery());
    assert_eq!(late.progress().borrow().phase, TransferPhase::Cancelled);
    assert!(queue.snapshot().is_empty());
}

#[tokio::test(start_paused = true)]
async fn stalled_hydration_releases_slots_without_old_callbacks_reviving_rows() {
    let (tx, mut opened) = unbounded_channel();
    let queue = Arc::new(FileQueue::default());
    let first = offer(&queue, &tx, 1, true);
    assert!(first.start_delivery());
    assert_eq!(next(&mut opened).await, 1);
    let private = offer(&queue, &tx, 2, false);
    assert!(private.start_delivery());
    assert_eq!(next(&mut opened).await, 2);
    tokio::time::advance(Duration::from_secs(1)).await;
    let waiting = offer(&queue, &tx, 3, true);
    assert!(queue.fetch(waiting.batch_id()));
    assert!(queue.snapshot()[1].queued);
    tokio::time::advance(Duration::from_millis(NO_PROGRESS_MS - 1_000)).await;
    assert_eq!(next(&mut opened).await, 3);
    assert_eq!(first.progress().borrow().failure, Some(Unavailable::NoProgress));
    assert_eq!(queue.snapshot().len(), 2);
    queue.clear_finished();
    first.preparing();
    queue.publication(first.batch_id(), true);
    assert_eq!(queue.snapshot().len(), 1);
    assert_eq!(queue.snapshot()[0].batch, waiting.batch_id());
    queue.reset();
}

#[tokio::test(start_paused = true)]
async fn capacity_and_cleanup_are_per_receiver_and_private_rows_never_leak() {
    let (tx, mut opened) = unbounded_channel();
    let queue = Arc::new(FileQueue::default());
    for n in 1..=RUNNING + WAITING {
        let remote = offer(&queue, &tx, n as u8, true);
        assert!(queue.fetch(remote.batch_id()));
    }
    let overflow = offer(&queue, &tx, 11, true);
    assert!(!queue.fetch(overflow.batch_id()));
    assert!(!overflow.start_delivery());
    assert_eq!(overflow.progress().borrow().failure, Some(Unavailable::LimitExceeded));
    assert!(!overflow.cancel(), "a real failure already owns the outcome");
    let failed = queue.snapshot().pop().unwrap();
    assert_eq!(failed.batch, overflow.batch_id());
    assert_eq!(failed.progress.phase, TransferPhase::Failed);
    assert_eq!(failed.progress.failure, Some(Unavailable::LimitExceeded));
    let other = Arc::new(FileQueue::default());
    let independent = offer(&other, &tx, 12, true);
    assert!(other.fetch(independent.batch_id()));
    let mut starts = [
        next(&mut opened).await,
        next(&mut opened).await,
        next(&mut opened).await,
    ];
    starts.sort_unstable();
    assert_eq!(starts, [1, 2, 12]);
    queue.reset();
    assert!(queue.snapshot().is_empty());
    assert!(other.cancel(independent.batch_id()));
    for n in 13..=39 {
        let remote = offer(&other, &tx, n, true);
        remote.cancel();
    }
    let private = offer(&other, &tx, 40, false);
    assert!(!other.fetch(private.batch_id()));
    private.cancel();
    let rows = other.snapshot();
    assert_eq!(rows.len(), FINISHED);
    assert_eq!(rows.first().unwrap().batch, BatchId([39; 16]));
    assert_eq!(rows.last().unwrap().batch, BatchId([20; 16]));
    other.clear_finished();
    assert!(other.snapshot().is_empty());
}
