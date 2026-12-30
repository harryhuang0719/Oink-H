//! Observe one already delivered clipboard representation. Registration and
//! cache completion may race in either order. Neither side calls `request` or
//! retains the Remote, its transport, or any authority over the source.
use super::*;
use crate::model::StandardFormat;

pub(super) struct Observer {
    format: StandardFormat,
    callback: Box<dyn FnOnce(Received) + Send>,
}

pub struct Received {
    rep: Representation,
    native: bool,
    bytes: Option<Arc<memory::Bytes>>,
}
impl std::fmt::Debug for Received {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Received")
            .field("format", &self.rep.standard)
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

impl Received {
    fn new(rep: &Representation, native: bool, bytes: Option<Arc<memory::Bytes>>) -> Self {
        // A translated inline format also has original source bytes in the
        // inventory. Keep only the one representation charged to history.
        let rep = Representation {
            id: rep.id,
            format: rep.format.clone(),
            medium: rep.medium,
            aspect: rep.aspect,
            index: rep.index,
            standard: rep.standard,
            data: match &bytes {
                Some(data) => RepresentationData::Reader {
                    size: ContentSize::Known(data.size),
                },
                None => rep.data.clone(),
            },
        };
        Self { rep, native, bytes }
    }

    pub fn size(&self) -> u64 {
        match &self.bytes {
            Some(bytes) => bytes.size,
            None => match &self.rep.data {
                RepresentationData::Inline(bytes) => bytes.len() as u64,
                _ => unreachable!(),
            },
        }
    }

    /// Conversion runs on a blocking worker, never the network executor.
    pub fn decode(&self, backend: &dyn crate::ClipboardBackend) -> io::Result<ClipData> {
        let data;
        let bytes = if let Some(bytes) = &self.bytes {
            let mut reader = memory::Bytes::reader(bytes);
            data = read_all(&mut reader)?;
            &data
        } else if let RepresentationData::Inline(bytes) = &self.rep.data {
            bytes
        } else {
            unreachable!()
        };
        let mut items = if self.native {
            backend.decode_history(&self.rep, bytes)?
        } else {
            decode_standard(&self.rep, bytes)?
        };
        match (self.rep.standard, items.pop()) {
            (Some(StandardFormat::Text), Some(item @ ClipData::Text(_)))
            | (Some(StandardFormat::Png), Some(item @ ClipData::Png(_))) => Ok(item),
            _ => Err(unavailable(Unavailable::InvalidData)),
        }
    }
}

impl Remote {
    /// Opt in only after the application has admitted a standard, non-private
    /// file selection. The native backend may supply a resolver later.
    pub fn enable_file_history(&self) {
        if *self.0.demand.lock().unwrap() == Demand::Clipboard
            && (1..=namespace::HistoryFiles::MAX_ROOTS).contains(&self.0.inventory.roots.len())
            && !self.0.inventory.has_promises()
        {
            let files = self.0.history_files.get_or_init(Default::default);
            if self.0.cancelled.load(Ordering::Acquire) {
                files.revoke();
            }
        }
    }

    pub fn on_history_data(&self, format: StandardFormat, callback: impl FnOnce(Received) + Send + 'static) {
        if !matches!(format, StandardFormat::Text | StandardFormat::Png)
            || *self.0.demand.lock().unwrap() != Demand::Clipboard
            || self.0.cancelled.load(Ordering::Acquire)
        {
            return;
        }
        let mut observer = self.0.history.lock().unwrap();
        let native = self.0.inventory.platform == self.0.target;
        let cache = self.0.representations.lock().unwrap();
        for rep in self
            .0
            .inventory
            .wanted(self.0.target)
            .filter(|r| r.standard == Some(format))
        {
            let bytes = cache.get(&rep.id).cloned();
            if bytes.is_some() || (native && matches!(rep.data, RepresentationData::Inline(_))) {
                drop(cache);
                drop(observer);
                callback(Received::new(rep, native, bytes));
                return;
            }
        }
        *observer = Some(Observer {
            format,
            callback: Box::new(callback),
        });
    }

    pub(super) fn history_ready(&self, id: RepresentationId, bytes: Arc<memory::Bytes>) {
        let mut slot = self.0.history.lock().unwrap();
        let Some(observer) = slot.as_ref() else { return };
        let Some(rep) = find(&self.0.inventory, id).filter(|rep| rep.standard == Some(observer.format)) else {
            return;
        };
        let observer = slot.take().unwrap();
        drop(slot);
        if !self.0.cancelled.load(Ordering::Acquire) {
            (observer.callback)(Received::new(
                rep,
                self.0.inventory.platform == self.0.target,
                Some(bytes),
            ));
        }
    }
}
