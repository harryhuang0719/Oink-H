use super::*;
use oink_network::link::{InboundLow, ModuleEvent, ModulePort};
use oink_protocol::{frame::StreamCode, v1::Message};
use tokio::task::{JoinHandle, JoinSet};

pub(super) enum Work {
    Send(Arc<Job>, Vec<PathBuf>),
    Probe(Arc<Job>),
    Notify(Arc<Job>),
}

pub(crate) fn start(node: Node, mut port: ModulePort) -> anyhow::Result<JoinHandle<()>> {
    let (tx, mut rx) = mpsc::channel(3 * MAX_ACTIVE);
    node.inner
        .direct_drop
        .tx
        .set(tx)
        .map_err(|_| anyhow::anyhow!("Oink Drop already started"))?;
    Ok(tokio::spawn(async move {
        let mut stop = node.stop_receiver();
        let mut jobs = JoinSet::new();
        let mut timer = tokio::time::interval(Duration::from_secs(1));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut pending = false;
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = node.inner.direct_drop.changed.notified() => pending = true,
                _ = timer.tick(), if pending => pending = maintain(&node),
                _ = jobs.join_next(), if !jobs.is_empty() => {},
                work = rx.recv() => {
                    let Some(work) = work else { break };
                    pending = true;
                    let n = node.clone();
                    jobs.spawn(async move {
                        match work {
                            Work::Send(job, paths) => delivery::outgoing(n, job, paths).await,
                            Work::Probe(job) => probe::outgoing(n, job).await,
                            Work::Notify(job) => signal(&n, &job).await,
                        }
                    });
                }
                event = port.next() => match event {
                    Some(ModuleEvent::Inbound(stream)) => stream.reject(StreamCode::Unsupported),
                    Some(ModuleEvent::InboundLow(mut operation)) => {
                        if jobs.len() >= 4 * MAX_ACTIVE {
                            operation.stream.cancel();
                            continue;
                        }
                        pending = true;
                        let n = node.clone();
                        jobs.spawn(async move { handle(n, *operation).await; });
                    }
                    Some(ModuleEvent::LinkReady { peer, .. } | ModuleEvent::LinkLost { peer, .. }) => {
                        let mut changed = false;
                        for job in &lock(&node.inner.direct_drop.book).jobs {
                            if job.grant.peer.device_id == peer && !job.phase().terminal() {
                                job.wake.notify_one();
                                changed = true;
                            }
                        }
                        if changed { node.emit(ApiEvent::OinkDropChanged); }
                    }
                    Some(_) => {},
                    None => break,
                },
            }
        }
        let retired = std::mem::take(&mut *lock(&node.inner.direct_drop.book));
        for job in &retired.jobs {
            job.end(&node, Phase::Cancelled, None);
        }
        jobs.shutdown().await;
        let _ = tokio::task::spawn_blocking(move || drop(retired)).await;
    }))
}

/// Idle nodes have no periodic work. Drop expired local selections, and fail
/// closed on an owner-policy epoch, group, membership or process change.
fn maintain(node: &Node) -> bool {
    let scope = Scope::capture(node, true, false).ok();
    let (mut pending, changed, active) = {
        let mut book = lock(&node.inner.direct_drop.book);
        let count = book.staged.len();
        book.staged
            .retain(|s| Some(s.scope) == scope && s.created.elapsed() < CONSENT);
        let active = book
            .jobs
            .iter()
            .filter(|j| !j.phase().terminal())
            .cloned()
            .collect::<Vec<_>>();
        (!book.staged.is_empty(), book.staged.len() != count, active)
    };
    if changed {
        node.emit(ApiEvent::OinkDropChanged);
    }
    for job in active {
        let (phase, since) = {
            let p = lock(&job.progress);
            (p.row.phase, p.updated.elapsed())
        };
        let remote = job.grant.direction == Direction::Incoming;
        if !job.grant.allowed(node) {
            job.end(node, Phase::Failed, Some(PERMISSION));
        } else if remote
            && ((phase == Phase::Waiting && since >= CONSENT)
                || (matches!(phase, Phase::Transferring | Phase::Reconnecting)
                    && since >= RESUME
                    && job.incoming.try_lock().is_ok()))
        {
            job.end(node, Phase::Failed, Some(TIMEOUT));
        } else {
            pending = true;
            continue;
        }
        cleanup(&job);
    }
    pending
}

pub(super) fn cleanup(job: &Job) {
    if let Ok(mut slot) = job.incoming.try_lock()
        && let Some(stage) = slot.take()
    {
        tokio::task::spawn_blocking(move || drop(stage));
    }
}

pub(super) async fn signal(node: &Node, job: &Job) {
    if job.phase().terminal() {
        cleanup(job);
    }
    let Ok(mut stream) = wire::open(node, job.grant, None).await else {
        return;
    };
    let Ok(message) = wire::signal(job.transfer, job.grant.direction == Direction::Outgoing) else {
        return;
    };
    if wire::send(&mut stream, message).await.is_ok() {
        stream.finish();
        let _ = wire::eof(&mut stream).await;
    }
}

async fn handle(node: Node, operation: InboundLow) {
    let InboundLow { mut stream, first } = operation;
    let direction = match &first {
        Message::DirectDropSignal(s) if s.cancel_source() == Ok(false) => Direction::Outgoing,
        _ => Direction::Incoming,
    };
    let is_probe = matches!(first, Message::DirectDropProbe(_));
    let peer = stream.peer();
    let Ok((grant, link)) = Grant::new(&node, peer, direction, is_probe) else {
        // A paired peer with receive sharing disabled should get a definite
        // refusal, not an invitation to retry a disabled direction for minutes.
        if let Message::DirectDropOffer(offer) = first
            && offer.resume() == Ok(false)
            && let Ok(id) = offer.transfer()
            && let Ok(message) = wire::reply(id.0, wire::Code::Declined, 0)
            && wire::eof(&mut stream).await.is_ok()
            && wire::send(&mut stream, message).await.is_ok()
        {
            stream.finish();
        }
        return;
    };
    if link != stream.link() || !stream.effect_validity()() {
        return;
    }
    match first {
        Message::DirectDropOffer(request) => {
            if delivery::inbound(&node, grant, &mut stream, request).await.is_err() {
                stream.cancel();
            }
            node.inner.direct_drop.changed.notify_one();
        }
        Message::DirectDropSignal(request) => {
            let Ok(id) = request.transfer() else { return };
            if wire::eof(&mut stream).await.is_err() || grant.current(&node) != Ok(link) {
                return;
            }
            let job = lock(&node.inner.direct_drop.book).remote(grant, id.0);
            if let Some(job) = job {
                if direction == Direction::Incoming {
                    job.end(&node, Phase::Cancelled, None);
                    cleanup(&job);
                } else {
                    job.wake.notify_one();
                }
            }
            stream.finish();
        }
        Message::DirectDropProbe(request) => {
            if let Ok(challenge) = request.challenge() {
                let _ = probe::inbound(node, grant, stream, challenge.0).await;
            }
        }
        _ => stream.cancel(),
    }
}
