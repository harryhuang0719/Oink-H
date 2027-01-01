//! Explorer owns the notification icon. Receive actual shell drops only on a
//! user-opened, normal-integrity tool window, never on the taskbar or WebView.
use oink_agent::config::UiLanguage;
use std::{cell::Cell, sync::Once};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::{
            COLOR_BTNFACE, CreateFontIndirectW, DeleteObject, GetMonitorInfoW, GetSysColorBrush, HFONT,
            MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI, SystemParametersInfoForDpi},
            Input::KeyboardAndMouse::VK_ESCAPE,
            Shell::HDROP,
            WindowsAndMessaging::*,
        },
    },
    core::{Error, PCWSTR, Result, w},
};

const CLASS: PCWSTR = w!("OinkDropTarget");
const TITLE: PCWSTR = w!("Oink Drop");
static REGISTER: Once = Once::new();
thread_local! {
    static WINDOW: Cell<Option<HWND>> = const { Cell::new(None) };
    static FONT: Cell<HFONT> = Cell::new(HFONT::default());
    static LANGUAGE: Cell<UiLanguage> = const { Cell::new(UiLanguage::Auto) };
}

fn instructions(language: UiLanguage) -> PCWSTR {
    match language {
        UiLanguage::SimplifiedChinese => w!("将文件或文件夹拖到这里\r\n在 Oink 中选择设备并确认发送。"),
        UiLanguage::TraditionalChinese => w!("將檔案或資料夾拖到這裡\r\n在 Oink 中選擇裝置並確認傳送。"),
        _ => w!("Drop files or folders here.\r\nChoose a device and confirm in Oink."),
    }
}

fn failed(language: UiLanguage) {
    let message = match language {
        UiLanguage::SimplifiedChinese => w!("无法添加所选项目。请打开 Oink，然后重试。一次最多选择 64 项。"),
        UiLanguage::TraditionalChinese => w!("無法加入所選項目。請開啟 Oink，然後再試一次。一次最多選擇 64 項。"),
        _ => w!("Could not add this selection. Open Oink and try again with up to 64 files or folders."),
    };
    // SAFETY: static strings, no cross-thread parent window or user paths.
    unsafe { MessageBoxW(None, message, TITLE, MB_OK | MB_ICONWARNING) };
}

pub(super) fn open(point: POINT, language: UiLanguage) {
    LANGUAGE.set(language);
    if show(point, language).is_err() {
        failed(language);
    }
}

fn show(point: POINT, language: UiLanguage) -> Result<()> {
    // SAFETY: the window, label and class live only on Tauri's main thread.
    // No HWND or pointer into a shell payload is given to the staging worker.
    unsafe {
        let monitor = MonitorFromPoint(point, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info).ok()?;
        let (mut dpi, mut y_dpi) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut y_dpi);
        let area = info.rcWork;
        let [x, y, width, height] =
            super::drop_bounds([area.left, area.top, area.right, area.bottom], [point.x, point.y], dpi);
        let hwnd = if let Some(hwnd) = WINDOW.get() {
            SetWindowTextW(GetDlgItem(Some(hwnd), 1)?, instructions(language))?;
            SetWindowPos(hwnd, None, x, y, width, height, SWP_NOZORDER)?;
            hwnd
        } else {
            let instance = GetModuleHandleW(None)?;
            REGISTER.call_once(|| {
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(window_proc),
                    hInstance: instance.into(),
                    lpszClassName: CLASS,
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    hbrBackground: GetSysColorBrush(COLOR_BTNFACE),
                    ..Default::default()
                });
            });
            let hwnd = CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_TOPMOST | WS_EX_ACCEPTFILES,
                CLASS,
                TITLE,
                WS_CAPTION | WS_SYSMENU,
                x,
                y,
                width,
                height,
                None,
                None,
                Some(instance.into()),
                None,
            )?;
            // SS_CENTER is grouped with SystemServices in windows-rs. Use a
            // real STATIC control for system colors and screen-reader text.
            const SS_CENTER: WINDOW_STYLE = WINDOW_STYLE(1);
            if let Err(error) = CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                instructions(language),
                WS_VISIBLE | WS_CHILD | SS_CENTER,
                0,
                0,
                0,
                0,
                Some(hwnd),
                Some(HMENU(std::ptr::without_provenance_mut(1))),
                Some(instance.into()),
                None,
            ) {
                let _ = DestroyWindow(hwnd);
                return Err(error);
            }
            WINDOW.set(Some(hwnd));
            hwnd
        };
        if let Err(error) = layout(hwnd) {
            let _ = DestroyWindow(hwnd);
            return Err(error);
        }
        let _ = ShowWindow(hwnd, SW_SHOWNORMAL);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

fn set_font(font: HFONT) {
    let old = FONT.replace(font);
    if !old.is_invalid() {
        // SAFETY: this was our own font; the label no longer references it.
        let _ = unsafe { DeleteObject(old.into()) };
    }
}

fn layout(hwnd: HWND) -> Result<()> {
    // SAFETY: live parent and child on this thread; metrics and rect are
    // writable. Keep the selected font alive until replacement or teardown.
    unsafe {
        let label = GetDlgItem(Some(hwnd), 1)?;
        let mut rect = RECT::default();
        GetClientRect(hwnd, &mut rect)?;
        let dpi = GetDpiForWindow(hwnd);
        let mut metrics = NONCLIENTMETRICSW {
            cbSize: size_of::<NONCLIENTMETRICSW>() as u32,
            ..Default::default()
        };
        SystemParametersInfoForDpi(
            SPI_GETNONCLIENTMETRICS.0,
            metrics.cbSize,
            Some(std::ptr::from_mut(&mut metrics).cast()),
            0,
            dpi,
        )?;
        let font = CreateFontIndirectW(&metrics.lfMessageFont);
        if font.is_invalid() {
            return Err(Error::from_thread());
        }
        SendMessageW(label, WM_SETFONT, Some(WPARAM(font.0 as usize)), Some(LPARAM(1)));
        set_font(font);
        let top = (rect.bottom / 2 - metrics.lfMessageFont.lfHeight.abs() * 5 / 4).max(0);
        MoveWindow(label, 0, top, rect.right, rect.bottom - top, true)
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    // SAFETY: DefWindowProc owns ordinary chrome, close and activation. The
    // suggested DPI rectangle is borrowed only for this WM_DPICHANGED call.
    unsafe {
        match msg {
            WM_DROPFILES => {
                let paths = crate::drop_picker_windows::take_drop(HDROP(wp.0 as *mut _));
                let language = LANGUAGE.get();
                let _ = DestroyWindow(hwnd);
                if let Ok(paths) = paths {
                    let worker = std::thread::Builder::new()
                        .name("oink-drop-tray".into())
                        .spawn(move || {
                            if oink_agent::direct_drop::stage_paths(paths).is_err() {
                                failed(language);
                            }
                        });
                    if worker.is_err() {
                        failed(language);
                    }
                } else {
                    failed(language);
                }
                return LRESULT(0);
            }
            WM_KEYDOWN if wp.0 == VK_ESCAPE.0 as usize => {
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            WM_DPICHANGED if WINDOW.get() == Some(hwnd) => {
                let rect = *(lp.0 as *const RECT);
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    rect.left,
                    rect.top,
                    rect.right - rect.left,
                    rect.bottom - rect.top,
                    SWP_NOZORDER | SWP_NOACTIVATE,
                );
                let _ = layout(hwnd);
                return LRESULT(0);
            }
            WM_NCDESTROY if WINDOW.get() == Some(hwnd) => {
                WINDOW.set(None);
                set_font(HFONT::default());
            }
            _ => {}
        }
        DefWindowProcW(hwnd, msg, wp, lp)
    }
}
