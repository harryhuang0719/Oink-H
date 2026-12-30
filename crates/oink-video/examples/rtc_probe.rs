//! Browser interoperability probe using an encoded fixture or a live extended display.
//! `--display-only --move --left --warm --shuttle` also verifies transfer,
//! tiling, restore and scene placement on the same disposable child window.
//! Append `--workspace` to use four blank windows in that one test child
//! and verify ordered halves, grid, primary and restoration on the same display.
//! Usage: cargo run -p oink-video --features test-support --example rtc_probe -- file.h264
//! `rtc_probe --display-only` exercises creation and removal without capture,
//! a network listener, screen permissions or any application window moves.
//! Add `--move` to verify independent placement and physical origins through
//! Quartz while the display changes modes. This changes the real desktop.
//! Add `--left` after `--move` to exercise all viewer presets along a free
//! left edge of the primary monitor, including the HiDPI transitions.
//! Append `--warm` to require a verified 2880×1800 HiDPI mode supporting
//! 60 fps both at creation and on the live transition to the largest preset.
//! Or create an extended display (optionally moving one window onto it) and stream it:
//! rtc_probe --display [--window-id 123] [--size 1600x900] [--fps 60]
//! For a cold transition, connect with `--display` alone, then issue
//! `POST resize?w=2880&h=1800&scale=2&hz=60` from the probe page. This
//! starts at 1920×1200/30 and does not move any user window.
//! Fixtures default to the product's initial display size and frame rate;
//! override both with `--size 640x360 --fps 60`. `GET status` reports cumulative
//! pipeline counts; the page reports frames it actually presented per window.
//! Use H.264 constrained baseline with AUDs and repeated
//! SPS/PPS on IDRs. The listener binds only to loopback and uses a random path.

#[cfg(not(target_os = "macos"))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("run this sender probe on macOS")
}

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    if let Some(code) = oink_video::capture::run_display_owner().or_else(oink_display::run_macos_arrangement_helper) {
        return code;
    }
    if std::env::args().nth(1).as_deref() == Some("--shuttle-child") {
        unsafe extern "C" {
            fn oink_shuttle_fixture_run(workspace: bool) -> i32;
        }
        let workspace = std::env::args().nth(2).as_deref() == Some("--workspace");
        // SAFETY: app entry runs on the child process's main thread only.
        return std::process::ExitCode::from(unsafe { oink_shuttle_fixture_run(workspace) } as u8);
    }
    let run = || {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()?
            .block_on(probe::run())
    };
    let result = match std::env::args().nth(1).as_deref() {
        Some("--shuttle-focus") => appkit_host::run(probe::check_focus),
        Some("--display-only") => appkit_host::run(probe::display_only),
        Some("--display") => appkit_host::run(run),
        _ => run(),
    };
    if let Err(error) = result {
        eprintln!("Error: {error:#}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}

#[cfg(target_os = "macos")]
use oink_video::appkit_host;

#[cfg(target_os = "macos")]
mod probe {
    use anyhow::{Context, Result, bail, ensure};
    use oink_foundation::window_share::{
        DEFAULT_SCREEN_POINTS, DEFAULT_VIDEO_FPS, DisplayMode, DisplayResolution, MAX_SDP_BYTES, MAX_VIDEO_FPS,
        ViewerSize, WindowGeometry, WindowInfo, WindowRect, encode_size,
    };
    use oink_video::{
        Sender,
        capture::{self, EncodedFrame},
    };
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::watch;

    const MAX_FIXTURE_BYTES: u64 = 32 * 1024 * 1024;

    fn with_fixture(workspace: bool, trial: impl FnOnce(&mut Child) -> Result<()>) -> Result<()> {
        unsafe extern "C" {
            fn oink_shuttle_fixture_allowed() -> bool;
            fn oink_shuttle_fixture_focus(child: i32) -> bool;
        }
        // SAFETY: this reads only the test process's existing grant.
        if !unsafe { oink_shuttle_fixture_allowed() } {
            println!("SKIP window shuttle: this test process has no Accessibility grant");
            return Ok(());
        }
        let mut child = Command::new(std::env::current_exe()?)
            .arg("--shuttle-child")
            .args(workspace.then_some("--workspace"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let trial = (|| -> Result<()> {
            let pid = i32::try_from(child.id())?;
            let mut pipe = BufReader::new(child.stdout.take().context("no readiness pipe")?);
            let mut line = String::new();
            pipe.read_line(&mut line)?;
            if line.trim() == "visible" {
                // SAFETY: the PID comes only from our un-reaped child. The
                // native fixture verifies its parent before requesting focus.
                ensure!(unsafe { oink_shuttle_fixture_focus(pid) }, "fixture activation refused");
                line.clear();
                pipe.read_line(&mut line)?;
            }
            ensure!(
                line.trim() == "ready",
                "the test window could not obtain foreground focus"
            );
            trial(&mut child)
        })();
        drop(child.stdin.take());
        let status = child.wait()?;
        trial?;
        ensure!(status.success(), "test window failed: {status}");
        Ok(())
    }

    pub fn check_focus() -> Result<()> {
        with_fixture(false, |child| {
            oink_video::window_tools::focused_fixture(child)?;
            println!("Verified the foreground test window by PID; no display or window moved");
            Ok(())
        })
    }

    fn round_trip(display: u32, bounds: WindowRect, workspace: bool) -> Result<()> {
        with_fixture(workspace, |child| {
            let (home, sent, returned) = oink_video::window_tools::shuttle_probe(display, bounds, child)?;
            let on_display = |r: WindowRect| {
                (bounds.x..bounds.x + bounds.width).contains(&(r.x + r.width / 2.0))
                    && (bounds.y..bounds.y + bounds.height).contains(&(r.y + r.height / 2.0))
            };
            ensure!(
                !on_display(home) && on_display(sent) && returned == home,
                "window transfer did not preserve the exact frame: {home:?} -> {sent:?} -> {returned:?}"
            );
            println!("PID-bound AppKit transfer, left/right/fill, exact restore and scene placement passed: {home:?}");
            if workspace {
                oink_video::window_tools::workspace_probe(display, bounds, child)?;
                println!(
                    "Four PID-bound windows: halves, grid, primary, ambiguous app exclusion and exact restore passed"
                );
            }
            Ok(())
        })
    }

    pub fn display_only() -> Result<()> {
        use DisplayResolution::*;
        let mut args = std::env::args().skip(2).peekable();
        let moving = args.next_if(|s| s == "--move").is_some();
        let left = moving && args.next_if(|s| s == "--left").is_some();
        let warm = left && args.next_if(|s| s == "--warm").is_some();
        let shuttle = warm && args.next_if(|s| s == "--shuttle").is_some();
        let workspace = shuttle && args.next_if(|s| s == "--workspace").is_some();
        ensure!(
            args.next().is_none(),
            "usage: --display-only [--move [--left [--warm [--shuttle [--workspace]]]]]"
        );
        let positioning = if moving {
            let backend = oink_display::platform_backend()?;
            let before = backend.native_configuration()?;
            // Use the same reconfiguration subscription as the real host so
            // Quartz refreshes this process after the writer helper commits.
            let (changed, updates) = std::sync::mpsc::channel();
            backend.watch(Arc::new(move || {
                let _ = changed.send(());
            }))?;
            Some((backend, before, updates))
        } else {
            None
        };
        let request = |preset: DisplayResolution| {
            let size = preset.fixed_request(60, warm).unwrap_or(ViewerSize {
                width: 2784,
                height: 1666,
                scale: 2.,
                refresh_hz: 60,
            });
            let mode = size.display_mode(true);
            (mode, mode.video_fps(size.refresh_hz))
        };
        let (initial, refresh) = request(if warm { Fixed1800p } else { Fixed1200p });
        let (display, initial_hz) =
            capture::VirtualDisplay::create_with_refresh(0x0b0e, initial.points, initial.density, refresh)?;
        let id = display.id();
        let rect = display.bounds().context("extended display has no bounds")?;
        let (width, height) = initial.points;
        ensure!(
            rect.width == f64::from(width) && rect.height == f64::from(height),
            "unexpected bounds: {rect:?}"
        );
        ensure!(capture::is_extended_display(id), "not a dedicated extended display");
        let verify_retina = |hz| -> Result<()> {
            ensure!(
                matches!(hz, 60 | 120 | 180) && display.has_mode((1440, 900), 2, hz),
                "expected 1440×900 points, 2880×1800 HiDPI at 180, 120 or 60 Hz, got {hz} Hz"
            );
            println!("verified 1440×900 points, 2880×1800 HiDPI at {hz} Hz for 60 fps video");
            Ok(())
        };
        println!("dedicated virtual display {id}, {width}×{height} points at {initial_hz} Hz; no capture");
        if warm {
            verify_retina(initial_hz)?;
        }
        enum Edge {
            Above,
            Right,
            Left,
        }
        let place = |edge: Edge| -> Result<()> {
            let Some((backend, before, updates)) = positioning.as_ref() else {
                return Ok(());
            };
            let key = oink_display::macos_display_key(id).context("missing virtual display key")?;
            let live = backend
                .native_configuration()
                .context("reading the newly attached desktop before placement")?;
            ensure!(
                before.displays.iter().all(|d| live.displays.contains(d)),
                "a physical display changed before placement"
            );
            let panel = live.sources().find(|d| d.key == key).context("missing panel")?;
            let anchor = match edge {
                Edge::Above => before.sources().min_by(|a, b| a.bounds.y.total_cmp(&b.bounds.y)),
                Edge::Right => before
                    .sources()
                    .max_by(|a, b| a.bounds.right().total_cmp(&b.bounds.right())),
                Edge::Left => before.sources().find(|d| d.primary),
            }
            .context("no physical display")?
            .bounds;
            let desired = match edge {
                Edge::Above => oink_foundation::Point::new(anchor.x, anchor.y - panel.bounds.h),
                Edge::Right => oink_foundation::Point::new(anchor.right(), anchor.y),
                Edge::Left => oink_foundation::Point::new(anchor.x - panel.bounds.w, anchor.y),
            };
            let geometry = |config: &oink_display::arrangement::NativeConfiguration| {
                config
                    .sources()
                    .map(|d| (d.key == key, d.bounds, d.mode.clone()))
                    .collect::<Vec<_>>()
            };
            let origins = live.extension_origins(before, &key, desired, &[]).with_context(|| {
                format!(
                    "placement rejected: before={:?}, attached={:?}",
                    geometry(before),
                    geometry(&live)
                )
            })?;
            let started = Instant::now();
            let after = backend.apply_native_origins(&live, &origins).with_context(|| {
                format!(
                    "Quartz move failed after {:?}: attached={:?}, target={:?}, observed={:?}",
                    started.elapsed(),
                    geometry(&live),
                    origins.iter().map(|o| o.origin).collect::<Vec<_>>(),
                    backend.native_configuration().as_ref().map(geometry)
                )
            })?;
            ensure!(
                before.displays.iter().all(|d| after.displays.contains(d)),
                "physical monitor moved"
            );
            let bounds = display.bounds().context("missing virtual bounds")?;
            ensure!(
                bounds.x == desired.x && bounds.y == desired.y,
                "unexpected destination: {bounds:?}"
            );
            updates
                .recv_timeout(Duration::from_secs(3))
                .context("display observer missed a move")?;
            ensure!(
                backend.native_configuration()? == after,
                "layout changed after callback"
            );
            println!(
                "only the virtual display at ({}, {}), mode {}; physical origins verified after {:?}",
                bounds.x,
                bounds.y,
                panel.mode,
                started.elapsed()
            );
            Ok(())
        };
        place(Edge::Above)?;
        let presets: &[DisplayResolution] = if left {
            place(Edge::Right)?;
            &[
                Fixed800p, Fixed1000p, Fixed1200p, Fixed1600p, Fixed1800p, Follow, Fixed1200p,
            ]
        } else {
            &[Fixed1000p, Fixed1200p]
        };
        for &preset in presets {
            let (mode, refresh) = request(preset);
            let points = mode.points;
            let hz = display
                .resize_with_refresh(points, mode.density, refresh)
                .with_context(|| {
                    let mode = positioning.as_ref().and_then(|(backend, _, _)| {
                        let key = oink_display::macos_display_key(id)?;
                        backend
                            .native_configuration()
                            .ok()?
                            .displays
                            .into_iter()
                            .find(|d| d.key == key)
                            .map(|d| (d.mode, d.bounds))
                    });
                    format!(
                        "resizing to {points:?}, host mode={mode:?}, dedicated={}",
                        capture::is_extended_display(id)
                    )
                })?;
            let bounds = display.bounds().context("lost the extended display during resize")?;
            ensure!(
                bounds.width == f64::from(points.0) && bounds.height == f64::from(points.1),
                "stale bounds: {bounds:?}"
            );
            ensure!(capture::is_extended_display(id), "lost display isolation during resize");
            println!("reconfigured {id} to {preset:?}: {}×{}, {hz} Hz", points.0, points.1);
            if warm && preset == Fixed1800p {
                verify_retina(hz)?;
                if shuttle {
                    round_trip(id, bounds, workspace)?;
                }
            }
            if warm && matches!(preset, Fixed1600p | Follow) {
                ensure!(
                    refresh == 60 && matches!(hz, 60 | 120 | 180) && display.has_mode(points, mode.density, hz),
                    "did not reach the requested {preset:?} mode at 60 fps"
                );
            }
            place(if left {
                Edge::Left
            } else if points == DEFAULT_SCREEN_POINTS {
                Edge::Above
            } else {
                Edge::Right
            })?;
        }
        drop(display);
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGGetOnlineDisplayList(max: u32, ids: *mut u32, count: *mut u32) -> i32;
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let mut ids = [0u32; 32];
            let mut count = 0;
            // SAFETY: The supplied array fits max IDs and count points to a writable u32.
            let error = unsafe { CGGetOnlineDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
            ensure!(error == 0 && (count as usize) < ids.len(), "cannot verify display list");
            if !ids[..count as usize].contains(&id) {
                break;
            }
            ensure!(Instant::now() < deadline, "virtual display {id} is still online");
            std::thread::sleep(Duration::from_millis(50));
        }
        ensure!(
            !capture::is_extended_display(id),
            "removed display is still eligible for capture"
        );
        if let Some((backend, before, _)) = positioning {
            ensure!(
                before == backend.native_configuration()?,
                "the physical configuration changed after removal"
            );
        }
        println!("virtual display {id} removed");
        Ok(())
    }

    /// The live extended display, its geometry revision and an optionally moved window.
    struct Extended {
        display: capture::VirtualDisplay,
        revision: Mutex<u64>,
        moved: Option<(WindowInfo, WindowRect)>,
    }

    struct App {
        sender: Sender,
        /// Monotonic origin for `status` readings.
        started: Instant,
        extended: Option<Arc<Extended>>,
        token: String,
        origin: String,
        status: Arc<Mutex<String>>,
        geometry: Arc<Mutex<Option<WindowGeometry>>>,
        stop: watch::Sender<bool>,
    }

    fn parse_size(value: &str) -> Result<(u32, u32)> {
        let (w, h) = value.split_once('x').context("--size expects WxH")?;
        Ok((w.parse()?, h.parse()?))
    }

    pub async fn run() -> Result<()> {
        let mut args = std::env::args().skip(1);
        let source = args.next().context("provide an H.264 fixture path or --display")?;
        let status = Arc::new(Mutex::new("等待连接".to_owned()));
        let errors = Arc::clone(&status);
        let geometry = Arc::new(Mutex::new(None));
        let updates = Arc::clone(&geometry);
        let on_geometry: Arc<dyn Fn(WindowGeometry) + Send + Sync> =
            Arc::new(move |value| *updates.lock().unwrap() = Some(value));
        let on_error: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |error| *errors.lock().unwrap() = error);
        let (sender, fixture, extended) = if source == "--display" {
            let (mut window_id, mut points, mut fps) = (None, DEFAULT_SCREEN_POINTS, DEFAULT_VIDEO_FPS);
            while let Some(flag) = args.next() {
                let value = args.next().with_context(|| format!("{flag} requires a value"))?;
                match flag.as_str() {
                    "--window-id" => window_id = Some(value.parse::<u32>()?),
                    "--size" => points = parse_size(&value)?,
                    "--fps" => fps = value.parse()?,
                    _ => bail!("unknown option {flag}"),
                }
            }
            ensure!(
                (DEFAULT_VIDEO_FPS..=MAX_VIDEO_FPS).contains(&fps),
                "display --fps must be between 30 and 240"
            );
            let (extended, geometry, initial_fps) = tokio::task::spawn_blocking(move || -> Result<_> {
                let mode = DisplayMode {
                    points,
                    density: 1,
                    pixels: encode_size(points, None),
                };
                let requested = mode.video_fps(fps);
                let (display, actual) =
                    capture::VirtualDisplay::create_with_refresh(0x0b0e, points, mode.density, requested)?;
                let initial_fps = requested.min(actual);
                let rect = display.bounds().context("extended display has no bounds")?;
                let moved = match window_id {
                    Some(id) => {
                        let window = capture::windows()?
                            .into_iter()
                            .find(|window| window.id == id)
                            .context("selected window is unavailable")?;
                        let original = capture::move_window_to_display(&window, rect)?;
                        Some((window, original))
                    }
                    None => None,
                };
                let (width, height) = mode.pixels;
                let geometry = WindowGeometry {
                    revision: 1,
                    rtp_timestamp: None,
                    rect,
                    width,
                    height,
                };
                eprintln!(
                    "extended display {} at {rect:?}, {actual} Hz, encoding {width}x{height} at {initial_fps} fps",
                    display.id()
                );
                Ok((
                    Arc::new(Extended {
                        display,
                        revision: Mutex::new(1),
                        moved,
                    }),
                    geometry,
                    initial_fps,
                ))
            })
            .await??;
            let sender = Sender::start(
                extended.display.id(),
                geometry,
                initial_fps,
                std::net::SocketAddr::from(([127, 0, 0, 1], 9)),
                || false,
                Arc::default(),
                on_geometry,
                on_error,
            )
            .await?;
            (sender, None, Some(extended))
        } else {
            ensure!(
                std::fs::metadata(&source)?.len() <= MAX_FIXTURE_BYTES,
                "fixture exceeds 32 MiB"
            );
            let units = access_units(&std::fs::read(source)?)?;
            let mut fps = DEFAULT_VIDEO_FPS;
            let mut size = DEFAULT_SCREEN_POINTS;
            while let Some(flag) = args.next() {
                let value = args.next().with_context(|| format!("{flag} requires a value"))?;
                match flag.as_str() {
                    "--fps" => fps = value.parse()?,
                    "--size" => size = parse_size(&value)?,
                    _ => bail!("unknown option {flag}"),
                }
            }
            ensure!((1..=240).contains(&fps), "--fps must be between 1 and 240");
            let geometry = WindowGeometry {
                revision: 1,
                rect: WindowRect {
                    x: 0.,
                    y: 0.,
                    width: size.0.into(),
                    height: size.1.into(),
                },
                width: size.0,
                height: size.1,
                rtp_timestamp: None,
            };
            ensure!(geometry.valid(), "fixture size is outside the video limits");
            let (sender, input) = Sender::from_encoded(fps.max(DEFAULT_VIDEO_FPS), on_geometry, on_error).await?;
            (
                sender,
                Some((input, units, Duration::from_secs(1) / fps, geometry)),
                None,
            )
        };
        let (stop, mut stopping) = watch::channel(false);
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let origin = format!("http://{}", listener.local_addr()?);
        let mut random = [0_u8; 16];
        getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("cannot create probe token: {error}"))?;
        let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let app = Arc::new(App {
            sender,
            started: Instant::now(),
            extended,
            token,
            origin,
            status,
            geometry,
            stop,
        });
        println!("{}/{}/", app.origin, app.token);

        let mut feed_stop = app.stop.subscribe();
        let feed = tokio::spawn(async move {
            let Some((input, units, period, geometry)) = fixture else {
                return;
            };
            let mut ticker = tokio::time::interval(period);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut index = 0;
            loop {
                tokio::select! {
                    _ = feed_stop.changed() => break,
                    _ = ticker.tick() => {
                        let frame = EncodedFrame {
                            data: units[index].clone(), duration: period, timestamp: Instant::now(),
                            captured_us: None, geometry,
                        };
                        if input.push(frame).is_err() { break; }
                        index = (index + 1) % units.len();
                    }
                }
            }
        });
        loop {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => break,
                _ = stopping.changed() => break,
                client = listener.accept() => {
                    let (client, _) = client?;
                    let app = Arc::clone(&app);
                    tokio::spawn(async move {
                        let _ = tokio::time::timeout(Duration::from_secs(15), handle(client, app)).await;
                    });
                }
            }
        }
        app.stop.send_replace(true);
        let _ = feed.await;
        app.sender.close().await;
        if let Some(extended) = app.extended.clone() {
            tokio::task::spawn_blocking(move || {
                if let Some((window, frame)) = &extended.moved {
                    capture::restore_window(window, *frame);
                }
            })
            .await?;
        }
        Ok(())
    }

    fn access_units(data: &[u8]) -> Result<Vec<Vec<u8>>> {
        let mut boundaries = Vec::new();
        let mut index = 0;
        while index + 4 < data.len() {
            let prefix = if data[index..].starts_with(&[0, 0, 0, 1]) {
                4
            } else if data[index..].starts_with(&[0, 0, 1]) {
                3
            } else {
                index += 1;
                continue;
            };
            if data[index + prefix] & 0x1f == 9 {
                boundaries.push(index);
            }
            index += prefix + 1;
        }
        ensure!(
            !boundaries.is_empty(),
            "H.264 fixture needs access-unit delimiters (aud=1)"
        );
        ensure!(boundaries[0] == 0, "fixture must start with an access-unit delimiter");
        boundaries.push(data.len());
        Ok(boundaries
            .windows(2)
            .map(|pair| data[pair[0]..pair[1]].to_vec())
            .collect())
    }

    async fn handle(mut stream: TcpStream, app: Arc<App>) -> Result<()> {
        let request = read_request(&mut stream).await?;
        let base = format!("/{}/", app.token);
        let Some(path) = request.path.strip_prefix(&base) else {
            return respond(&mut stream, 404, "text/plain", "Not found").await;
        };
        if request.method == "POST" && request.origin.as_deref() != Some(app.origin.as_str()) {
            return respond(&mut stream, 403, "text/plain", "Invalid origin").await;
        }
        let outcome: Result<(u16, &str, String)> = match (request.method.as_str(), path) {
            ("GET", "") => Ok((200, "text/html; charset=utf-8", PAGE.to_owned())),
            ("GET", "offer") => app.sender.offer().await.map(|sdp| (200, "text/plain", sdp)),
            ("POST", "answer") => match String::from_utf8(request.body) {
                Ok(sdp) => app.sender.answer(sdp).await.map(|_| (200, "text/plain", "OK".into())),
                Err(error) => Err(error.into()),
            },
            ("POST", path) if path.starts_with("resize?") => resize(&app, &path["resize?".len()..]).await,
            ("GET", "status") => Ok((200, "application/json", {
                let c = app.sender.counters();
                let geometry = *app.geometry.lock().unwrap();
                serde_json::json!({
                    "status": app.status.lock().unwrap().clone(),
                    "geometry": geometry.map(|g| serde_json::json!({
                        "revision": g.revision, "width": g.width, "height": g.height, "rtp_timestamp": g.rtp_timestamp,
                    })),
                    "monotonic_ms": app.started.elapsed().as_secs_f64() * 1000.0,
                    "encoder": app.sender.encoder_sample(),
                    "counters": {
                        "panel_hz": c.capture.panel_hz, "target_fps": c.capture.target_fps,
                        "screen_frames": c.capture.screen_frames, "submitted": c.capture.submitted,
                        "intervals": c.capture.intervals, "interval_us": c.capture.interval_us,
                        "gaps_over_25ms": c.capture.gaps_over_25ms,
                        "callback_samples": c.capture.callback_samples, "callback_us": c.capture.callback_us,
                        "repeated": c.capture.repeated, "encoded": c.capture.encoded,
                        "encode_time_us": c.capture.encode_time_us, "target_bps": c.capture.target_bps,
                        "encoder_dropped": c.capture.encoder_dropped, "encoder_busy": c.capture.encoder_busy,
                        "sps_level": c.capture.sps_level, "queued": c.queued, "skipped": c.skipped, "sent": c.sent,
                        "negotiated_level": c.negotiated_level,
                    },
                })
                .to_string()
            })),
            ("POST", "stop") => {
                respond(&mut stream, 200, "text/plain", "OK").await?;
                app.stop.send_replace(true);
                return Ok(());
            }
            _ => Ok((404, "text/plain", "Not found".to_owned())),
        };
        match outcome {
            Ok((status, content_type, body)) => respond(&mut stream, status, content_type, &body).await,
            Err(error) => respond(&mut stream, 400, "text/plain; charset=utf-8", &error.to_string()).await,
        }
    }

    /// Simulates the viewer reporting its picture size in physical pixels and scale.
    async fn resize(app: &Arc<App>, query: &str) -> Result<(u16, &'static str, String)> {
        let extended = app.extended.clone().context("resize needs --display")?;
        let value = |name: &str| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix(name).and_then(|rest| rest.strip_prefix('=')))
                .map(str::to_owned)
        };
        let viewer = ViewerSize {
            width: value("w").context("missing w")?.parse()?,
            height: value("h").context("missing h")?.parse()?,
            scale: value("scale").map_or(Ok(1.0), |s| s.parse())?,
            refresh_hz: value("hz").map_or(Ok(0), |s| s.parse())?,
        };
        ensure!(viewer.valid(), "invalid viewer size");
        let mode = viewer.display_mode(true);
        let points = mode.points;
        let display = Arc::clone(&extended);
        let requested = mode.video_fps(viewer.refresh_hz);
        let (rect, actual) = tokio::task::spawn_blocking(move || -> Result<(WindowRect, u32)> {
            let actual = display.display.resize_with_refresh(points, mode.density, requested)?;
            Ok((
                display.display.bounds().context("extended display has no bounds")?,
                actual,
            ))
        })
        .await??;
        let (width, height) = mode.pixels;
        let revision = {
            let mut revision = extended.revision.lock().unwrap();
            *revision += 1;
            *revision
        };
        app.sender.set_frame_rate(requested.min(actual))?;
        app.sender.resize(WindowGeometry {
            revision,
            rtp_timestamp: None,
            rect,
            width,
            height,
        })?;
        Ok((
            200,
            "application/json",
            serde_json::json!({ "requested_hz": requested, "display_hz":actual,"points": points, "encode": [width, height], "rect": rect, "revision": revision })
                .to_string(),
        ))
    }

    struct Request {
        method: String,
        path: String,
        origin: Option<String>,
        body: Vec<u8>,
    }

    async fn read_request(stream: &mut TcpStream) -> Result<Request> {
        let mut bytes = Vec::new();
        let end = loop {
            let mut chunk = [0_u8; 2048];
            let count = stream.read(&mut chunk).await?;
            ensure!(count != 0, "connection ended before request headers");
            bytes.extend_from_slice(&chunk[..count]);
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                ensure!(end <= 8192, "request headers too large");
                break end + 4;
            }
            ensure!(bytes.len() <= 8192, "request headers too large");
        };
        let header = std::str::from_utf8(&bytes[..end])?;
        let mut lines = header.split("\r\n");
        let mut first = lines.next().context("missing request line")?.split_whitespace();
        let method = first.next().context("missing method")?.to_owned();
        let path = first.next().context("missing path")?.to_owned();
        let mut length = None;
        let mut origin = None;
        for line in lines.filter(|line| !line.is_empty()) {
            let (name, value) = line.split_once(':').context("invalid header")?;
            if name.eq_ignore_ascii_case("content-length") {
                ensure!(length.is_none(), "duplicate content length");
                length = Some(value.trim().parse::<usize>()?);
            } else if name.eq_ignore_ascii_case("origin") {
                ensure!(origin.is_none(), "duplicate origin");
                origin = Some(value.trim().to_owned());
            } else if name.eq_ignore_ascii_case("transfer-encoding") {
                bail!("transfer encoding is unsupported");
            }
        }
        let length = length.unwrap_or(0);
        ensure!(length <= MAX_SDP_BYTES, "request body too large");
        let mut body = bytes[end..].to_vec();
        ensure!(body.len() <= length, "unexpected request body");
        let remaining = length - body.len();
        let previous = body.len();
        body.resize(length, 0);
        if remaining > 0 {
            stream.read_exact(&mut body[previous..]).await?;
        }
        Ok(Request {
            method,
            path,
            origin,
            body,
        })
    }

    async fn respond(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) -> Result<()> {
        let headers = format!(
            "HTTP/1.1 {status} Response\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\nX-Content-Type-Options: nosniff\r\n\r\n",
            body.len()
        );
        stream.write_all(headers.as_bytes()).await?;
        stream.write_all(body.as_bytes()).await?;
        stream.shutdown().await?;
        Ok(())
    }

    const PAGE: &str = r#"<!doctype html><html lang="zh-CN"><meta charset="utf-8"><title>Oink 视频连接</title>
<style>body{margin:32px;font:16px system-ui;background:#171819;color:#fff}video{display:block;width:min(100%,1280px);background:#000;margin-top:20px}button{padding:10px 20px;margin-right:8px}output{display:block;margin:14px 0}</style>
<h1>Oink 视频连接</h1><button id="connect">连接视频</button><button id="stop">停止</button><output id="state">等待连接</output><output id="frames">已显示 0 帧</output><output id="rtp">RTP 尚未呈现</output><output id="anchor">等待源帧</output><output id="rate">实际呈现：等待第一帧</output><video id="video" autoplay playsinline muted></video>
<script>
const state=document.querySelector('#state'), video=document.querySelector('#video'), frames=document.querySelector('#frames');
let pc, count=0;
async function request(path,options){const response=await fetch(path,options);const body=await response.text();if(!response.ok)throw Error(body);return body;}
document.querySelector('#connect').onclick=async()=>{try{
 document.querySelector('#connect').disabled=true;state.textContent='正在连接';
 pc=new RTCPeerConnection({iceServers:[]});pc.onconnectionstatechange=()=>state.textContent=pc.connectionState;
 pc.ontrack=event=>{video.srcObject=event.streams[0]||new MediaStream([event.track]);video.play().catch(error=>state.textContent=error.message);};
 await pc.setRemoteDescription({type:'offer',sdp:await request('offer')});
 await pc.setLocalDescription(await pc.createAnswer());
 if(pc.iceGatheringState!=='complete')await new Promise((resolve,reject)=>{const timer=setTimeout(()=>reject(Error('ICE 超时')),10000);pc.addEventListener('icegatheringstatechange',()=>{if(pc.iceGatheringState==='complete'){clearTimeout(timer);resolve();}});});
 await request('answer',{method:'POST',body:pc.localDescription.sdp});
}catch(error){state.textContent=error.message;pc?.close();}};
let rateBase=null,lastPresented=0;
function painted(now,metadata){count++;lastPresented=metadata.presentedFrames??count;rateBase??={at:now,presented:lastPresented};frames.textContent=`已显示 ${count} 帧 · ${video.videoWidth} × ${video.videoHeight}`;document.querySelector('#rtp').textContent=`RTP ${metadata.rtpTimestamp}`;video.requestVideoFrameCallback(painted);}
video.requestVideoFrameCallback(painted);
// Frames actually presented per 5 s window (presentedFrames difference over the page clock).
setInterval(()=>{if(!rateBase)return;const at=performance.now(),frames=lastPresented-rateBase.presented,ms=at-rateBase.at;window.__oinkRate={window_ms:ms,presented_frames:frames,fps:frames*1000/ms,width:video.videoWidth,height:video.videoHeight};document.querySelector('#rate').textContent=`实际呈现 ${(frames*1000/ms).toFixed(1)} fps（${frames} 帧 / ${(ms/1000).toFixed(2)} s，${video.videoWidth}×${video.videoHeight}）`;rateBase={at,presented:lastPresented};},5000);
const polling=setInterval(async()=>{try{const value=JSON.parse(await request('status'));if(value.geometry)document.querySelector('#anchor').textContent=`源帧 ${value.geometry.rtp_timestamp} · 几何 ${value.geometry.revision}`;}catch{}},500);
document.querySelector('#stop').onclick=async()=>{clearInterval(polling);pc?.close();video.srcObject=null;state.textContent='已停止';await request('stop',{method:'POST'});};
</script></html>"#;
}
