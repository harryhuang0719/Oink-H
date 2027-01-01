use super::{
    Item, MAX_ITEMS, MAX_PATH, MAX_ROOTS, check_name,
    disk::{Stamp, local_path},
    invalid, validate,
};
use std::{
    fs::{self, File},
    io::{self, Read, Seek, SeekFrom},
    path::PathBuf,
};

// A peer may resume anywhere, including halfway through a file. Authenticate
// the containing block *before* handing out any bytes, not just at EOF. The
// private index takes at most 8 MiB for 256 GiB, plus one tail per large file.
const BLOCK: usize = 1 << 20;

struct Entry {
    path: PathBuf,
    stamp: Stamp,
    end: u64,
    first_block: usize,
}

struct Reader {
    index: usize,
    file: File,
    cached: Option<u64>,
}

#[derive(Default)]
pub(in crate::direct_drop) struct Source {
    items: Vec<Item>,
    entries: Vec<Entry>,
    blocks: Vec<[u8; 32]>,
    scratch: Vec<u8>,
    reader: Option<Reader>,
    total: u64,
}

impl Source {
    pub(in crate::direct_drop) fn prepare(
        paths: &[PathBuf],
        skip_ds_store: bool,
        cancelled: impl Fn() -> bool,
    ) -> io::Result<Self> {
        if paths.is_empty() || paths.len() > MAX_ROOTS {
            return Err(invalid());
        }
        let mut source = Self::default();
        for root in paths {
            check_cancel(&cancelled)?;
            source.add(local_path(root, false)?, None, skip_ds_store)?;
        }
        // The manifest doubles as a bounded breadth-first worklist. Finish
        // discovery and reject all conflicts/size limits before hashing data.
        let mut index = 0;
        while index < source.entries.len() {
            check_cancel(&cancelled)?;
            let entry = &source.entries[index];
            if entry.stamp.dir {
                entry.stamp.check(Stamp::at(&entry.path)?)?;
                let mut children = Vec::new();
                for child in fs::read_dir(&entry.path)? {
                    check_cancel(&cancelled)?;
                    let child = child?;
                    let name = child.file_name();
                    if skip_ds_store && name == ".DS_Store" && child.file_type()?.is_file() {
                        continue;
                    }
                    if source.entries.len() + children.len() >= MAX_ITEMS {
                        return Err(invalid());
                    }
                    children.push(name);
                }
                children.sort_unstable();
                for child in children {
                    check_cancel(&cancelled)?;
                    source.add(source.entries[index].path.join(child), Some(index), false)?;
                }
                let entry = &source.entries[index];
                entry.stamp.check(Stamp::at(&entry.path)?)?;
            }
            index += 1;
        }
        source.total = validate(&source.items)?;
        let largest = source.items.iter().map(|item| item.size).max().unwrap_or_default();
        source.scratch.resize(largest.min(BLOCK as u64) as usize, 0);
        let mut end = 0;
        for (item, entry) in source.items.iter_mut().zip(&mut source.entries) {
            check_cancel(&cancelled)?;
            end += item.size;
            entry.end = end;
            if item.dir {
                entry.stamp.check(Stamp::at(&entry.path)?)?;
                continue;
            }
            entry.first_block = source.blocks.len();
            let multiple = item.size > BLOCK as u64;
            item.hash = entry.stamp.digest(
                &entry.path,
                &mut source.scratch,
                |bytes| {
                    if multiple {
                        source.blocks.push(blake3::hash(bytes).into());
                    }
                },
                &cancelled,
            )?;
        }
        check_cancel(&cancelled)?;
        Ok(source)
    }

    fn add(&mut self, path: PathBuf, parent: Option<usize>, skip_ds_store: bool) -> io::Result<()> {
        let name = path.file_name().and_then(|name| name.to_str()).ok_or_else(invalid)?;
        check_name(name)?;
        let relative = match parent {
            Some(i) => format!("{}/{name}", self.items[i].path),
            None => name.to_owned(),
        };
        if relative.len() > MAX_PATH {
            return Err(invalid());
        }
        let stamp = Stamp::at(&path)?;
        if skip_ds_store && !stamp.dir && name == ".DS_Store" {
            return Ok(());
        }
        self.items.push(Item {
            path: relative,
            dir: stamp.dir,
            size: stamp.size,
            hash: if !stamp.dir && stamp.size == 0 {
                blake3::hash(&[]).into()
            } else {
                [0; 32]
            },
        });
        self.entries.push(Entry {
            path,
            stamp,
            end: 0,
            first_block: 0,
        });
        Ok(())
    }

    pub(in crate::direct_drop) fn items(&self) -> &[Item] {
        &self.items
    }

    pub(in crate::direct_drop) fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        if offset > self.total || offset < self.total && buf.is_empty() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut pos = offset;
        while pos < self.total && pos - offset < buf.len() as u64 {
            let index = self.entries.partition_point(|entry| entry.end <= pos);
            let entry = &self.entries[index];
            let item = &self.items[index];
            let mut reader = match self.reader.take() {
                Some(reader) if reader.index == index => reader,
                _ => Reader {
                    index,
                    file: entry.stamp.open(&entry.path)?,
                    cached: None,
                },
            };
            let mut within = pos - (entry.end - item.size);
            while pos < entry.end && pos - offset < buf.len() as u64 {
                let block = within / BLOCK as u64;
                let start = block * BLOCK as u64;
                let len = (item.size - start).min(BLOCK as u64) as usize;
                if reader.cached != Some(block) {
                    if start != reader.cached.map_or(0, |last| (last + 1) * BLOCK as u64) {
                        reader.file.seek(SeekFrom::Start(start))?;
                    }
                    reader.file.read_exact(&mut self.scratch[..len])?;
                    let expected = if item.size <= BLOCK as u64 {
                        item.hash
                    } else {
                        self.blocks[entry.first_block + block as usize]
                    };
                    if blake3::hash(&self.scratch[..len]).as_bytes() != &expected {
                        return Err(invalid());
                    }
                    reader.cached = Some(block);
                }
                let available = &self.scratch[(within - start) as usize..len];
                let dest = &mut buf[(pos - offset) as usize..];
                let n = dest.len().min(available.len());
                dest[..n].copy_from_slice(&available[..n]);
                pos += n as u64;
                within += n as u64;
            }
            entry.stamp.check(Stamp::of(&reader.file)?)?;
            if pos == entry.end {
                entry.stamp.check(Stamp::at(&entry.path)?)?;
            } else {
                self.reader = Some(reader);
            }
        }
        Ok((pos - offset) as usize)
    }
}

fn check_cancel(cancelled: &impl Fn() -> bool) -> io::Result<()> {
    if cancelled() {
        Err(io::ErrorKind::Interrupted.into())
    } else {
        Ok(())
    }
}
