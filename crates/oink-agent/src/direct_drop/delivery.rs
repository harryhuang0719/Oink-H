//! A short request returns Waiting immediately. Acceptance only wakes the
//! sender; no socket or bulk slot is held during a human decision. A new data
//! operation replays the same commitment and reads the receiver's cursor.
use super::*;
use oink_foundation::maintenance::{self, ActivityKind};
use oink_network::link::LowStream;
use oink_protocol::v1::dto;
use storage::{Incoming, Source};
use wire::{Code, Summary};

pub(super) async fn outgoing(node: Node, job: Arc<Job>, paths: Vec<PathBuf>) {
    let result = transfer(&node, &job, paths).await;
    match result {
        Ok(phase) => job.end(&node, phase, None),
        Err(code) => job.end(&node, Phase::Failed, Some(code)),
    }
    if job.offer.get().is_some() && matches!(job.phase(), Phase::Cancelled | Phase::Failed) {
        runtime::signal(&node, &job).await;
    }
}
async fn transfer(node: &Node, job: &Arc<Job>, paths: Vec<PathBuf>) -> Result<Phase> {
    let _activity = maintenance::process().enter(ActivityKind::FileTransfer).ok_or(BUSY)?;
    let skip = node.clipboard().ok_or(PERMISSION)?.settings().remove_ds_store;
    let n = node.clone();
    let j = job.clone();
    let (source, offer) = tokio::task::spawn_blocking(move || {
        let source =
            Source::prepare(&paths, skip, || j.phase().terminal() || !j.grant.allowed(&n)).map_err(|_| SOURCE)?;
        let offer = Summary::of(source.items());
        Ok::<_, &'static str>((source, offer))
    })
    .await
    .map_err(|_| SOURCE)??;
    job.describe(offer)?;
    node.emit(ApiEvent::OinkDropChanged);
    let offer = job.offer.get().unwrap();
    let mut source = Some(source);
    let mut data = false;
    let mut interrupted = None;
    let mut checkpoint = 0;
    let mut backoff = Duration::from_millis(250);
    let started = Instant::now();
    loop {
        if job.phase().terminal() {
            return Err(CANCELLED);
        }
        if !job.grant.allowed(node) {
            return Err(PERMISSION);
        }
        if !data && started.elapsed() >= CONSENT {
            return Err(TIMEOUT);
        }
        let delay = match exchange(node, job, offer, &mut source, data).await {
            Ok(Code::Stored) => return Ok(Phase::Ready),
            Ok(Code::Declined) => return Ok(Phase::Declined),
            Ok(Code::Cancelled) => return Ok(Phase::Cancelled),
            Ok(Code::Proceed) if !data => {
                data = true;
                interrupted = None;
                continue;
            }
            Ok(Code::Waiting) if !data => {
                interrupted = None;
                backoff = Duration::from_millis(250);
                job.advance(node, Phase::Waiting, None);
                Duration::from_secs(5)
            }
            Ok(Code::Busy) | Err(UNAVAILABLE) => {
                let done = lock(&job.progress).row.done;
                if done > checkpoint {
                    interrupted = None;
                    checkpoint = done;
                    backoff = Duration::from_millis(250);
                }
                if interrupted.get_or_insert_with(Instant::now).elapsed() >= RESUME {
                    return Err(TIMEOUT);
                }
                job.advance(node, Phase::Reconnecting, None);
                let delay = backoff;
                backoff = (backoff * 2).min(Duration::from_secs(4));
                delay
            }
            Ok(Code::Failed) => return Err(DESTINATION),
            Ok(_) => return Err(INTEGRITY),
            Err(code) => return Err(code),
        };
        tokio::select! { _ = job.wake.notified() => {}, _ = tokio::time::sleep(delay) => {} }
    }
}
async fn exchange(node: &Node, job: &Job, offer: &Summary, source: &mut Option<Source>, data: bool) -> Result<Code> {
    let mut stream = wire::open(node, job.grant, data.then_some(offer.total)).await?;
    let link = stream.link();
    job.check(node, link)?;
    wire::send(&mut stream, offer.offer(job.transfer, data)?).await?;
    if !data {
        stream.finish();
    }
    let (mut code, offset) = wire::decision(wire::receive(&mut stream).await?, job.transfer, offer.total)?;
    if data {
        if code == Code::Proceed {
            job.check(node, link)?;
            job.advance(node, Phase::Transferring, Some(offset));
            send_body(
                &mut stream,
                source,
                offset,
                offer.total,
                || job.check(node, link),
                |bytes| {
                    job.advance(node, Phase::Transferring, Some(bytes));
                },
            )
            .await?;
            stream.finish();
            // Re-reading staged bytes is necessary before publication. A slow
            // disk is not a broken path; allow normal file-operation deadlines.
            let reply = tokio::time::timeout(CONSENT, stream.recv())
                .await
                .map_err(|_| UNAVAILABLE)?
                .map_err(|_| UNAVAILABLE)?
                .ok_or(UNAVAILABLE)?;
            (code, _) = wire::decision(reply, job.transfer, offer.total)?;
        } else {
            stream.finish();
        }
    }
    wire::eof(&mut stream).await?;
    job.check(node, link)?;
    Ok(code)
}

/// Same payload path for real drops and synthetic checks. Move I/O owners
/// through the blocking pool; never hash or open user data on an async worker.
pub(super) async fn send_body(
    stream: &mut LowStream,
    source: &mut Option<Source>,
    mut offset: u64,
    total: u64,
    check: impl Fn() -> Result<()>,
    progress: impl Fn(u64),
) -> Result<()> {
    check()?;
    if offset == 0 {
        let message = wire::manifest(source.as_ref().ok_or(SOURCE)?.items())?;
        wire::send(stream, message).await?;
    }
    let mut buffer = Vec::new();
    while offset < total {
        check()?;
        let mut input = source.take().ok_or(SOURCE)?;
        let length = (total - offset).min(wire::BLOCK as u64) as usize;
        let (owner, bytes) = tokio::task::spawn_blocking(move || {
            buffer.resize(length, 0);
            if input.read_at(offset, &mut buffer).map_err(|_| SOURCE)? != length {
                return Err(SOURCE);
            }
            Ok((input, buffer))
        })
        .await
        .map_err(|_| SOURCE)??;
        *source = Some(owner);
        check()?;
        buffer = wire::send_chunk(stream, offset, bytes).await?;
        offset += length as u64;
        progress(offset);
    }
    check()
}
fn disk_error(e: std::io::Error) -> &'static str {
    match e.kind() {
        std::io::ErrorKind::InvalidData | std::io::ErrorKind::InvalidInput => INTEGRITY,
        _ => DESTINATION,
    }
}
pub(super) async fn receive_body(
    stream: &mut LowStream,
    slot: &mut Option<Incoming>,
    expected: &Summary,
    root: impl FnOnce() -> Result<PathBuf> + Send + 'static,
    check: impl Fn() -> Result<()>,
    progress: impl Fn(u64),
) -> Result<()> {
    let mut offset = slot.as_ref().map_or(0, Incoming::offset);
    if offset == 0 {
        let message = wire::receive(stream).await?;
        check()?;
        let items = wire::items(message, expected)?;
        if slot.is_none() {
            *slot = Some(
                tokio::task::spawn_blocking(move || Incoming::new(&root()?, items).map_err(disk_error))
                    .await
                    .map_err(|_| DESTINATION)??,
            );
        }
    }
    while offset < expected.total {
        check()?;
        let bytes = wire::take_chunk(wire::receive(stream).await?, offset, expected.total)?;
        check()?;
        let mut target = slot.take().ok_or(DESTINATION)?;
        let owner = tokio::task::spawn_blocking(move || {
            target.append(offset, &bytes).map_err(disk_error)?;
            Ok::<_, &'static str>(target)
        })
        .await
        .map_err(|_| DESTINATION)??;
        offset = owner.offset();
        *slot = Some(owner);
        progress(offset);
    }
    wire::eof(stream).await?;
    check()
}

pub(super) async fn inbound(
    node: &Node,
    grant: Grant,
    stream: &mut LowStream,
    request: dto::DirectDropOffer,
) -> Result<()> {
    let (id, summary, data) = Summary::parse(request)?;
    if !data {
        wire::eof(stream).await?;
    }
    if grant.current(node)? != stream.link() || !stream.effect_validity()() {
        return Err(UNAVAILABLE);
    }
    let admission = {
        let mut book = lock(&node.inner.direct_drop.book);
        if let Some(job) = book.remote(grant, id) {
            if job.offer.get() != Some(&summary) {
                return Err(INTEGRITY);
            }
            Ok((job, false))
        } else if book
            .jobs
            .iter()
            .any(|j| j.transfer == id && j.grant.peer == grant.peer && j.grant.direction == Direction::Incoming)
        {
            // The same peer cannot turn an expired permission epoch into a
            // newly approved job by retrying its original nonce.
            Err(Code::Cancelled)
        } else if data {
            Err(Code::Failed)
        } else if book.room(grant).is_err() {
            Err(Code::Busy)
        } else {
            let job = Job::new(node, grant, id, Vec::new())?;
            job.describe(summary)?;
            book.insert(job.clone());
            Ok((job, true))
        }
    };
    let (job, fresh) = match admission {
        Ok(job) => job,
        Err(code) => return respond(stream, id, code, 0, data).await,
    };
    if fresh {
        node.emit(ApiEvent::OinkDropChanged);
        if node.native_services_enabled() {
            let n = node.clone();
            tokio::task::spawn_blocking(move || n.notify_drop_offer());
        }
    }
    let summary = job.offer.get().unwrap();
    let code = status(&job);
    if !data || code != Code::Proceed {
        return respond(
            stream,
            id,
            code,
            if code == Code::Stored { summary.total } else { 0 },
            data,
        )
        .await;
    }
    let Ok(mut writer) = job.incoming.try_lock() else {
        return respond(stream, id, Code::Busy, 0, true).await;
    };
    // Recheck after taking the writer. A lost final receipt can race a second
    // connection, but that connection must not re-create the destination.
    let code = status(&job);
    if code != Code::Proceed {
        return respond(
            stream,
            id,
            code,
            if code == Code::Stored { summary.total } else { 0 },
            true,
        )
        .await;
    }
    let _activity = maintenance::process().enter(ActivityKind::FileTransfer).ok_or(BUSY)?;
    let link = stream.link();
    let offset = writer.as_ref().map_or(0, Incoming::offset);
    job.check(node, link)?;
    wire::send(stream, wire::reply(id, Code::Proceed, offset)?).await?;
    job.advance(node, Phase::Transferring, Some(offset));
    let n = node.clone();
    let result = receive_body(
        stream,
        &mut writer,
        summary,
        move || destination(&n),
        || job.check(node, link),
        |bytes| {
            job.advance(node, Phase::Transferring, Some(bytes));
        },
    )
    .await;
    let result = match result {
        Ok(()) => {
            let incoming = writer.take().ok_or(DESTINATION)?;
            let effect = stream.effect_validity();
            let n = node.clone();
            let j = job.clone();
            tokio::task::spawn_blocking(move || {
                // Hold the cancellation lock only for the final atomic rename,
                // never during data verification. Publish the receipt under it.
                let outcome = incoming.finish_gated(
                    || effect() && j.check(&n, link).is_ok(),
                    || {
                        let p = lock(&j.progress);
                        if !effect() || p.row.phase.terminal() || grant.current(&n) != Ok(link) {
                            return Err(std::io::ErrorKind::Interrupted.into());
                        }
                        Ok(p)
                    },
                );
                match outcome {
                    Ok((path, mut p)) => {
                        p.published = Some(path);
                        p.row.phase = Phase::Ready;
                        p.row.done = p.row.total;
                        p.updated = Instant::now();
                        drop(p);
                        n.emit(ApiEvent::OinkDropChanged);
                        Ok(())
                    }
                    Err(_) if !effect() => Err(UNAVAILABLE),
                    Err(error) => Err(disk_error(error)),
                }
            })
            .await
            .map_err(|_| DESTINATION)?
        }
        Err(error) => Err(error),
    };
    match result {
        Ok(()) => respond(stream, id, Code::Stored, summary.total, false).await,
        Err(UNAVAILABLE) if !job.phase().terminal() && job.grant.allowed(node) => {
            job.advance(node, Phase::Reconnecting, None);
            Err(UNAVAILABLE)
        }
        Err(code) => {
            job.end(node, Phase::Failed, Some(code));
            if let Some(aborted) = writer.take() {
                tokio::task::spawn_blocking(move || drop(aborted));
            }
            Err(code)
        }
    }
}
fn status(job: &Job) -> Code {
    match job.phase() {
        Phase::Waiting => Code::Waiting,
        Phase::Transferring | Phase::Reconnecting => Code::Proceed,
        Phase::Ready => Code::Stored,
        Phase::Declined => Code::Declined,
        Phase::Cancelled => Code::Cancelled,
        Phase::Preparing | Phase::Failed => Code::Failed,
    }
}
async fn respond(stream: &mut LowStream, id: Id, code: Code, offset: u64, drain: bool) -> Result<()> {
    wire::send(stream, wire::reply(id, code, offset)?).await?;
    stream.finish();
    if drain {
        wire::eof(stream).await?;
    }
    Ok(())
}
