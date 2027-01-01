use super::{
    Item,
    disk::{Identity, Stamp, local_path, move_new, private_stage},
    invalid, validate,
};
use oink_foundation::storage::create_private_new;
use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, Write},
    path::{Path, PathBuf},
};

struct Stage {
    path: PathBuf,
    dirs: HashMap<PathBuf, Identity>,
    published: bool,
}

impl Stage {
    fn new(root: &Path) -> io::Result<Self> {
        let path = private_stage(root)?;
        let stamp = Stamp::at(&path).inspect_err(|_| {
            // No children have been created; never recursively delete a path
            // whose identity we couldn't establish.
            let _ = fs::remove_dir(&path);
        })?;
        if !stamp.dir {
            return Err(invalid());
        }
        let dirs = HashMap::from([(path.clone(), stamp.id)]);
        Ok(Self {
            path,
            dirs,
            published: false,
        })
    }

    fn check_dir(&self, path: &Path) -> io::Result<()> {
        let stamp = Stamp::at(path)?;
        if !stamp.dir || self.dirs.get(path) != Some(&stamp.id) {
            return Err(invalid());
        }
        Ok(())
    }

    fn path_for(&self, item: &Item) -> PathBuf {
        // In particular, don't push a slash-separated string onto a verbatim
        // Windows path. Each component has passed portable validation.
        let mut path = self.path.clone();
        path.extend(item.path.split('/'));
        path
    }

    fn child(&self, item: &Item) -> io::Result<PathBuf> {
        let path = self.path_for(item);
        self.check_dir(path.parent().ok_or_else(invalid)?)?;
        Ok(path)
    }

    fn publish<G>(mut self, stamp: &str, gate: impl Fn() -> io::Result<G>) -> io::Result<(PathBuf, G)> {
        for suffix in 1..=1000 {
            let name = if suffix == 1 {
                format!("Oink Drop {stamp}")
            } else {
                format!("Oink Drop {stamp} ({suffix})")
            };
            let target = self.path.with_file_name(name);
            self.check_dir(&self.path)?;
            let guard = gate()?;
            match move_new(&self.path, &target) {
                Ok(()) => {
                    self.published = true;
                    return Ok((target, guard));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::ErrorKind::AlreadyExists.into())
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        if !self.published && self.check_dir(&self.path).is_ok() {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

pub(in crate::direct_drop) struct Incoming {
    // Close an incomplete writer before Stage cleanup, including on Windows.
    writer: Option<File>,
    stage: Stage,
    items: Vec<Item>,
    index: usize,
    written: u64,
    offset: u64,
    total: u64,
    failed: bool,
}

impl Incoming {
    pub(in crate::direct_drop) fn new(root: &Path, items: Vec<Item>) -> io::Result<Self> {
        let total = validate(&items)?;
        let mut stage = Stage::new(&local_path(root, true)?)?;
        // Exclusive creation also catches filesystem-specific aliases not
        // covered by Unicode case folding, without ever merging directories.
        for item in items.iter().filter(|item| item.size == 0) {
            let path = stage.child(item)?;
            if item.dir {
                fs::create_dir(&path)?;
                let stamp = Stamp::at(&path)?;
                if !stamp.dir {
                    return Err(invalid());
                }
                stage.dirs.insert(path, stamp.id);
            } else {
                create_private_new(&path)?;
            }
        }
        Ok(Self {
            writer: None,
            stage,
            items,
            index: 0,
            written: 0,
            offset: 0,
            total,
            failed: false,
        })
    }

    pub(in crate::direct_drop) fn offset(&self) -> u64 {
        self.offset
    }

    pub(in crate::direct_drop) fn append(&mut self, offset: u64, mut bytes: &[u8]) -> io::Result<()> {
        if self.failed || offset != self.offset || bytes.len() as u64 > self.total - offset {
            return Err(invalid());
        }
        // A partial OS write is not a resumable protocol boundary. Never
        // advertise its offset, retry it in place, or publish after an error.
        self.failed = true;
        while !bytes.is_empty() {
            while self.items[self.index].size == 0 {
                self.index += 1;
            }
            let item = &self.items[self.index];
            if self.writer.is_none() {
                self.writer = Some(create_private_new(&self.stage.child(item)?)?);
            }
            let n = (item.size - self.written).min(bytes.len() as u64) as usize;
            let file = self.writer.as_mut().ok_or_else(invalid)?;
            file.write_all(&bytes[..n])?;
            self.written += n as u64;
            bytes = &bytes[n..];
            if self.written == item.size {
                file.sync_all()?;
                self.writer = None;
                self.index += 1;
                self.written = 0;
            }
            self.offset += n as u64;
        }
        self.failed = false;
        Ok(())
    }

    pub(in crate::direct_drop) fn finish(self, allowed: impl Fn() -> bool) -> io::Result<PathBuf> {
        self.finish_gated(&allowed, || check_grant(&allowed))
            .map(|(path, ())| path)
    }

    /// The caller's guard serializes the final permission check and rename
    /// with cancellation, and remains held until the caller records the receipt.
    pub(in crate::direct_drop) fn finish_gated<G>(
        self,
        allowed: impl Fn() -> bool,
        gate: impl Fn() -> io::Result<G>,
    ) -> io::Result<(PathBuf, G)> {
        if self.failed || self.offset != self.total {
            return Err(invalid());
        }
        // Verify the actual staged files, including the prefix from before a
        // reconnect. Hashing the incoming buffers alone wouldn't catch damage
        // to an earlier file while the rest of the transfer was in flight.
        let mut scratch = vec![0; self.total.min(256 << 10) as usize];
        let mut verified = Vec::with_capacity(self.items.len() + 1 - self.stage.dirs.len());
        for item in self.items.iter().filter(|item| !item.dir) {
            check_grant(&allowed)?;
            let path = self.stage.child(item)?;
            let stamp = Stamp::at(&path)?;
            if stamp.dir
                || stamp.size != item.size
                || stamp.digest(&path, &mut scratch, |_| {}, || !allowed())? != item.hash
            {
                return Err(invalid());
            }
            verified.push((item, stamp));
        }
        // Verify the closed namespace too: no extra entries, replaced parents,
        // or missing empty directories can ride along with an otherwise valid file.
        let mut left = self.items.len();
        for dir in self.stage.dirs.keys() {
            check_grant(&allowed)?;
            self.stage.check_dir(dir)?;
            for child in fs::read_dir(dir)? {
                child?;
                left = left.checked_sub(1).ok_or_else(invalid)?;
            }
        }
        if left != 0 {
            return Err(invalid());
        }
        // Hashing a later large file can take time. Recheck earlier files
        // immediately before publication, without another pass over the data.
        for (item, stamp) in verified {
            check_grant(&allowed)?;
            stamp.check(Stamp::at(&self.stage.path_for(item))?)?;
        }
        self.stage.publish(&oink_clipboard::received::local_stamp(), gate)
    }
}

fn check_grant(allowed: &impl Fn() -> bool) -> io::Result<()> {
    if allowed() {
        Ok(())
    } else {
        Err(io::ErrorKind::PermissionDenied.into())
    }
}
