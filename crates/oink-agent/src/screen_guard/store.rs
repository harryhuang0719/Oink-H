//! This file belongs to this machine's user backend. It is not a setting,
//! a profile, a peer Fact or part of the Windows pre-login export.
use super::{Problem, Source, digest};
use oink_display::physical::{Screen, valid};
use serde::{Deserialize, Serialize};
use std::{fs, io::Read, path::Path};

const FILE: &str = "physical-screens.json";
const MAX_BYTES: u64 = 512 * 1024;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Record {
    version: u8,
    owner: [u8; 32],
    pub source: Source,
    pub saved: Vec<Screen>,
    /// If different, retain the actual pre-extension desktop without
    /// promoting an unexplained change over the last approved baseline.
    pub before_extension: Option<Vec<Screen>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Envelope {
    record: Record,
    checksum: [u8; 32],
}

impl Record {
    pub fn new(owner: [u8; 32], source: Source, saved: Vec<Screen>) -> Self {
        Self {
            version: 1,
            owner,
            source,
            saved,
            before_extension: None,
        }
    }

    fn valid_for(&self, owner: [u8; 32]) -> bool {
        self.version == 1
            && self.owner == owner
            && valid(&self.saved)
            && self.before_extension.as_ref().is_none_or(|v| valid(v))
    }

    pub fn load(root: &Path, owner: [u8; 32]) -> Result<Option<Self>, Problem> {
        let path = root.join(FILE);
        let meta = match fs::symlink_metadata(&path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(Problem::Storage),
        };
        if !meta.is_file() || meta.len() > MAX_BYTES {
            return Err(Problem::InvalidSnapshot);
        }
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(path).map_err(|_| Problem::Storage)?;
        let meta = file.metadata().map_err(|_| Problem::Storage)?;
        if !meta.is_file() {
            return Err(Problem::InvalidSnapshot);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            // SAFETY: a no-argument query of the current process identity.
            if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 || meta.nlink() != 1 {
                return Err(Problem::InvalidSnapshot);
            }
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                return Err(Problem::InvalidSnapshot);
            }
        }
        let mut bytes = Vec::with_capacity(meta.len().min(MAX_BYTES) as usize);
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| Problem::Storage)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Problem::InvalidSnapshot);
        }
        let Envelope { record, checksum } = serde_json::from_slice(&bytes).map_err(|_| Problem::InvalidSnapshot)?;
        if !record.valid_for(owner) || digest(&record) != checksum {
            return Err(Problem::InvalidSnapshot);
        }
        Ok(Some(record))
    }

    pub fn save(self, root: &Path) -> Result<(), Problem> {
        if !self.valid_for(self.owner) {
            return Err(Problem::InvalidSnapshot);
        }
        let bytes = serde_json::to_vec(&Envelope {
            checksum: digest(&self),
            record: self,
        })
        .map_err(|_| Problem::Storage)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(Problem::Storage);
        }
        oink_foundation::storage::atomic_write(&root.join(FILE), &bytes).map_err(|_| Problem::Storage)
    }
}
