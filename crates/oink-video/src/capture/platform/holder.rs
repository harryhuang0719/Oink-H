//! WindowServer can keep a reconfigured CGVirtualDisplay until its process
//! exits, even after the final ARC release. Own one display per short-lived
//! copy of the host. The parent retains capture, input, permissions and AX.

use super::{
    oink_vdisplay_create, oink_vdisplay_destroy, oink_vdisplay_keeps_awake, oink_vdisplay_refresh_rate,
    oink_vdisplay_resize, take_string,
};
use anyhow::{Context, Result, bail};
use oink_foundation::process::same_executable_parent;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env,
    ffi::{OsStr, c_void},
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, OwnedFd},
        unix::net::UnixStream,
    },
    process::{Child, Command, ExitCode, Stdio},
    ptr::NonNull,
    thread,
    time::{Duration, Instant},
};

const ARG: &str = "--oink-display-owner";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_BYTES: usize = 2048;

#[derive(Serialize, Deserialize)]
struct Create {
    serial: u32,
    points: (u32, u32),
}

#[derive(Serialize, Deserialize)]
struct Resize {
    points: (u32, u32),
    density: u32,
    hz: u32,
}

fn send(socket: &mut UnixStream, message: &impl Serialize) -> io::Result<()> {
    let bytes = serde_json::to_vec(message).map_err(io::Error::other)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::ErrorKind::InvalidData.into());
    }
    socket.write_all(&(bytes.len() as u16).to_le_bytes())?;
    socket.write_all(&bytes)
}

fn receive<T: DeserializeOwned>(socket: &mut UnixStream) -> io::Result<T> {
    let mut size = [0; 2];
    socket.read_exact(&mut size)?;
    let mut buf = [0; MAX_BYTES];
    let data = buf
        .get_mut(..usize::from(u16::from_le_bytes(size)))
        .ok_or(io::ErrorKind::InvalidData)?;
    socket.read_exact(data)?;
    serde_json::from_slice(data).map_err(io::Error::other)
}

pub(super) struct Owner {
    child: Child,
    socket: UnixStream,
}

impl Owner {
    pub(super) fn create(serial: u32, points: (u32, u32)) -> Result<(Self, u32)> {
        let (socket, other) = UnixStream::pair()?;
        socket.set_read_timeout(Some(TIMEOUT))?;
        socket.set_write_timeout(Some(TIMEOUT))?;
        let child = Command::new(env::current_exe()?.canonicalize()?)
            .arg(ARG)
            .stdin(Stdio::from(OwnedFd::from(other)))
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("cannot start virtual display owner")?;
        let mut owner = Self { child, socket };
        let (id, refresh_hz, keeps_awake): (u32, u32, bool) = owner.request(&Create { serial, points })?;
        tracing::info!(
            display = id,
            refresh_hz,
            keeps_awake,
            ?points,
            "extended display created"
        );
        Ok((owner, id))
    }

    pub(super) fn resize(&mut self, points: (u32, u32), density: u32, hz: u32) -> Result<(u32, u32)> {
        self.request(&Resize { points, density, hz })
    }

    fn request<T: DeserializeOwned>(&mut self, command: &impl Serialize) -> Result<T> {
        send(&mut self.socket, command)?;
        let reply: Result<T, String> = receive(&mut self.socket).context("virtual display owner did not respond")?;
        reply.map_err(anyhow::Error::msg)
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // EOF also works when the backend dies without running destructors.
        let _ = self.socket.shutdown(Shutdown::Both);
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(Duration::from_millis(10)),
                Err(_) => break,
            }
        }
        // A stuck Quartz transaction must not strand an invisible monitor.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Dispatch before the host registers itself as the running application.
#[doc(hidden)]
pub fn run_display_owner() -> Option<ExitCode> {
    let mut args = env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(ARG)) {
        return None;
    }
    let Ok(input) = io::stdin().as_fd().try_clone_to_owned() else {
        return Some(ExitCode::FAILURE);
    };
    let socket = UnixStream::from(input);
    if args.next().is_some() || !same_executable_parent(&socket) {
        return Some(ExitCode::FAILURE);
    }
    Some(match crate::appkit_host::run(move || serve(socket)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    })
}

/// Confined to the owner's worker thread. Never sent over the socket.
struct Native(NonNull<c_void>);

impl Native {
    fn create(request: Create) -> Result<(Self, u32)> {
        let mut id = 0;
        let mut error = std::ptr::null_mut();
        // SAFETY: Plain arguments with writable out-pointers for the duration of the call.
        let ptr =
            unsafe { oink_vdisplay_create(request.serial, request.points.0, request.points.1, &mut id, &mut error) };
        // SAFETY: Consume the optional owned native error once.
        let problem = unsafe { take_string(error) };
        let Some(handle) = NonNull::new(ptr) else {
            bail!(problem.unwrap_or_else(|| "the extended display could not be created".into()));
        };
        Ok((Self(handle), id))
    }

    fn resize(&mut self, request: Resize) -> Result<(u32, u32)> {
        let mut error = std::ptr::null_mut();
        // SAFETY: This worker exclusively owns the native display and the error slot.
        let density = unsafe {
            oink_vdisplay_resize(
                self.0.as_ptr(),
                request.points.0,
                request.points.1,
                request.density,
                request.hz,
                &mut error,
            )
        };
        // SAFETY: Consume the optional owned native error once.
        let problem = unsafe { take_string(error) };
        if density == 0 {
            bail!(problem.unwrap_or_else(|| "the extended display could not be resized".into()));
        }
        // SAFETY: The preceding native mode change completed on this handle.
        Ok((density, unsafe { oink_vdisplay_refresh_rate(self.0.as_ptr()) }))
    }
}

impl Drop for Native {
    fn drop(&mut self) {
        // SAFETY: Only this worker owns the retained native display.
        unsafe { oink_vdisplay_destroy(self.0.as_ptr()) };
    }
}

fn serve(mut socket: UnixStream) -> Result<()> {
    socket.set_read_timeout(Some(TIMEOUT))?;
    socket.set_write_timeout(Some(TIMEOUT))?;
    let create = receive::<Create>(&mut socket)?;
    if !same_executable_parent(&socket) {
        bail!("display owner lost its parent");
    }
    let (mut display, id) = match Native::create(create) {
        Ok(created) => created,
        Err(error) => return Ok(send(&mut socket, &Err::<(), _>(error.to_string()))?),
    };
    // SAFETY: The display was just created and remains owned on this thread.
    let started = unsafe {
        (
            id,
            oink_vdisplay_refresh_rate(display.0.as_ptr()),
            oink_vdisplay_keeps_awake(display.0.as_ptr()),
        )
    };
    send(&mut socket, &Ok::<_, String>(started))?;
    // Idle sessions require neither polling nor a heartbeat. Closing the sole
    // other end wakes this read even when the main process was force-quit.
    socket.set_read_timeout(None)?;
    loop {
        let request = match receive::<Resize>(&mut socket) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let result = display.resize(request).map_err(|error| error.to_string());
        send(&mut socket, &result)?;
    }
}
