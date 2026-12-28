//! Process startup policy shared by Oink executables.

/// macOS display helpers only accept a private socket from their own executable.
#[cfg(target_os = "macos")]
pub fn same_executable_parent(socket: &std::os::unix::net::UnixStream) -> bool {
    use std::{
        ffi::OsStr,
        os::{fd::AsRawFd, unix::ffi::OsStrExt},
        path::Path,
    };
    let mut peer: libc::pid_t = 0;
    let mut size = size_of_val(&peer) as libc::socklen_t;
    // SAFETY: the socket is live, and the output and its length point at
    // writable storage of the size required by LOCAL_PEERPID.
    let result = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::SOL_LOCAL,
            libc::LOCAL_PEERPID,
            (&mut peer as *mut libc::pid_t).cast(),
            &mut size,
        )
    };
    // SAFETY: getppid has no preconditions.
    if result != 0 || size as usize != size_of_val(&peer) || peer <= 1 || peer != unsafe { libc::getppid() } {
        return false;
    }
    let mut path = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: valid positive PID and writable path buffer with its actual length.
    let n = unsafe { libc::proc_pidpath(peer, path.as_mut_ptr().cast(), path.len() as u32) };
    if n <= 0 {
        return false;
    }
    let bytes = path.split(|b| *b == 0).next().unwrap_or_default();
    let parent = Path::new(OsStr::from_bytes(bytes));
    // Launch Services, shell symlinks and relative CLI invocations may spell
    // the same executable differently. Compare resolved files, never basenames.
    let Ok(parent) = parent.canonicalize() else {
        return false;
    };
    std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .is_ok_and(|current| current == parent)
}

/// Set Windows process scheduling to Normal; other platforms are unchanged.
///
/// Call as the first action in `main`, before argument dispatch (including
/// `--autostart`, `--service` and same-executable helpers), logging or application
/// threads. A failure must be reported by the caller before continuing startup.
/// This does not change relative thread priority settings, priority boosts or
/// audio MMCSS.
pub fn initialize_priority() -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, NORMAL_PRIORITY_CLASS, SetPriorityClass};
        // Task Scheduler defaults to Priority 7 (BelowNormal); Windows inherits
        // Idle/BelowNormal from a launcher unless explicitly overridden. Setting a
        // child's class after spawning is too late: it may
        // already have spawned its own host. Normalize at every entry point,
        // including helper dispatch, so unrelated launchers cannot set our policy.
        // Reproduced with Task Scheduler on Windows 11. Normal restores ordinary
        // scheduling; High/Realtime would let unrelated UI/network/logging work
        // compete with other apps and system work. Per-thread/MMCSS scheduling
        // remains the subsystem's decision.
        // SAFETY: the pseudo-handle refers to this process and needs no closing;
        // NORMAL_PRIORITY_CLASS is a documented, non-realtime scheduling class.
        if unsafe { SetPriorityClass(GetCurrentProcess(), NORMAL_PRIORITY_CLASS) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}
