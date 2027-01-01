//! Only root names and an immutable commitment are offered before consent.
//! The allocating data operation must repeat the offer, including its nonce.
use super::*;
pub(super) use dto::DirectDropCode as Code;
use oink_foundation::transfer::LowOptions;
use oink_network::link::{LowError, LowStream};
use oink_protocol::{
    frame::StreamKind,
    v1::{
        Message, RawValue as V, dto,
        schema::{WireDto, WireValue},
    },
};
use storage::Item;

pub(super) const BLOCK: usize = 256 * 1024;
const CONTROL: u64 = 96 * 1024;
const IDLE: Duration = Duration::from_secs(30);

#[derive(PartialEq, Eq)]
pub(super) struct Summary {
    pub names: Vec<String>,
    pub total: u64,
    pub files: u32,
    pub folders: u32,
    hash: [u8; 32],
}
impl Summary {
    pub fn of(items: &[Item]) -> Self {
        let mut names = Vec::new();
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"oink.direct-drop/1\0");
        let mut total = 0;
        let mut folders = 0;
        for item in items {
            if !item.path.contains('/') {
                names.push(item.path.clone());
            }
            folders += u32::from(item.dir);
            total += item.size;
            hasher.update(&(item.path.len() as u32).to_be_bytes());
            hasher.update(item.path.as_bytes());
            hasher.update(&[u8::from(item.dir)]);
            hasher.update(&item.size.to_be_bytes());
            hasher.update(&item.hash);
        }
        Self {
            names,
            total,
            folders,
            files: items.len() as u32 - folders,
            hash: *hasher.finalize().as_bytes(),
        }
    }
    pub fn offer(&self, id: Id, resume: bool) -> Result<Message> {
        dto::DirectDropOffer::from_raw(
            [
                (1, V::Bytes(id.into())),
                (2, V::Array(self.names.iter().cloned().map(V::Text).collect())),
                (3, self.total.write()),
                (4, self.files.write()),
                (5, self.folders.write()),
                (6, V::Bytes(self.hash.into())),
                (7, V::Bool(resume)),
            ]
            .into(),
        )
        .map(Message::DirectDropOffer)
        .map_err(|_| SOURCE)
    }
    pub fn parse(offer: dto::DirectDropOffer) -> Result<(Id, Self, bool)> {
        let transfer = offer.transfer().map_err(|_| INTEGRITY)?.0;
        let files = offer.files().map_err(|_| INTEGRITY)?;
        let folders = offer.folders().map_err(|_| INTEGRITY)?;
        let total = offer.total().map_err(|_| INTEGRITY)?;
        let hash = offer.manifest_hash().map_err(|_| INTEGRITY)?.0;
        let names = offer
            .names()
            .map_err(|_| INTEGRITY)?
            .0
            .into_iter()
            .map(|n| n.0)
            .collect::<Vec<_>>();
        let count = u64::from(files) + u64::from(folders);
        if names.is_empty()
            || names.len() as u64 > count
            || count > storage::MAX_ITEMS as u64
            || total > storage::MAX_BYTES
            || (files == 0 && total != 0)
            || names.iter().any(|name| storage::check_name(name).is_err())
        {
            return Err(INTEGRITY);
        }
        Ok((
            transfer,
            Self {
                names,
                total,
                files,
                folders,
                hash,
            },
            offer.resume().map_err(|_| INTEGRITY)?,
        ))
    }
}

pub(super) fn manifest(items: &[Item]) -> Result<Message> {
    let values = items
        .iter()
        .map(|item| {
            V::Map(
                [
                    (1, V::Text(item.path.clone())),
                    (2, V::Bool(item.dir)),
                    (3, item.size.write()),
                    (4, V::Bytes(item.hash.into())),
                ]
                .into(),
            )
        })
        .collect();
    dto::DirectDropManifest::from_raw([(1, V::Array(values))].into())
        .map(Message::DirectDropManifest)
        .map_err(|_| SOURCE)
}
pub(super) fn items(message: Message, expected: &Summary) -> Result<Vec<Item>> {
    let Message::DirectDropManifest(data) = message else {
        return Err(INTEGRITY);
    };
    let values = data.items().map_err(|_| INTEGRITY)?.0;
    if values.len() != (expected.files + expected.folders) as usize {
        return Err(INTEGRITY);
    }
    let mut items = Vec::with_capacity(values.len());
    for value in values {
        items.push(Item {
            path: value.path().map_err(|_| INTEGRITY)?.0,
            dir: value.directory().map_err(|_| INTEGRITY)?,
            size: value.size().map_err(|_| INTEGRITY)?,
            hash: value.digest().map_err(|_| INTEGRITY)?.0,
        });
    }
    storage::validate(&items).map_err(|_| INTEGRITY)?;
    if Summary::of(&items) != *expected {
        return Err(INTEGRITY);
    }
    Ok(items)
}

pub(super) fn chunk(offset: u64, bytes: Vec<u8>) -> Result<Message> {
    dto::DirectDropChunk::from_raw([(1, offset.write()), (2, V::Bytes(bytes))].into())
        .map(Message::DirectDropChunk)
        .map_err(|_| SOURCE)
}
pub(super) async fn send_chunk(stream: &mut LowStream, offset: u64, bytes: Vec<u8>) -> Result<Vec<u8>> {
    let total = offset + bytes.len() as u64;
    let message = chunk(offset, bytes)?;
    tokio::time::timeout(IDLE, stream.send(&message))
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(low_error)?;
    take_chunk(message, offset, total)
}
/// Move the validated payload out of the DTO. Do not copy a block to append it.
pub(super) fn take_chunk(message: Message, offset: u64, total: u64) -> Result<Vec<u8>> {
    let Message::DirectDropChunk(data) = message else {
        return Err(INTEGRITY);
    };
    if data.offset().map_err(|_| INTEGRITY)? != offset {
        return Err(INTEGRITY);
    }
    let Some(V::Bytes(bytes)) = data.into_raw().remove(&2) else {
        return Err(INTEGRITY);
    };
    if bytes.is_empty() || bytes.len() as u64 != (total.checked_sub(offset).ok_or(INTEGRITY)?).min(BLOCK as u64) {
        return Err(INTEGRITY);
    }
    Ok(bytes)
}
pub(super) fn reply(id: Id, code: Code, offset: u64) -> Result<Message> {
    dto::DirectDropReply::from_raw([(1, V::Bytes(id.into())), (2, code.write()), (3, offset.write())].into())
        .map(Message::DirectDropReply)
        .map_err(|_| INTEGRITY)
}
pub(super) fn decision(message: Message, transfer: Id, total: u64) -> Result<(Code, u64)> {
    let Message::DirectDropReply(reply) = message else {
        return Err(INTEGRITY);
    };
    let code = reply.code().map_err(|_| INTEGRITY)?;
    let offset = reply.offset().map_err(|_| INTEGRITY)?;
    if reply.transfer().map_err(|_| INTEGRITY)?.0 != transfer
        || offset > total
        || (code == Code::Stored && offset != total)
        || matches!(code, Code::Unknown(_))
    {
        return Err(INTEGRITY);
    }
    Ok((code, offset))
}

pub(super) fn signal(transfer: Id, cancel_source: bool) -> Result<Message> {
    dto::DirectDropSignal::from_raw([(1, V::Bytes(transfer.into())), (2, V::Bool(cancel_source))].into())
        .map(Message::DirectDropSignal)
        .map_err(|_| INTEGRITY)
}
pub(super) fn probe(challenge: Id) -> Result<Message> {
    dto::DirectDropProbe::from_raw([(1, V::Bytes(challenge.into()))].into())
        .map(Message::DirectDropProbe)
        .map_err(|_| INTEGRITY)
}

fn low_error(e: LowError) -> &'static str {
    match e {
        LowError::Budget | LowError::TooLarge => INTEGRITY,
        LowError::Unavailable(_) | LowError::Interrupted | LowError::Io(_) => UNAVAILABLE,
    }
}
pub(super) async fn open(node: &Node, grant: Grant, data: Option<u64>) -> Result<LowStream> {
    let link = grant.current(node)?;
    // The short consent exchange never holds a paced bulk slot open while
    // someone decides. The regular operation includes the bounded manifest.
    let send_max = if grant.probe {
        512 * 1024
    } else {
        data.map_or(CONTROL, |bytes| (5 << 20) + bytes + bytes.div_ceil(BLOCK as u64) * 128)
    };
    let receive_max = if grant.probe { send_max } else { CONTROL };
    let budget = LowOptions {
        send_max,
        receive_max,
        operation_max: send_max + receive_max,
    };
    tokio::time::timeout(
        IDLE,
        node.links()
            .map_err(|_| UNAVAILABLE)?
            .open_low(link, StreamKind::DirectDrop, budget),
    )
    .await
    .map_err(|_| UNAVAILABLE)?
    .map_err(|_| UNAVAILABLE)
}
pub(super) async fn send(stream: &mut LowStream, message: Message) -> Result<()> {
    tokio::time::timeout(IDLE, stream.send(&message))
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(low_error)
}
pub(super) async fn receive(stream: &mut LowStream) -> Result<Message> {
    tokio::time::timeout(IDLE, stream.recv())
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(low_error)?
        .ok_or(INTEGRITY)
}
pub(super) async fn eof(stream: &mut LowStream) -> Result<()> {
    if tokio::time::timeout(IDLE, stream.recv())
        .await
        .map_err(|_| UNAVAILABLE)?
        .map_err(low_error)?
        .is_some()
    {
        return Err(INTEGRITY);
    }
    if !stream.effect_validity()() {
        return Err(UNAVAILABLE);
    }
    Ok(())
}
