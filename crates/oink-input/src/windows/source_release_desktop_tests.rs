//! Explicit native acceptance: only the two windows owned by this test receive buttons.
use super::*;
use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::w;

thread_local! {
    static DOWNS: RefCell<usize> = const { RefCell::new(0) };
    static UPS: RefCell<Vec<(usize, i16, i16)>> = const { RefCell::new(Vec::new()) };
    static KEY_EDGES: Cell<(usize, usize)> = const { Cell::new((0, 0)) };
    static WHEELS: Cell<usize> = const { Cell::new(0) };
}
unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if message == WM_MOUSEACTIVATE {
        return LRESULT(MA_NOACTIVATE as isize);
    }
    if message == WM_NCHITTEST {
        return LRESULT(HTCLIENT as isize);
    }
    if matches!(message, WM_KEYDOWN | WM_KEYUP) && wp.0 == 0x41 {
        let (down, up) = KEY_EDGES.get();
        KEY_EDGES.set((
            down + usize::from(message == WM_KEYDOWN),
            up + usize::from(message == WM_KEYUP),
        ));
        return LRESULT(0);
    }
    if message == WM_MOUSEWHEEL {
        WHEELS.set(WHEELS.get() + 1);
        return LRESULT(0);
    }
    if message == WM_LBUTTONDOWN {
        DOWNS.with_borrow_mut(|count| *count += 1);
        eprintln!("native fixture DOWN window={:?}", hwnd);
        // No capture: an unpositioned UP must reveal its actual hit recipient.
        return LRESULT(0);
    }
    if message == WM_LBUTTONUP {
        eprintln!("native fixture UP window={:?}", hwnd);
        UPS.with_borrow_mut(|events| events.push((hwnd.0 as usize, lp.0 as i16, (lp.0 >> 16) as i16)));
        return LRESULT(0);
    }
    // SAFETY: standard dispatch for this test's private window.
    unsafe { DefWindowProcW(hwnd, message, wp, lp) }
}
fn pump_until(ready: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        let mut message = MSG::default();
        // SAFETY: valid output message; only this test thread's windows are dispatched.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let mut cursor = POINT::default();
    let mut clip = windows::Win32::Foundation::RECT::default();
    // SAFETY: valid output storage for read-only native diagnostics.
    unsafe {
        let _ = GetCursorPos(&mut cursor);
        let _ = GetClipCursor(&mut clip);
    }
    panic!("private window input boundary not observed: cursor={cursor:?} clip={clip:?}");
}

fn with_owned_windows(name: windows::core::PCWSTR, check: impl FnOnce(&WinInput, [HWND; 2], [Point; 2], &Cell<bool>)) {
    assert!(
        std::env::var_os("OINK_OWNED_WINDOW_TEST").is_some(),
        "set OINK_OWNED_WINDOW_TEST on a reserved desktop"
    );
    let _dpi = dpi::ThreadDpiGuard::per_monitor_v2();
    let input = WinInput::default();
    let before = input.cursor_position().unwrap();
    // SAFETY: module/geometry queries; all created windows belong to this thread.
    let windows = unsafe {
        let instance = GetModuleHandleW(None).unwrap();
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: name,
            ..Default::default()
        };
        assert_ne!(RegisterClassW(&class), 0);
        let x = GetSystemMetrics(SM_CXSCREEN) / 2 - 160;
        let y = GetSystemMetrics(SM_CYSCREEN) / 2 - 60;
        [x, x + 180].map(|x| {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                class.lpszClassName,
                w!("Oink source release test"),
                WS_POPUP | WS_VISIBLE,
                x,
                y,
                140,
                140,
                None,
                None,
                Some(instance.into()),
                None,
            )
            .unwrap()
        })
    };
    struct Cleanup<'a> {
        input: &'a WinInput,
        windows: [HWND; 2],
        before: Point,
        start: Point,
        armed: Cell<bool>,
    }
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            self.input.stop();
            // Settle any test press before removing its only allowed recipient.
            if self.armed.get() {
                let _ = self.input.release_drag_at(self.start);
            }
            let until = Instant::now() + Duration::from_millis(50);
            while Instant::now() < until {
                let mut message = MSG::default();
                // SAFETY: drain this test thread's own messages before destroying its windows.
                unsafe {
                    while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&message);
                        DispatchMessageW(&message);
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            // SAFETY: destroy only this thread's two self-owned windows.
            unsafe {
                for window in self.windows {
                    let _ = DestroyWindow(window);
                }
            }
            let _ = self.input.inject(&InjectEvent::MoveTo { pos: self.before });
        }
    }
    let positions = windows.map(|window| {
        let mut rect = windows::Win32::Foundation::RECT::default();
        // SAFETY: live self-owned window and valid output rectangle.
        unsafe { GetWindowRect(window, &mut rect) }.unwrap();
        Point::new(f64::from(rect.left + 50), f64::from(rect.top + 50))
    });
    let _cleanup = Cleanup {
        input: &input,
        windows,
        before,
        start: positions[0],
        armed: Cell::new(false),
    };
    let mut clip = windows::Win32::Foundation::RECT::default();
    // SAFETY: read-only query; never change another owner's pointer confinement.
    unsafe { GetClipCursor(&mut clip) }.unwrap();
    for (position, window) in positions.into_iter().zip(windows) {
        assert!(
            position.x >= f64::from(clip.left)
                && position.x < f64::from(clip.right)
                && position.y >= f64::from(clip.top)
                && position.y < f64::from(clip.bottom),
            "existing cursor confinement excludes the self-owned fixture"
        );
        // SAFETY: read-only hit test before any button is sent.
        let hit = unsafe {
            WindowFromPoint(POINT {
                x: position.x as i32,
                y: position.y as i32,
            })
        };
        assert_eq!(hit, window);
    }
    // SAFETY: foreground only our self-owned source window before synthetic input.
    unsafe {
        let _ = SetForegroundWindow(windows[0]);
    }
    UPS.with_borrow_mut(Vec::clear);
    DOWNS.with_borrow_mut(|count| *count = 0);
    check(&input, windows, positions, &_cleanup.armed);
}

#[test]
#[ignore = "device: requires a reserved interactive Windows desktop"]
fn source_up_returns_to_recorded_start_after_cursor_moves_to_another_window() {
    with_owned_windows(w!("OinkSourceReleaseFixture"), check_source_release);
}

fn check_source_release(input: &WinInput, windows: [HWND; 2], positions: [Point; 2], armed: &Cell<bool>) {
    for positioned in [false, true] {
        armed.set(true);
        input.press_drag_at(positions[0]).unwrap();
        pump_until(|| DOWNS.with_borrow(|count| *count > usize::from(positioned)));
        input.inject(&InjectEvent::MoveTo { pos: positions[1] }).unwrap();
        pump_until(|| input.cursor_position().unwrap() == positions[1]);
        eprintln!(
            "phase positioned={positioned} live={:?} start={:?}",
            input.cursor_position().unwrap(),
            positions[0]
        );
        if positioned {
            input.release_drag_at(positions[0]).unwrap();
        } else {
            input
                .inject(&InjectEvent::Button {
                    button: oink_foundation::input::MouseButton::Left,
                    pressed: false,
                })
                .unwrap();
        }
        armed.set(false);
        pump_until(|| UPS.with_borrow(|events| events.len() > usize::from(positioned)));
    }
    UPS.with_borrow(|events| {
        eprintln!("unpositioned recipient=live-window; positioned recipient=recorded-start; events={events:?}");
        assert_eq!(
            events.as_slice(),
            &[(windows[1].0 as usize, 50, 50), (windows[0].0 as usize, 50, 50)]
        );
    });
}

/// Only the disposable hosted desktop runs this. Exercise real LL hooks and
/// OS delivery, not just an LRESULT. No network, peer or user session.
#[test]
#[ignore = "device: isolated GitHub-hosted Windows desktop only"]
fn native_simulated_input_reaches_the_local_window_with_cross_screen_capture_active() {
    assert_eq!(std::env::var("RUNNER_ENVIRONMENT").as_deref(), Ok("github-hosted"));
    with_owned_windows(w!("OinkExternalInputFixture"), check_local_input);
}

fn check_local_input(input: &WinInput, windows: [HWND; 2], positions: [Point; 2], armed: &Cell<bool>) {
    use crate::capture_loop::{CaptureLoop, Wake};
    use crate::{CapturedEvent, Disposition};
    use oink_foundation::input::MouseButton;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };

    struct Owner {
        forward: Arc<AtomicBool>,
        routed: Arc<AtomicUsize>,
    }
    impl CaptureLoop for Owner {
        fn set_wake(&mut self, _: Wake) {}
        fn event(&mut self, event: &CapturedEvent) -> Disposition {
            if event.physical {
                return Disposition::Pass;
            }
            self.routed.fetch_add(1, Ordering::Relaxed);
            Disposition::Swallow
        }
        fn forward_injected_input(&self) -> bool {
            self.forward.load(Ordering::Relaxed)
        }
        fn poll(&mut self, _: Instant) -> Option<Instant> {
            None
        }
        fn stopped(&self) -> bool {
            false
        }
    }

    let [target, park] = positions;
    // SAFETY: read-only foreground and hit tests on this isolated desktop.
    let owns_target = || unsafe {
        GetForegroundWindow() == windows[0]
            && WindowFromPoint(POINT {
                x: target.x as i32,
                y: target.y as i32,
            }) == windows[0]
    };
    pump_until(owns_target);
    let forward = Arc::new(AtomicBool::new(
        oink_routing::RoutingSettings::default().forward_injected_input,
    ));
    let routed = Arc::new(AtomicUsize::new(0));
    input
        .start_loop(Box::new(Owner {
            forward: forward.clone(),
            routed: routed.clone(),
        }))
        .unwrap();
    pump_until(|| input.capture_active() == Some(true));
    input.set_mode(CaptureMode::Remote { park }).unwrap();
    pump_until(|| input.cursor_position().unwrap() == park);

    // Same OS source as applications using untagged SendInput, not an Oink echo.
    // SAFETY: read-only virtual desktop metrics, matching the production MoveTo transform.
    let mut movement = unsafe {
        inject::move_abs(
            inject::normalize(
                target.x as i32,
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
            ),
            inject::normalize(
                target.y as i32,
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            ),
        )
    };
    movement.Anonymous.mi.dwExtraInfo = 0;
    assert_eq!(warp::send(&[movement]), 1);
    pump_until(|| input.cursor_position().unwrap() == target && owns_target());
    let mut events = [
        inject::button(MouseButton::Left, true).unwrap(),
        inject::button(MouseButton::Left, false).unwrap(),
        inject::key(KeyCode::keyboard(4), true).unwrap(),
        inject::key(KeyCode::keyboard(4), false).unwrap(),
        inject::wheel(120, false),
    ];
    for event in &mut events {
        if event.r#type == windows::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE {
            event.Anonymous.mi.dwExtraInfo = 0;
        } else {
            event.Anonymous.ki.dwExtraInfo = 0;
        }
    }
    KEY_EDGES.set((0, 0));
    WHEELS.set(0);
    assert!(owns_target() && input.cursor_position().unwrap() == target);
    armed.set(true);
    let sent = warp::send(&events);
    armed.set(sent == 1);
    if sent == 3 {
        warp::send(&events[3..4]);
    }
    assert_eq!(sent as usize, events.len());
    pump_until(|| KEY_EDGES.get() == (1, 1) && WHEELS.get() == 1 && UPS.with_borrow(|ups| !ups.is_empty()));
    assert_eq!(DOWNS.with_borrow(|n| *n), 1);
    UPS.with_borrow(|ups| assert_eq!(ups.as_slice(), [(windows[0].0 as usize, 50, 50)]));
    assert_eq!(routed.load(Ordering::Relaxed), 0);

    // Positive control: an opted-in wheel must actually enter the capture
    // owner. A silently detached hook cannot pass this probe.
    assert!(owns_target());
    forward.store(true, Ordering::Relaxed);
    assert_eq!(warp::send(&events[4..]), 1);
    pump_until(|| routed.load(Ordering::Relaxed) == 1);
    assert_eq!(WHEELS.get(), 1);
}
