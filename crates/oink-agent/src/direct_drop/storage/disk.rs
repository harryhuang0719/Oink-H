use super::invalid;
use oink_clipboard::cache::is_link;
use std::{
    fs::{self, File},
    io::{self, Read},
    path::{Component, Path, PathBuf},
    time::SystemTime,
};

pub(super) type Identity = [u64; 2];

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Stamp {
    pub id: Identity,
    pub dir: bool,
    pub size: u64,
    modified: SystemTime,
    #[cfg(unix)]
    changed: (i64, i64),
}

impl Stamp {
    #[cfg(unix)]
    fn from_meta(meta: fs::Metadata) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        if !(meta.is_dir() || meta.is_file() && meta.nlink() == 1) {
            return Err(invalid());
        }
        Ok(Self {
            id: [meta.dev(), meta.ino()],
            dir: meta.is_dir(),
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified: meta.modified()?,
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    pub fn at(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        {
            Self::from_meta(fs::symlink_metadata(path)?)
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::{
                FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES,
            };
            let file = fs::OpenOptions::new()
                .access_mode(FILE_READ_ATTRIBUTES)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(path)?;
            Self::of(&file)
        }
    }

    pub fn of(file: &File) -> io::Result<Self> {
        let meta = file.metadata()?;
        #[cfg(unix)]
        {
            Self::from_meta(meta)
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
            if is_link(&meta) || !(meta.is_file() || meta.is_dir()) {
                return Err(invalid());
            }
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            // SAFETY: the borrowed File and writable fixed-size output outlive this call.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if meta.is_file() && info.nNumberOfLinks != 1 {
                return Err(invalid());
            }
            Ok(Self {
                id: [
                    u64::from(info.dwVolumeSerialNumber),
                    u64::from(info.nFileIndexHigh) << 32 | u64::from(info.nFileIndexLow),
                ],
                dir: meta.is_dir(),
                size: if meta.is_dir() { 0 } else { meta.len() },
                modified: meta.modified()?,
            })
        }
    }

    pub fn check(&self, actual: Self) -> io::Result<()> {
        if *self != actual {
            return Err(invalid());
        }
        Ok(())
    }

    pub fn open(&self, path: &Path) -> io::Result<File> {
        self.check(Self::at(path)?)?;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            // Even a last-moment swap to a FIFO must not block a worker.
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        let file = options.open(path)?;
        self.check(Self::of(&file)?)?;
        Ok(file)
    }

    /// Hash exactly the captured size, not an unbounded stream from a file
    /// that may be growing. Check both the handle and its name afterwards.
    pub fn digest(
        &self,
        path: &Path,
        scratch: &mut [u8],
        mut block: impl FnMut(&[u8]),
        cancelled: impl Fn() -> bool,
    ) -> io::Result<[u8; 32]> {
        let mut file = self.open(path)?;
        let mut hash = blake3::Hasher::new();
        let mut remaining = self.size;
        while remaining != 0 {
            if cancelled() {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let n = remaining.min(scratch.len() as u64) as usize;
            file.read_exact(&mut scratch[..n])?;
            hash.update(&scratch[..n]);
            block(&scratch[..n]);
            remaining -= n as u64;
        }
        self.check(Self::of(&file)?)?;
        self.check(Self::at(path)?)?;
        Ok(hash.finalize().into())
    }
}

/// Only native absolute paths from the local user / local destination policy.
/// Strip trailing separators before lstat and do not follow ancestor links.
pub(super) fn local_path(path: &Path, create_dirs: bool) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(invalid());
    }
    let mut result = PathBuf::new();
    let mut parts = path.components().peekable();
    while let Some(part) = parts.next() {
        match part {
            Component::ParentDir => return Err(invalid()),
            #[cfg(windows)]
            Component::Prefix(p) => {
                use std::path::Prefix;
                if !matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)) {
                    return Err(invalid());
                }
            }
            #[cfg(windows)]
            Component::Normal(name) => super::check_name(name.to_str().ok_or_else(invalid)?)?,
            _ => {}
        }
        result.push(part);
        if !matches!(part, Component::Normal(_)) || !create_dirs && parts.peek().is_none() {
            continue;
        }
        // Darwin supplies /var/folders/... as the per-user temporary root.
        #[cfg(target_os = "macos")]
        if result == Path::new("/var") || result == Path::new("/tmp") {
            result = Path::new("/private").join(part);
        }
        let metadata = match fs::symlink_metadata(&result) {
            Err(e) if create_dirs && e.kind() == io::ErrorKind::NotFound => {
                match fs::create_dir(&result) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                fs::symlink_metadata(&result)?
            }
            value => value?,
        };
        if !metadata.is_dir() || is_link(&metadata) {
            return Err(invalid());
        }
    }
    Ok(result)
}

#[cfg(unix)]
pub(super) fn private_stage(root: &Path) -> io::Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let stage = tempfile::Builder::new()
        .prefix(".oink-drop-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in(root)?;
    // Stage owns cleanup and checks identity before removing the directory.
    Ok(stage.keep())
}

#[cfg(windows)]
pub(super) use super::windows::{move_new, private_stage};

// A check followed by std::fs::rename can silently replace even an existing
// empty directory. Fail closed on volumes without exclusive rename.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub(super) fn move_new(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let from = CString::new(from.as_os_str().as_bytes())?;
    let to = CString::new(to.as_os_str().as_bytes())?;
    #[cfg(target_os = "macos")]
    // SAFETY: both path strings are live and nul-terminated for the call.
    let result = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    // SAFETY: both path strings are live and nul-terminated for the call.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub(super) fn move_new(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::ErrorKind::Unsupported.into())
}
