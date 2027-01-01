//! The wire namespace never contains native paths. Only a local selection can
//! open a source; only an accepted offer can allocate a destination tree.
use std::{
    collections::{HashMap, HashSet},
    io,
};

use oink_clipboard::sync::files::{TargetOs, sanitize_component};
use unicode_casefold::UnicodeCaseFold;

mod disk;
mod incoming;
mod source;
#[cfg(test)]
mod tests;
#[cfg(windows)]
mod windows;

pub(super) use incoming::Incoming;
pub(super) use source::Source;

pub(super) const MAX_ITEMS: usize = 4096;
pub(super) const MAX_PATH: usize = 1024;
pub(super) const MAX_ROOTS: usize = 64;
pub(super) const MAX_BYTES: u64 = 256 << 30;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Item {
    pub path: String,
    pub dir: bool,
    pub size: u64,
    pub hash: [u8; 32],
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(super) fn check_name(name: &str) -> io::Result<()> {
    // Reject, never silently rename: sender and receiver must see the same
    // selection. This includes Win32 device names, ADS, and trailing dots.
    if name.len() > 255
        || name
            .chars()
            .any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        || sanitize_component(name, TargetOs::Windows) != name
    {
        return Err(invalid());
    }
    Ok(())
}

pub(super) fn validate(items: &[Item]) -> io::Result<u64> {
    if items.is_empty() || items.len() > MAX_ITEMS {
        return Err(invalid());
    }
    let mut dirs = HashMap::new();
    let mut names = HashSet::new();
    let mut roots = 0;
    let mut total = 0;
    for (index, item) in items.iter().enumerate() {
        if item.path.len() > MAX_PATH || item.size > MAX_BYTES - total {
            return Err(invalid());
        }
        // All earlier directory paths are canonical by induction. Require
        // the exact spelling of the parent, even on a case-insensitive disk.
        let (parent, name) = match item.path.rsplit_once('/') {
            Some((parent, name)) => (Some(*dirs.get(parent).ok_or_else(invalid)?), name),
            None => {
                roots += 1;
                if roots > MAX_ROOTS {
                    return Err(invalid());
                }
                (None, item.path.as_str())
            }
        };
        check_name(name)?;
        if !names.insert((parent, name.case_fold().collect::<String>())) {
            return Err(invalid());
        }
        if item.dir {
            if item.size != 0 || item.hash != [0; 32] {
                return Err(invalid());
            }
            dirs.insert(item.path.as_str(), index);
        } else if item.size == 0 && item.hash != *blake3::hash(&[]).as_bytes() {
            return Err(invalid());
        }
        total += item.size;
    }
    Ok(total)
}
