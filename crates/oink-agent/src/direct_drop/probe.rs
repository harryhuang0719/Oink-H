//! The only unattended transfer is a bounded test vector. The opposite
//! endpoint derives its exact names, shape, lengths and digests independently;
//! neither endpoint can ask the other to read a path or choose a destination.
use super::*;
use oink_foundation::maintenance::{self, ActivityKind};
use oink_network::link::LowStream;
use storage::{Item, Source};
use wire::Summary;

const FIRST: usize = 65_537;
const NESTED: usize = 200_003;
const BYTES: u64 = (FIRST + NESTED) as u64;
const DEADLINE: Duration = Duration::from_secs(45);

fn pattern(challenge: Id, reverse: bool) -> Vec<u8> {
    let mut bytes = vec![0; BYTES as usize];
    let mut generator = blake3::Hasher::new();
    generator.update(b"oink.direct-drop/1 synthetic check\0");
    generator.update(&challenge);
    generator.update(&[u8::from(reverse)]);
    generator.finalize_xof().fill(&mut bytes);
    bytes
}
fn expected(challenge: Id, reverse: bool) -> Summary {
    let bytes = pattern(challenge, reverse);
    let file = |path: &str, data: &[u8]| Item {
        path: path.to_owned(),
        dir: false,
        size: data.len() as u64,
        hash: blake3::hash(data).into(),
    };
    Summary::of(&[
        file("sample.bin", &bytes[..FIRST]),
        Item {
            path: "folder".into(),
            dir: true,
            size: 0,
            hash: [0; 32],
        },
        file("folder/check.bin", &bytes[FIRST..]),
    ])
}
fn prepare(dir: &Path, id: Id, reverse: bool) -> Result<Source> {
    let bytes = pattern(id, reverse);
    let file = dir.join("sample.bin");
    let folder = dir.join("folder");
    std::fs::write(&file, &bytes[..FIRST]).map_err(|_| SOURCE)?;
    std::fs::create_dir(&folder).map_err(|_| SOURCE)?;
    std::fs::write(folder.join("check.bin"), &bytes[FIRST..]).map_err(|_| SOURCE)?;
    Source::prepare(&[file, folder], true, || false).map_err(|_| SOURCE)
}

pub(super) async fn outgoing(node: Node, job: Arc<Job>) {
    let result = tokio::time::timeout(DEADLINE, async {
        let grant = job.grant;
        let mut stream = wire::open(&node, grant, None).await?;
        job.check(&node, stream.link())?;
        wire::send(&mut stream, wire::probe(job.transfer)?).await?;
        exchange(&node, grant, stream, job.transfer, Some(job.clone())).await
    })
    .await
    .unwrap_or(Err(TIMEOUT));
    match result {
        Ok(()) => job.end(&node, Phase::Ready, None),
        Err(error) => job.end(&node, Phase::Failed, Some(error)),
    }
}
pub(super) async fn inbound(node: Node, grant: Grant, stream: LowStream, challenge: Id) -> Result<()> {
    {
        let mut book = lock(&node.inner.direct_drop.book);
        book.probes.retain(|_, last| last.elapsed() < Duration::from_secs(10));
        if book.probes.len() >= MAX_ACTIVE || book.probes.contains_key(&grant.peer.device_id) {
            return Err(BUSY);
        }
        book.probes.insert(grant.peer.device_id, Instant::now());
    }
    tokio::time::timeout(DEADLINE, exchange(&node, grant, stream, challenge, None))
        .await
        .map_err(|_| TIMEOUT)?
}

async fn exchange(node: &Node, grant: Grant, mut stream: LowStream, id: Id, job: Option<Arc<Job>>) -> Result<()> {
    let _activity = maintenance::process().enter(ActivityKind::FileTransfer).ok_or(BUSY)?;
    let link = stream.link();
    let effect = stream.effect_validity();
    let check = || {
        if job.as_ref().is_some_and(|j| j.phase().terminal()) {
            return Err(CANCELLED);
        }
        if !effect() || grant.current(node)? != link {
            return Err(UNAVAILABLE);
        }
        Ok(())
    };
    check()?;
    let tmp = tokio::task::spawn_blocking(tempfile::tempdir)
        .await
        .map_err(|_| DESTINATION)?
        .map_err(|_| DESTINATION)?;
    let receiver = job.is_none();
    if let Some(j) = &job {
        let mut p = lock(&j.progress);
        p.row.total = 2 * BYTES;
        p.row.files = 4;
        p.row.folders = 2;
        drop(p);
        j.advance(node, Phase::Transferring, Some(0));
    }
    for reverse in [false, true] {
        check()?;
        let progress = |bytes| {
            if let Some(j) = &job {
                j.advance(
                    node,
                    Phase::Transferring,
                    Some(if reverse { BYTES + bytes } else { bytes }),
                );
            }
        };
        if receiver == reverse {
            let dir = tmp.path().to_path_buf();
            let mut source = Some(
                tokio::task::spawn_blocking(move || prepare(&dir, id, reverse))
                    .await
                    .map_err(|_| SOURCE)??,
            );
            delivery::send_body(&mut stream, &mut source, 0, BYTES, check, progress).await?;
            stream.finish();
        } else {
            let mut target = None;
            let dest = tmp.path().join("received");
            let shape = expected(id, reverse);
            delivery::receive_body(&mut stream, &mut target, &shape, move || Ok(dest), check, progress).await?;
            let current = effect.clone();
            let n = node.clone();
            let active = job.clone();
            tokio::task::spawn_blocking(move || {
                target
                    .ok_or(INTEGRITY)?
                    .finish(|| {
                        current()
                            && grant.current(&n) == Ok(link)
                            && active.as_ref().is_none_or(|j| !j.phase().terminal())
                    })
                    .map_err(|_| INTEGRITY)?;
                Ok::<_, &'static str>(())
            })
            .await
            .map_err(|_| INTEGRITY)??;
        }
    }
    check()?;
    tokio::task::spawn_blocking(move || tmp.close())
        .await
        .map_err(|_| DESTINATION)?
        .map_err(|_| DESTINATION)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_exact_synthetic_tree_for_this_direction_and_challenge_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let source = prepare(dir.path(), [1; 16], true).unwrap();
        let message = wire::manifest(source.items()).unwrap();
        assert!(wire::items(message.clone(), &expected([1; 16], false)).is_err());
        assert!(wire::items(message.clone(), &expected([2; 16], true)).is_err());
        assert_eq!(wire::items(message, &expected([1; 16], true)).unwrap(), source.items());
        let mut items = source.items().to_vec();
        items[2].path = "folder/other.bin".into();
        assert!(wire::items(wire::manifest(&items).unwrap(), &expected([1; 16], true)).is_err());
    }
}
