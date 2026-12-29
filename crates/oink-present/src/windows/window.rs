//! The picture's own child window. It only shows pixels: it is disabled, so the
//! mouse goes to the page underneath and the viewer keeps focus and activation.
//!
//! The page's windows belong to the browser's process. `HTTRANSPARENT` hands a
//! message on only within one thread: answered here, both threads leave the
//! message to the other one, and on Windows 10 a single click in the picture
//! then blocks the title bar, the toolbar and all other input of the viewer.

use super::cursor::{CursorWindow, UPDATE_CURSOR};
use crate::{CursorOverlay, Rect};
use anyhow::{Context, Result, bail};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateRectRgn, DeleteObject, HBRUSH, SetWindowRgn, ValidateRect};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, GWLP_USERDATA, GetClientRect, GetWindowLongPtrW, GetWindowThreadProcessId,
    HWND_TOP, IDC_ARROW, IsIconic, IsWindowVisible, LoadCursorW, PostMessageW, RegisterClassExW, SW_HIDE, SW_SHOWNA,
    SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SetWindowLongPtrW, SetWindowPos, ShowWindowAsync, WM_APP, WM_CLOSE,
    WM_ERASEBKGND, WM_NCDESTROY, WM_PAINT, WM_SIZE, WNDCLASSEXW, WS_CHILD, WS_CLIPSIBLINGS, WS_DISABLED,
    WS_EX_NOPARENTNOTIFY,
};
use windows::core::{PCWSTR, w};

const CLASS_NAME: PCWSTR = w!("Oink-H-ExtendedDisplayPicture");
const UPDATE_CLIP: u32 = WM_APP + 2;
const UNCLIPPED: i32 = -1;

/// The window procedure owns one reference through the window's user data and
/// clears the flag when the window goes.
struct Shared {
    alive: AtomicBool,
    clip: AtomicI32,
    cursor: Option<CursorWindow>,
}

pub(crate) struct PictureWindow {
    hwnd: isize,
    parent: isize,
    shared: Arc<Shared>,
    refresh_hz: AtomicU32,
    visibility_epoch: AtomicU32,
    requested_visible: AtomicBool,
}

impl PictureWindow {
    /// Creates the hidden window as a child of `parent`. Call on the thread
    /// that owns `parent`; that thread's message loop serves this window too.
    pub fn create(parent: isize) -> Result<Self> {
        // SAFETY: no arguments; the returned handle is this module's, valid for the process lifetime.
        let module = unsafe { GetModuleHandleW(None) }.context("module handle is unavailable")?;
        let instance = HINSTANCE(module.0);
        static CLASS: OnceLock<bool> = OnceLock::new();
        let registered = *CLASS.get_or_init(|| {
            let class = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                lpfnWndProc: Some(window_procedure),
                hInstance: instance,
                // SAFETY: a null instance with a predefined identifier loads a system cursor.
                hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
                // No background brush: the swap chain covers every pixel.
                hbrBackground: HBRUSH::default(),
                lpszClassName: CLASS_NAME,
                ..Default::default()
            };
            // SAFETY: `class` is fully initialized and its strings are static.
            unsafe { RegisterClassExW(&class) != 0 }
        });
        if !registered {
            bail!("the picture window class could not be registered");
        }
        // As large as the viewer from the start: the first picture is then
        // drawn at a real size even if it arrives before the first placement.
        let (width, height) = client_size(parent).unwrap_or((1, 1));
        // SAFETY: the class is registered, `parent` is the caller's live window on this thread.
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_NOPARENTNOTIFY,
                CLASS_NAME,
                PCWSTR::null(),
                WS_CHILD | WS_CLIPSIBLINGS | WS_DISABLED,
                0,
                0,
                width.max(1) as i32,
                height.max(1) as i32,
                Some(HWND(parent as _)),
                None,
                Some(instance),
                None,
            )
        }
        .context("the picture window could not be created")?;
        let cursor = match CursorWindow::create(hwnd) {
            Ok(cursor) => Some(cursor),
            Err(error) => {
                tracing::debug!(%error, "the separate cursor is unavailable");
                None
            }
        };
        let shared = Arc::new(Shared {
            alive: AtomicBool::new(true),
            clip: AtomicI32::new(UNCLIPPED),
            cursor,
        });
        // SAFETY: the window was just created on this thread; its procedure
        // takes this reference back when the window is destroyed.
        unsafe { SetWindowLongPtrW(hwnd, GWLP_USERDATA, Arc::into_raw(Arc::clone(&shared)) as isize) };
        Ok(Self {
            hwnd: hwnd.0 as isize,
            parent,
            shared,
            refresh_hz: AtomicU32::new(0),
            visibility_epoch: AtomicU32::new(0),
            requested_visible: AtomicBool::new(false),
        })
    }

    pub fn set_refresh_hz(&self, hz: u32) {
        self.refresh_hz.store(hz, Ordering::Relaxed);
    }

    pub fn refresh_hz(&self) -> u32 {
        self.refresh_hz.load(Ordering::Relaxed)
    }

    pub fn handle(&self) -> isize {
        self.hwnd
    }

    /// The thread that owns the window, while it exists.
    pub fn thread(&self) -> Option<u32> {
        let hwnd = self.hwnd()?;
        // SAFETY: querying a window handle has no preconditions; a stale one yields 0.
        let thread = unsafe { GetWindowThreadProcessId(hwnd, None) };
        (thread != 0).then_some(thread)
    }

    fn hwnd(&self) -> Option<HWND> {
        self.shared
            .alive
            .load(Ordering::Acquire)
            .then_some(HWND(self.hwnd as _))
    }

    /// ShowWindowAsync may not yet have taken effect. A minimized parent
    /// can still have WS_VISIBLE and a full-sized child.
    pub fn visible(&self) -> bool {
        self.hwnd().is_some_and(|hwnd| {
            self.requested_visible.load(Ordering::Acquire)
                && self.shared.clip.load(Ordering::Acquire) != 0
                // SAFETY: read-only queries on the child and its owning viewer.
                && unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(HWND(self.parent as _)).as_bool() }
        })
    }

    /// A hide and restore can both happen within one call to Present.
    pub(super) fn visible_epoch(&self) -> Option<u32> {
        let epoch = self.visibility_epoch.load(Ordering::Acquire);
        self.visible().then_some(epoch)
    }

    pub fn cursor_available(&self) -> bool {
        self.hwnd().is_some() && self.shared.cursor.is_some()
    }

    pub fn set_cursor(&self, cursor: Option<CursorOverlay>) {
        if let Some((window, overlay)) = self.hwnd().zip(self.shared.cursor.as_ref()) {
            overlay.set_cursor(window, cursor);
        }
    }

    pub fn picture_size(&self, size: (u32, u32)) {
        if let Some((window, overlay)) = self.hwnd().zip(self.shared.cursor.as_ref()) {
            overlay.picture_size(window, size);
        }
    }

    /// Moves the window to `rect` above its siblings and shows or hides it.
    /// A hidden window keeps its place and size, so pictures drawn meanwhile
    /// are right when it appears. Safe from any thread: both requests are
    /// queued to the owning thread.
    pub fn place(&self, rect: Rect, visible: bool) {
        let Some(hwnd) = self.hwnd() else {
            return;
        };
        if rect.width > 0 && rect.height > 0 {
            // SAFETY: the handle is this live window's; a window destroyed meanwhile only fails the call.
            let moved = unsafe {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    rect.x,
                    rect.y,
                    rect.width,
                    rect.height,
                    SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                )
            };
            if let Err(error) = moved {
                tracing::debug!(%error, "picture window could not be placed");
            }
        }
        self.show(visible && rect.width > 0 && rect.height > 0);
    }

    /// Keep the surface and cursor coordinates stable as the controls appear.
    pub fn clip_height(&self, height: Option<i32>) {
        let height = height.unwrap_or(UNCLIPPED);
        if let Some(hwnd) = self.hwnd()
            && self.shared.clip.swap(height, Ordering::AcqRel) != height
        {
            if height == 0 {
                self.visibility_epoch.fetch_add(1, Ordering::AcqRel);
            }
            // SAFETY: no pointers cross threads. The owner reads the latest height.
            let _ = unsafe { PostMessageW(Some(hwnd), UPDATE_CLIP, WPARAM(0), LPARAM(0)) };
        }
    }

    /// Hides the window where it is.
    pub fn hide(&self) {
        self.show(false);
    }

    fn show(&self, visible: bool) {
        if let Some(hwnd) = self.hwnd() {
            if self.requested_visible.swap(visible, Ordering::AcqRel) && !visible {
                self.visibility_epoch.fetch_add(1, Ordering::AcqRel);
            }
            // Shown without activation: the viewer window keeps the focus.
            // SAFETY: as in `place`; the request is posted, never waited for.
            let _ = unsafe { ShowWindowAsync(hwnd, if visible { SW_SHOWNA } else { SW_HIDE }) };
        }
    }

    /// The window's size in pixels; `None` once it no longer exists.
    pub fn client_size(&self) -> Option<(u32, u32)> {
        client_size(self.hwnd()?.0 as isize)
    }
}

impl Drop for PictureWindow {
    fn drop(&mut self) {
        if let Some(hwnd) = self.hwnd() {
            // The owning thread destroys the window when it handles the message.
            // SAFETY: posting to a window handle is safe from any thread.
            let _ = unsafe { PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0)) };
        }
    }
}

/// The client size of `hwnd` in pixels, if the window exists.
pub(super) fn client_size(hwnd: isize) -> Option<(u32, u32)> {
    let mut rect = RECT::default();
    // SAFETY: `rect` is a valid out-pointer; an invalid handle only fails the call.
    unsafe { GetClientRect(HWND(hwnd as _), &mut rect) }.ok()?;
    Some((
        (rect.right - rect.left).max(0) as u32,
        (rect.bottom - rect.top).max(0) as u32,
    ))
}

extern "system" fn window_procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match message {
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            // SAFETY: the system passes this window's own live handle.
            let _ = unsafe { ValidateRect(Some(hwnd), None) };
            LRESULT(0)
        }
        UPDATE_CLIP => {
            if let Some(state) = shared_for_message(hwnd) {
                apply_clip(hwnd, state.clip.load(Ordering::Acquire));
            }
            LRESULT(0)
        }
        UPDATE_CURSOR | WM_SIZE => {
            if let Some(state) = shared_for_message(hwnd)
                && let Some(cursor) = &state.cursor
            {
                if message == UPDATE_CURSOR {
                    cursor.apply(hwnd);
                } else {
                    cursor.window_resized(hwnd);
                }
            }
            if message == UPDATE_CURSOR {
                LRESULT(0)
            } else {
                // SAFETY: retaining the picture window's normal size handling.
                unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
            }
        }
        WM_NCDESTROY => {
            // SAFETY: the user data is either null or the reference stored at
            // creation, taken back exactly once here.
            unsafe {
                let shared = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0) as *const Shared;
                if !shared.is_null() {
                    let shared = Arc::from_raw(shared);
                    shared.alive.store(false, Ordering::Release);
                }
                DefWindowProcW(hwnd, message, wparam, lparam)
            }
        }
        // SAFETY: default handling of this window's own message.
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn apply_clip(hwnd: HWND, height: i32) {
    // SAFETY: on the HWND owner thread. A successful SetWindowRgn takes
    // ownership of the region; a failed one leaves it for us to release.
    unsafe {
        if height == UNCLIPPED {
            SetWindowRgn(hwnd, None, true);
            return;
        }
        // Only the lower edge is clipped, even if the client width changes.
        let region = CreateRectRgn(0, 0, 32_768, height);
        if region.is_invalid() || SetWindowRgn(hwnd, Some(region), true) == 0 {
            if !region.is_invalid() {
                let _ = DeleteObject(region.into());
            }
            // The controls must remain reachable even when GDI is out of resources.
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
            tracing::warn!("could not expose the full-screen toolbar over the picture");
        }
    }
}

fn shared_for_message(hwnd: HWND) -> Option<Arc<Shared>> {
    // SAFETY: only this window's thread reads or replaces GWLP_USERDATA. Keep a
    // reference in case a call made while handling this message closes it.
    unsafe {
        let shared = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const Shared;
        if shared.is_null() {
            return None;
        }
        Arc::increment_strong_count(shared);
        Some(Arc::from_raw(shared))
    }
}

/// Needs an interactive desktop session, as the viewer's other window tests do.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::CursorBitmap;
    use std::sync::mpsc;
    use std::time::{Duration, Instant};
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::{
        DestroyWindow, DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
        WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE, WindowFromPoint,
    };

    const TEST_CLASS: PCWSTR = w!("Oink-H-ExtendedDisplayTest");
    const AREA: Rect = Rect {
        x: 0,
        y: 0,
        width: 240,
        height: 160,
    };

    extern "system" fn test_procedure(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        // SAFETY: default handling of the test windows' own messages.
        unsafe { DefWindowProcW(hwnd, message, wparam, lparam) }
    }

    fn test_window(parent: Option<HWND>, style: WINDOW_STYLE, extended: WINDOW_EX_STYLE) -> HWND {
        // SAFETY: a plain window of the registered class, owned by the calling thread.
        unsafe {
            CreateWindowExW(
                extended,
                TEST_CLASS,
                PCWSTR::null(),
                style | WS_VISIBLE,
                if parent.is_some() { 0 } else { 60 },
                if parent.is_some() { 0 } else { 60 },
                AREA.width,
                AREA.height,
                parent,
                None,
                None,
                None,
            )
        }
        .expect("test window")
    }

    fn pump() {
        let mut message = MSG::default();
        // SAFETY: `message` is a valid out-pointer; only the calling thread's messages are handled.
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
            // SAFETY: a message just taken from this thread's queue.
            unsafe { DispatchMessageW(&message) };
        }
    }

    fn window_at(x: i32, y: i32) -> isize {
        // SAFETY: a query without preconditions.
        unsafe { WindowFromPoint(POINT { x, y }) }.0 as isize
    }

    /// The page belongs to the browser's process; a window of another thread
    /// stands in for it here. Windows asks each of the two threads whose mouse
    /// it is, so both have to find the page, never the picture over it.
    #[test]
    fn every_thread_finds_the_page_under_the_picture_and_its_cursor() {
        let class = WNDCLASSW {
            lpfnWndProc: Some(test_procedure),
            lpszClassName: TEST_CLASS,
            ..Default::default()
        };
        // SAFETY: the class name and the procedure are static.
        assert_ne!(unsafe { RegisterClassW(&class) }, 0);
        let viewer = test_window(None, WS_POPUP, WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE);
        let parent = viewer.0 as isize;
        let centre = (60 + AREA.width / 2, 60 + AREA.height / 2);
        let (created, page) = mpsc::channel();
        let (ask, asked) = mpsc::channel::<()>();
        let browser = std::thread::spawn(move || {
            let page = test_window(Some(HWND(parent as _)), WS_CHILD, WINDOW_EX_STYLE::default());
            created.send(page.0 as isize).unwrap();
            while asked.try_recv() == Err(mpsc::TryRecvError::Empty) {
                pump();
                std::thread::sleep(Duration::from_millis(1));
            }
            let found = window_at(centre.0, centre.1);
            // SAFETY: this thread's own window.
            let _ = unsafe { DestroyWindow(page) };
            found
        });
        let deadline = Instant::now() + Duration::from_secs(20);
        let wait_for = |what: &str, ready: &mut dyn FnMut() -> bool| {
            // A window's child on another thread messages it: keep answering.
            while !ready() {
                assert!(Instant::now() < deadline, "{what}");
                pump();
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        let mut found = None;
        wait_for("the page's window", &mut || {
            found = page.try_recv().ok();
            found.is_some()
        });
        let page = found.unwrap();

        let picture = PictureWindow::create(parent).unwrap();
        assert!(!picture.visible());
        picture.place(AREA, true);
        picture.picture_size((640, 360));
        picture.set_cursor(Some(CursorOverlay {
            x: 32_768,
            y: 32_768,
            bitmap: Arc::new(CursorBitmap {
                width: 16,
                height: 16,
                hot_x: 8,
                hot_y: 8,
                bgra: vec![255; 16 * 16 * 4].into(),
            }),
        }));
        // A test program without a manifest gets no separate cursor on x64.
        let cursor = picture.shared.cursor.as_ref().map(CursorWindow::handle);
        // SAFETY: queries of windows that this thread owns.
        let shown = |window: isize| unsafe { IsWindowVisible(HWND(window as _)) }.as_bool();
        wait_for("the picture and its cursor", &mut || {
            shown(picture.handle()) && cursor.is_none_or(shown)
        });

        let epoch = picture.visible_epoch().expect("visible picture");
        picture.clip_height(Some(0));
        assert!(!picture.visible(), "fully clipped pictures produce no timing samples");
        picture.clip_height(None);
        let restored = picture.visible_epoch().expect("unclipped picture");
        assert_ne!(restored, epoch);
        // A minimized viewer hides both layers, but the same child and
        // cursor must resume without rebuilding the decoder or stealing focus.
        picture.hide();
        assert!(
            picture.visible_epoch().is_none(),
            "hide must fence timing before the next pump"
        );
        wait_for("the hidden picture and cursor", &mut || {
            !shown(picture.handle()) && cursor.is_none_or(|hwnd| !shown(hwnd))
        });
        assert!(!picture.visible());
        picture.place(AREA, true);
        wait_for("the restored picture and cursor", &mut || {
            shown(picture.handle()) && cursor.is_none_or(shown)
        });
        assert_ne!(picture.visible_epoch().expect("restored picture"), restored);
        let here = window_at(centre.0, centre.1);
        ask.send(()).unwrap();
        wait_for("the browser's answer", &mut || browser.is_finished());
        let there = browser.join().unwrap();
        // SAFETY: this thread's own window; the picture is its child and goes with it.
        let _ = unsafe { DestroyWindow(viewer) };
        assert!(
            picture.client_size().is_none(),
            "a closed viewer must retire the presentation surface"
        );
        assert_eq!(
            (here, there),
            (page, page),
            "the picture {} must not take the mouse on any thread",
            picture.handle()
        );
    }
}
