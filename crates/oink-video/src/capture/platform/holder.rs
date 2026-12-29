//! WindowServer can keep a reconfigured CGVirtualDisplay until its process
//! exits, even after the final ARC release. Own one display per short-lived
//! copy of the host. The parent retains capture, input, permissions and AX.

use super::{
    oink_vdisplay_alloc, oink_vdisplay_destroy, oink_vdisplay_keeps_awake, oink_vdisplay_set_mode,
    oink_vdisplay_source_hz, take_string,
};
use anyhow::{Context, Result, bail, ensure};
use oink_foundation::{
    process::same_executable_parent,
    window_share::{DEFAULT_VIDEO_FPS, MAX_VIDEO, MAX_VIDEO_EDGE, MAX_VIDEO_FPS, MIN_SCREEN_POINTS},
};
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
#[serde(deny_unknown_fields)]
struct Create {
    serial: u32,
    mode: Mode,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Started {
    id: u32,
    mode: Mode,
    keeps_awake: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Mode {
    pub points: (u32, u32),
    pub density: u32,
    pub hz: u32,
}

impl Mode {
    fn validate(self) -> Result<()> {
        let (w, h) = self.points;
        ensure!(
            matches!(self.density, 1 | 2)
                && (DEFAULT_VIDEO_FPS..=MAX_VIDEO_FPS).contains(&self.hz)
                && (MIN_SCREEN_POINTS.0..=MAX_VIDEO_EDGE / self.density).contains(&w)
                && (MIN_SCREEN_POINTS.1..=MAX_VIDEO_EDGE / self.density).contains(&h)
                && w * h * self.density * self.density <= MAX_VIDEO.0 * MAX_VIDEO.1,
            "invalid virtual display mode"
        );
        Ok(())
    }

    // For 60 fps try integer multiples before the requested clock. Never
    // sacrifice logical size or HiDPI merely to obtain more refreshes.
    fn candidates(self) -> impl Iterator<Item = Self> {
        // SAFETY: Pure calculation on a validated frame rate.
        let clock = unsafe { oink_vdisplay_source_hz(self.hz) };
        [
            (clock != self.hz).then_some(Self { hz: clock, ..self }),
            (self.hz == 60).then_some(Self { hz: 120, ..self }),
            Some(self),
            (self.hz > 60).then_some(Self { hz: 60, ..self }),
            (self.hz == 60).then_some(Self {
                hz: DEFAULT_VIDEO_FPS,
                ..self
            }),
            (self.density == 2).then_some(Self {
                density: 1,
                hz: 60,
                ..self
            }),
        ]
        .into_iter()
        .flatten()
    }

    fn configure(self, mut apply: impl FnMut(Self) -> Result<bool>) -> Result<Self> {
        self.validate()?;
        for mode in self.candidates() {
            if apply(mode)? {
                return Ok(mode);
            }
        }
        bail!("virtual display did not reach its resolution")
    }

    fn verify_reply(self, actual: Self) -> Result<Self> {
        ensure!(
            self.candidates().any(|mode| mode == actual),
            "unexpected virtual display mode"
        );
        Ok(actual)
    }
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
    pub(super) fn create(serial: u32, mode: Mode) -> Result<(Self, u32, Mode)> {
        mode.validate()?;
        ensure!(serial != 0, "invalid virtual display serial");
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
        let Started {
            id,
            mode: actual,
            keeps_awake,
        } = owner.request(&Create { serial, mode })?;
        ensure!(id != 0, "missing virtual display id");
        let actual = mode.verify_reply(actual)?;
        tracing::info!(display = id, keeps_awake, "extended display created");
        Ok((owner, id, actual))
    }

    pub(super) fn resize(&mut self, mode: Mode) -> Result<Mode> {
        mode.validate()?;
        mode.verify_reply(self.request(&mode)?)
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
    fn create(Create { serial, mode }: Create) -> Result<(Self, Started)> {
        mode.validate()?;
        ensure!(serial != 0, "invalid virtual display serial");
        let mut id = 0;
        let mut error = std::ptr::null_mut();
        // SAFETY: Plain arguments with writable out-pointers for the duration of the call.
        let ptr = unsafe { oink_vdisplay_alloc(serial, mode.points.0, mode.points.1, &mut id, &mut error) };
        // SAFETY: Consume the optional owned native error once.
        let problem = unsafe { take_string(error) };
        let Some(handle) = NonNull::new(ptr) else {
            bail!(problem.unwrap_or_else(|| "the extended display could not be created".into()));
        };
        // Allocation installs no default mode. Apply the first settings here,
        // before publishing the ID, under the same ownership as future changes.
        let mut display = Self(handle);
        let mode = mode.configure(|candidate| display.apply(candidate))?;
        // SAFETY: This worker still owns the configured display.
        let keeps_awake = unsafe { oink_vdisplay_keeps_awake(handle.as_ptr()) };
        Ok((display, Started { id, mode, keeps_awake }))
    }

    fn apply(&mut self, mode: Mode) -> Result<bool> {
        let mut error = std::ptr::null_mut();
        // SAFETY: This worker exclusively owns the native display and the error slot.
        let result = unsafe {
            oink_vdisplay_set_mode(
                self.0.as_ptr(),
                mode.points.0,
                mode.points.1,
                mode.density,
                mode.hz,
                &mut error,
            )
        };
        // SAFETY: Consume the optional owned native error once.
        let problem = unsafe { take_string(error) };
        match result {
            1 => Ok(true),
            0 => Ok(false), // Only an unsupported mode permits another attempt.
            _ => bail!(problem.unwrap_or_else(|| "the extended display could not be configured".into())),
        }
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
    let (mut display, started) = match Native::create(create) {
        Ok(created) => created,
        Err(error) => return Ok(send(&mut socket, &Err::<(), _>(error.to_string()))?),
    };
    send(&mut socket, &Ok::<_, String>(started))?;
    // Idle sessions require neither polling nor a heartbeat. Closing the sole
    // other end wakes this read even when the main process was force-quit.
    socket.set_read_timeout(None)?;
    loop {
        let request = match receive::<Mode>(&mut socket) {
            Ok(value) => value,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        let result = request
            .configure(|candidate| display.apply(candidate))
            .map_err(|error| error.to_string());
        send(&mut socket, &result)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RETINA: Mode = Mode {
        points: (1440, 900),
        density: 2,
        hz: 60,
    };

    #[test]
    fn initial_settings_are_direct_and_degrade_only_on_rejection() {
        let mut attempts = Vec::new();
        let accepted = RETINA
            .configure(|mode| {
                attempts.push(mode);
                Ok(true)
            })
            .unwrap();
        let fast = Mode { hz: 180, ..RETINA };
        let double = Mode { hz: 120, ..RETINA };
        assert_eq!(RETINA.configure(|mode| Ok(mode.hz <= 120)).unwrap(), double);
        assert_eq!(accepted, fast);
        assert_eq!(attempts, [fast]);
        assert_eq!(RETINA.verify_reply(fast).unwrap(), fast);
        assert_eq!(RETINA.configure(|mode| Ok(mode.hz == 60)).unwrap(), RETINA);

        attempts.clear();
        let reduced = RETINA
            .configure(|mode| {
                attempts.push(mode);
                Ok(mode.hz == 30)
            })
            .unwrap();
        assert_eq!(reduced, Mode { hz: 30, ..RETINA });
        assert_eq!(attempts, [fast, double, RETINA, reduced]);

        let single = RETINA.configure(|mode| Ok(mode.density == 1)).unwrap();
        assert_eq!(single, Mode { density: 1, ..RETINA });
        assert!(RETINA.configure(|_| Ok(false)).is_err());
        attempts.clear();
        let error = RETINA
            .configure(|mode| {
                attempts.push(mode);
                bail!("stale_extended_display")
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "stale_extended_display");
        assert_eq!(attempts, [fast]);
    }

    #[test]
    fn cold_video_starts_on_a_full_speed_panel_and_reports_a_rejected_clock_honestly() {
        let cold = Mode {
            points: (960, 600),
            hz: 30,
            ..RETINA
        };
        let panel = Mode { hz: 60, ..cold };
        let actual = cold.configure(|_| Ok(true)).unwrap();
        assert_eq!(actual, panel);
        assert_eq!(actual.hz.min(cold.hz), 30);
        let mut attempted = Vec::new();
        let fallback = cold
            .configure(|mode| {
                attempted.push(mode);
                Ok(mode.hz == 30)
            })
            .unwrap();
        assert_eq!(attempted, [panel, cold]);
        assert_eq!(cold.verify_reply(fallback).unwrap(), cold);
        assert_eq!(panel.verify_reply(fallback).unwrap().hz, 30);
        assert!(cold.verify_reply(Mode { hz: 120, ..cold }).is_err());

        let single = Mode { density: 1, ..panel };
        let slow = single.configure(|mode| Ok(mode.hz == 30)).unwrap();
        assert_eq!(single.verify_reply(slow).unwrap(), Mode { hz: 30, ..single });
    }

    #[test]
    fn invalid_modes_never_reach_a_native_callback() {
        for mode in [
            Mode {
                points: (0, 900),
                ..RETINA
            },
            Mode {
                points: (1440, u32::MAX),
                ..RETINA
            },
            Mode {
                points: (2048, 2048),
                ..RETINA
            },
            Mode { hz: 0, ..RETINA },
            Mode { hz: 241, ..RETINA },
            Mode { density: 0, ..RETINA },
            Mode { density: 3, ..RETINA },
        ] {
            assert!(mode.configure(|_| panic!("attempted {mode:?}")).is_err());
        }
    }

    #[test]
    fn holder_rejects_stale_or_unrelated_replies_and_legacy_creation_messages() {
        let (mut parent, mut child) = UnixStream::pair().unwrap();
        send(&mut parent, &serde_json::json!({"serial":1,"points":[1920,1200]})).unwrap();
        assert!(receive::<Create>(&mut child).is_err());
        let follow = Mode {
            points: (1392, 833),
            ..RETINA
        };
        send(
            &mut parent,
            &Create {
                serial: 1,
                mode: follow,
            },
        )
        .unwrap();
        let request = receive::<Create>(&mut child).unwrap();
        assert!(request.mode.verify_reply(RETINA).is_err());
        assert_eq!(request.mode.verify_reply(Mode { hz: 120, ..follow }).unwrap().hz, 120);
        assert!(request.mode.verify_reply(Mode { hz: 121, ..follow }).is_err());
        assert!(request.mode.verify_reply(Mode { density: 0, ..follow }).is_err());
        assert_eq!(request.mode.verify_reply(follow).unwrap(), follow);
    }
}
