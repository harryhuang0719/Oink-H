//! One UI event loop owns every product WebView and its activation policy.
use std::sync::Mutex;

use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};

use crate::shell_policy::{Activation, OpenTrigger, View};

#[derive(Default)]
pub struct Shell {
    #[cfg(target_os = "macos")]
    pub(crate) paint: Mutex<crate::window_paint::PaintGate>,
    creation: crate::creation_queue::CreationQueue<WindowRequest>,
    window_ready: Mutex<crate::shell_policy::WindowReadyGate>,
    #[cfg(target_os = "macos")]
    idle_exit: Mutex<IdleExit>,
}

#[cfg(target_os = "macos")]
#[derive(Default)]
struct IdleExit {
    generation: u64,
    task: Option<tauri::async_runtime::JoinHandle<()>>,
}

#[cfg(target_os = "macos")]
impl IdleExit {
    fn cancel(&mut self) {
        // Aborting a timer cannot retract its already queued AppKit callback.
        self.generation = self.generation.wrapping_add(1);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

#[derive(serde::Deserialize)]
#[cfg_attr(windows, allow(dead_code))]
pub(crate) struct TitleTouchLayout {
    pub width: f64,
    pub top: f64,
    pub bottom: f64,
    pub blocked: Vec<[f64; 2]>,
}

#[tauri::command]
pub async fn shell_titlebar_center(
    window: tauri::WebviewWindow,
    touch: Option<TitleTouchLayout>,
) -> Result<Option<f64>, String> {
    #[cfg(target_os = "macos")]
    {
        if window.label() != "main" {
            return Ok(None);
        }
        let (send, receive) = tokio::sync::oneshot::channel();
        window
            .with_webview(move |webview| {
                // SAFETY: with_webview runs on AppKit's main thread and lends the
                // live WKWebView, which inherits NSView, for this callback only.
                let view = unsafe { &*webview.inner().cast::<objc2_app_kit::NSView>() };
                let center = view.window().and_then(|native| {
                    crate::main_window_macos::touch::layout(&native, touch);
                    crate::main_window_macos::traffic_light_center(&native, view)
                });
                let _ = send.send(center);
            })
            .map_err(|error| error.to_string())?;
        receive.await.map_err(|error| error.to_string())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window, touch);
        Ok(None)
    }
}

enum WindowRequest {
    Normal(
        View,
        Activation,
        Option<tokio::sync::oneshot::Sender<Result<(), String>>>,
    ),
    History(u64),
    Viewer(String),
}

fn enqueue(app: &AppHandle, request: WindowRequest) {
    let shell = app.state::<Shell>();
    #[cfg(target_os = "macos")]
    shell.idle_exit.lock().unwrap().cancel();
    if !shell.creation.submit(request) {
        return;
    }
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        handle.state::<Shell>().creation.drain(|mut request| {
            let (label, reply) = match &mut request {
                WindowRequest::Normal(view, _, reply) => (view.label().to_owned(), reply.take()),
                WindowRequest::History(_) => (View::Main.label().to_owned(), None),
                WindowRequest::Viewer(label) => (label.clone(), None),
            };
            #[cfg(windows)]
            let result = execute_request(&handle, request);
            #[cfg(target_os = "macos")]
            let result = {
                let request_handle = handle.clone();
                on_ui(&handle, move || execute_request(&request_handle, request))
            };
            let result = result.map_err(|error| error.to_string());
            if let Err(error) = &result {
                tracing::error!(view = label, %error, "could not open product window");
                if label.starts_with("viewer-") {
                    crate::viewer::creation_failed(&handle, &label);
                    crate::app::on_main(&handle, move |app| {
                        if let Some(window) = app.get_webview_window(&label) {
                            let _ = window.destroy();
                        }
                        window_destroyed(app, &label);
                    });
                }
            }
            if let Some(reply) = reply {
                let _ = reply.send(result);
            }
        });
    });
}

fn execute_request(app: &AppHandle, request: WindowRequest) -> tauri::Result<()> {
    let (view, activation) = match request {
        WindowRequest::Viewer(label) => return create_viewer(app, &label),
        WindowRequest::Normal(view, activation, _) => (view, activation),
        WindowRequest::History(at_ms) => {
            if !app
                .state::<Shell>()
                .window_ready
                .lock()
                .unwrap()
                .request_history(at_ms, oink_agent::layout_sync::now_ms())
            {
                return Ok(());
            }
            (View::Main, OpenTrigger::Hotkey.activation())
        }
    };
    #[cfg(windows)]
    {
        // Do not construct a new main window while quitting or handing it
        // to the installer. Recheck on the UI thread at reveal time too.
        if view == View::Main
            && let Some(backend) = app.try_state::<crate::app::Backend>()
            && !backend.allows_main(false)
            && app.get_webview_window(view.label()).is_none()
        {
            finish_history(app, view.label(), false);
            return Ok(());
        }
        app.state::<Shell>()
            .window_ready
            .lock()
            .unwrap()
            .request_activation(view, activation);
    }
    #[cfg(not(windows))]
    let _ = activation;
    let result = create_normal(app, view);
    if result.is_err() {
        finish_history(app, view.label(), false);
        #[cfg(windows)]
        app.state::<Shell>()
            .window_ready
            .lock()
            .unwrap()
            .take_activation(view.label());
        let app = app.clone();
        let _ = on_ui(&app.clone(), move || {
            sync_activation(&app);
            Ok(())
        });
    }
    result
}

/// UI callbacks must only enqueue. WebView2's native creation pump can reenter
/// IPC/tray/window callbacks while Wry owns its WebContext mutex. One worker
/// drains all window requests, with no gate held across construction.
/// AppKit constructors are dispatched to its main thread by that worker; the
/// reentrant UI thread never waits for the worker or starts another constructor.
pub fn open_normal(app: &AppHandle, view: View) {
    open_with_activation(app, view, OpenTrigger::Launch.activation());
}

pub fn open_with_activation(app: &AppHandle, view: View, activation: Activation) {
    enqueue(app, WindowRequest::Normal(view, activation, None));
}

pub(crate) fn open_history(app: &AppHandle, at_ms: u64) {
    enqueue(app, WindowRequest::History(at_ms));
}

/// Called on actual presentation, not merely when WebView construction
/// returns. macOS may still be waiting for WebKit's first painted frame.
pub(crate) fn finish_history(app: &AppHandle, label: &str, shown: bool) {
    use tauri::{Emitter, EventTarget};
    if label != View::Main.label() {
        return;
    }
    let at_ms = app.state::<Shell>().window_ready.lock().unwrap().finish_history(
        label,
        shown,
        oink_agent::layout_sync::now_ms(),
    );
    if let Some(at_ms) = at_ms {
        let _ = app.emit_to(
            EventTarget::webview_window(label),
            crate::app::EVENT,
            oink_agent::api::ApiEvent::OpenClipboardHistory { at_ms },
        );
    }
}

pub(crate) fn open_viewer(app: &AppHandle, label: String) {
    enqueue(app, WindowRequest::Viewer(label));
}

#[tauri::command]
pub async fn shell_open(app: AppHandle, view: View) -> Result<(), String> {
    let (send, receive) = tokio::sync::oneshot::channel();
    enqueue(
        &app,
        WindowRequest::Normal(view, OpenTrigger::WindowAction.activation(), Some(send)),
    );
    receive.await.map_err(|error| {
        tracing::error!(view = view.label(), %error, "window creation worker ended without a result");
        error.to_string()
    })?
}

#[tauri::command]
pub fn shell_close(app: AppHandle, window: tauri::WebviewWindow) {
    let label = window.label().to_owned();
    crate::app::on_main(&app, move |app| {
        if let Some(window) = app.get_webview_window(&label) {
            let _ = window.destroy();
        }
    });
}

fn builder(app: &AppHandle, view: View) -> WebviewWindowBuilder<'_, tauri::Wry, AppHandle> {
    // App URLs preserve the query in both devUrl and the embedded asset protocol.
    let path = format!("index.html?view={}", view.label());
    let builder = WebviewWindowBuilder::new(app, view.label(), WebviewUrl::App(path.into()))
        .title("Oink-H")
        .initialization_script(crate::app::ERROR_REPORTER)
        .initialization_script(crate::system_locale::initialization_script());
    #[cfg(target_os = "macos")]
    let builder = if view == View::Main && objc2::available!(macos = 27.0) {
        builder.initialization_script("window.__OINK_TITLE_TOUCH__ = true;")
    } else {
        builder
    };
    #[cfg(windows)]
    let builder = {
        let builder = builder.data_directory(oink_foundation::paths::data_dir().join("WebView2"));
        if view == View::Main && !app.state::<crate::app::Backend>().startup.ready() {
            builder.initialization_script(crate::system_locale::startup_language_script())
        } else {
            builder
        }
    };
    builder
}

fn viewer_title(window: &str, source: &str) -> String {
    const SUFFIX: &str = " — Oink-H";
    let mut title: String = format!("{source} · {window}")
        .chars()
        .take(160 - SUFFIX.chars().count())
        .collect();
    title.push_str(SUFFIX);
    title
}

pub(crate) fn extended_display_title(source: &str, language: oink_agent::config::UiLanguage) -> String {
    use oink_agent::config::UiLanguage;
    let label = match language {
        UiLanguage::Auto => return extended_display_title(source, crate::system_locale::auto_language()),
        UiLanguage::English => "Extended display",
        UiLanguage::SimplifiedChinese => "扩展屏",
        UiLanguage::TraditionalChinese => "延伸螢幕",
        UiLanguage::Japanese => "拡張ディスプレイ",
        UiLanguage::Korean => "확장 디스플레이",
        UiLanguage::BrazilianPortuguese => "Tela estendida",
    };
    viewer_title(label, source)
}

const VIEWER_PAGE: &str = "index.html?view=viewer";

fn viewer_navigation(url: &tauri::Url, dev_url: Option<&tauri::Url>) -> bool {
    if let Some(base) = dev_url {
        return base.join(VIEWER_PAGE).is_ok_and(|page| page == *url);
    }
    matches!(
        url.as_str(),
        "tauri://localhost/index.html?view=viewer" | "http://tauri.localhost/index.html?view=viewer"
    )
}

fn create_viewer(app: &AppHandle, label: &str) -> tauri::Result<()> {
    let shell = app.state::<Shell>();
    let generation = shell.window_ready.lock().unwrap().begin_creation(label);
    let Some(session) = crate::viewer::preparing(app, label, generation) else {
        shell.window_ready.lock().unwrap().forget(label);
        sync_activation(app);
        return Ok(());
    };
    #[cfg(target_os = "macos")]
    {
        crate::app_icon::dock(app, true);
        app.set_activation_policy(tauri::ActivationPolicy::Regular)?;
    }
    let title = viewer_title(&session.source_window.title, &session.source_window.app_name);
    let width = (session.geometry.width as f64).clamp(480.0, 1280.0);
    let height =
        (width * session.geometry.height as f64 / session.geometry.width.max(1) as f64 + 44.0).clamp(320.0, 900.0);
    let dev_url = if tauri::is_dev() {
        app.config().build.dev_url.clone()
    } else {
        None
    };
    // The page needs its own storage key before native playback answers.
    // Never put the peer key into the URL, title or navigation history.
    let peer = if session.display && session.workspace.as_ref().is_some_and(|workspace| workspace.enhanced) {
        format!(
            "Object.defineProperty(window, '__OINK_VIEWER_PEER__', {{value: '{}'}});",
            session.peer
        )
    } else {
        String::new()
    };
    let builder = WebviewWindowBuilder::new(app, label, WebviewUrl::App(VIEWER_PAGE.into()))
        .on_navigation(move |url| viewer_navigation(url, dev_url.as_ref()))
        .on_new_window(|_, _| tauri::webview::NewWindowResponse::Deny)
        .title(title)
        .inner_size(width, height)
        .min_inner_size(320.0, 240.0)
        .prevent_overflow()
        .center()
        .visible(false)
        .focused(false)
        .decorations(true)
        .initialization_script(crate::app::ERROR_REPORTER)
        .initialization_script(crate::system_locale::initialization_script())
        .initialization_script(format!(
            "Object.defineProperty(window, '__OINK_WINDOW_GENERATION__', {{value: {generation}}});{peer}"
        ));
    #[cfg(windows)]
    let builder = builder.data_directory(oink_foundation::paths::data_dir().join("WebView2"));
    let window = builder.build()?;
    #[cfg(windows)]
    return finish_normal_windows(app, window, true, false);
    #[cfg(target_os = "macos")]
    {
        let reveal = shell.window_ready.lock().unwrap().created(label);
        if reveal {
            show_normal(app, &window)?;
        }
        Ok(())
    }
}

#[tauri::command]
pub fn shell_ready(app: AppHandle, window: tauri::WebviewWindow, generation: u32) {
    if View::from_label(window.label()).is_none() && !crate::viewer::registered(&app, window.label()) {
        return;
    }
    #[cfg(target_os = "macos")]
    tracing::debug!(view = window.label(), generation, "window presentation: DOM ready");
    crate::app::on_main(&app, move |app| {
        let ready = {
            let shell = app.state::<Shell>();
            let mut gate = shell.window_ready.lock().unwrap();
            gate.ready(window.label(), generation)
        };
        if ready && let Err(error) = show_normal(app, &window) {
            finish_history(app, window.label(), false);
            tracing::error!(view = window.label(), %error, "could not reveal ready product window");
        }
    });
}

#[tauri::command]
pub fn shell_start_title_drag(window: tauri::WebviewWindow) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    if window.label() == View::Main.label() {
        let app = window.app_handle().clone();
        return on_ui(&app, move || crate::main_window_macos::start_title_drag(&window))
            .map_err(|error| error.to_string());
    }
    let _ = window;
    Ok(())
}

fn create_normal(app: &AppHandle, view: View) -> tauri::Result<()> {
    #[cfg(target_os = "macos")]
    {
        crate::app_icon::dock(app, true);
        app.set_activation_policy(tauri::ActivationPolicy::Regular)?;
        crate::app_icon::dock(app, true);
    }
    let label = view.label();
    let created = app.get_webview_window(label).is_none();
    if created {
        tracing::info!(view = label, "creating product window");
        let (width, height) = match view {
            View::Main => (1040.0, 680.0),
            View::About => (360.0, 500.0),
            View::Quit => (480.0, 320.0),
        };
        // The transparent gutter contains only the web silhouette's shadow.
        // Keep the actual product content at its original size/minimum.
        let gutter = if view == View::Main { 24.0 } else { 0.0 };
        let builder = builder(app, view)
            .inner_size(width + gutter * 2.0, height + gutter * 2.0)
            .center()
            .visible(false)
            .focused(false);
        let builder = if view == View::Main {
            builder
                .visible(false)
                // Tauri/Wry clears both the native backing and WebView backing
                // (including WKWebView drawsBackground/underPageBackgroundColor).
                // Disabling the system shadow avoids a rounded rectangle behind
                // the CSS superellipse. About keeps its ordinary native frame.
                .transparent(true)
                .background_color(tauri::window::Color(0, 0, 0, 0))
                .shadow(false)
        } else {
            builder
                .resizable(false)
                .maximizable(false)
                .minimizable(view != View::About)
        };
        #[cfg(target_os = "macos")]
        let builder = if view == View::Main {
            // Native tiling uses these minimums. The visible-edge tracker
            // preserves the larger limit for an ordinary manual resize.
            builder.min_inner_size(640.0, 480.0)
        } else {
            builder
        };
        #[cfg(windows)]
        let builder = if view == View::Main {
            builder.min_inner_size(820.0 + gutter * 2.0, 560.0 + gutter * 2.0)
        } else {
            builder
        };
        #[cfg(target_os = "macos")]
        let builder = builder
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true)
            // Keep the prototype's inset. The web toolbar aligns to the actual
            // native control bounds via shell_titlebar_center: this inset alone
            // produces different visible centres on macOS 14 and 26.
            .traffic_light_position(tauri::LogicalPosition::new(18.0 + gutter, 24.0 + gutter));
        #[cfg(windows)]
        let builder = builder.decorations(view == View::About).shadow(view != View::Main);
        #[cfg(windows)]
        let builder = if view == View::Main {
            // Our receiver follows late/reparented browser HWNDs. Wry 0.57's
            // one-shot registration races those windows on Windows 11.
            builder.disable_drag_drop_handler()
        } else {
            builder
        };
        let generation = app.state::<Shell>().window_ready.lock().unwrap().begin_creation(label);
        let builder = builder.initialization_script(format!(
            "Object.defineProperty(window, '__OINK_WINDOW_GENERATION__', {{value: {generation}}});"
        ));
        let window = match builder.build() {
            Ok(window) => window,
            Err(error) => {
                app.state::<Shell>().window_ready.lock().unwrap().forget(label);
                return Err(error);
            }
        };
        #[cfg(windows)]
        if view == View::Main {
            crate::local_drop_windows::attach(&window)?;
        }
        #[cfg(target_os = "macos")]
        if view == View::Main {
            crate::main_window_macos::prepare(&window)?;
            crate::local_drop::attach(&window)?;
        }
        // React first acknowledges committed DOM/theme and fonts. On macOS,
        // show_normal then waits for WebKit's native drawing barrier while the
        // window remains ordered out; hidden rAF is not a drawing barrier.
    }
    if let Some(window) = app.get_webview_window(label) {
        tracing::info!(view = label, "product window prepared");
        #[cfg(windows)]
        return finish_normal_windows(app, window, created, created && view == View::Main);
        #[cfg(target_os = "macos")]
        {
            let reveal = {
                let shell = app.state::<Shell>();
                let mut gate = shell.window_ready.lock().unwrap();
                if created {
                    gate.created(label)
                } else {
                    gate.can_show(label)
                }
            };
            if reveal {
                show_normal(app, &window)?;
            }
        }
    }
    Ok(())
}

/// The worker may wait for native UI work, but UI callbacks never wait for the
/// creation queue. The one-slot channel also supports an inline main-thread call.
fn on_ui(app: &AppHandle, f: impl FnOnce() -> tauri::Result<()> + Send + 'static) -> tauri::Result<()> {
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    app.run_on_main_thread(move || {
        let _ = send.send(f());
    })?;
    receive.recv().map_err(|_| tauri::Error::FailedToReceiveMessage)?
}

#[cfg(windows)]
fn finish_normal_windows(
    app: &AppHandle,
    window: tauri::WebviewWindow,
    created: bool,
    prepare_main: bool,
) -> tauri::Result<()> {
    let handle = app.clone();
    on_ui(app, move || {
        crate::cursor_dispatch_windows::prepare(&window)?;
        // Win32 child creation and subclassing require the owning UI thread.
        if prepare_main {
            crate::main_window_windows::prepare(&window)?;
        }
        let reveal = {
            let shell = handle.state::<Shell>();
            let mut gate = shell.window_ready.lock().unwrap();
            if created {
                gate.created(window.label())
            } else {
                gate.can_show(window.label())
            }
        };
        if reveal {
            show_normal(&handle, &window)?;
        }
        Ok(())
    })
}

#[cfg(target_os = "macos")]
fn show_normal(app: &AppHandle, window: &tauri::WebviewWindow) -> tauri::Result<()> {
    if crate::viewer::registered(app, window.label()) {
        // An incoming session must not activate the application.
        window.show()?;
        crate::viewer::revealed(app, window);
        return Ok(());
    }
    crate::window_paint_macos::show(app, window)
}

#[cfg(windows)]
fn show_normal(app: &AppHandle, window: &tauri::WebviewWindow) -> tauri::Result<()> {
    let activation = app
        .state::<Shell>()
        .window_ready
        .lock()
        .unwrap()
        .take_activation(window.label());
    show_windows(app, window, activation)?;
    if window.label().starts_with("viewer-") {
        crate::viewer::revealed(app, window);
    }
    Ok(())
}

/// A paired source can return to an existing viewer, not grant foreground
/// permission. Don't use Tao's set_focus or the main window's user grant.
pub(crate) fn reveal_existing_viewer(app: &AppHandle, window: &tauri::WebviewWindow) -> tauri::Result<()> {
    #[cfg(windows)]
    show_windows(app, window, Activation::Background)?;
    #[cfg(target_os = "macos")]
    {
        window.unminimize()?;
        window.show()?;
    }
    crate::viewer::refresh_surface(app, window.label());
    Ok(())
}

/// Called only for an explicit local action on the main window.
pub(crate) fn restore_viewer(app: &AppHandle, window: &tauri::WebviewWindow) -> tauri::Result<()> {
    if !app
        .state::<Shell>()
        .window_ready
        .lock()
        .unwrap()
        .can_show(window.label())
    {
        return Err(tauri::Error::WindowNotFound);
    }
    // The taskbar may have minimized a natively revealed viewer before
    // Tao recorded its visibility. Synchronize it before changing styles.
    #[cfg(windows)]
    window.show()?;
    window.unminimize()?;
    #[cfg(windows)]
    show_windows(app, window, Activation::User)?;
    #[cfg(target_os = "macos")]
    {
        window.show()?;
        window.set_focus()?;
    }
    crate::viewer::refresh_surface(app, window.label());
    Ok(())
}

#[cfg(windows)]
fn show_windows(app: &AppHandle, window: &tauri::WebviewWindow, activation: Activation) -> tauri::Result<()> {
    let visible = window.is_visible()?;
    if window.label() == View::Main.label()
        && let Some(backend) = app.try_state::<crate::app::Backend>()
        && !backend.allows_main(visible)
    {
        finish_history(app, window.label(), false);
        return Ok(());
    }
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, SW_RESTORE, SW_SHOWNOACTIVATE, SetForegroundWindow, ShowWindow,
    };
    let minimized = window.is_minimized()?;
    let hwnd = windows::Win32::Foundation::HWND(window.hwnd()?.0);
    // SAFETY: compare the current foreground handle without dereferencing it.
    if visible && !minimized && unsafe { GetForegroundWindow() } == hwnd {
        finish_history(app, window.label(), true);
        return Ok(());
    }
    crate::app_icon::prepare_window(app, window);
    // A covered window needs only activation. Showing it again could reset
    // its maximized placement. Restore an iconic window on explicit opens.
    // SAFETY: the live product HWND belongs to this UI thread.
    unsafe {
        if !visible || minimized {
            let command = if minimized && activation == Activation::User {
                SW_RESTORE
            } else {
                SW_SHOWNOACTIVATE
            };
            let _ = ShowWindow(hwnd, command);
        }
        // Tao's set_focus falls back to injecting Alt when Windows refuses
        // activation. Never synthesize input or bypass foreground policy.
        if activation == Activation::User && !SetForegroundWindow(hwnd).as_bool() {
            tracing::warn!(view = window.label(), "Windows declined foreground activation");
            finish_history(app, window.label(), false);
        }
    }
    tracing::info!(view = window.label(), "ready product window shown");
    crate::live_views::refresh(app);
    finish_history(app, window.label(), activation == Activation::User);
    Ok(())
}

pub fn sync_activation(app: &AppHandle) {
    #[cfg(target_os = "macos")]
    {
        let normal = app
            .webview_windows()
            .keys()
            .any(|label| View::from_label(label).is_some() || crate::viewer::registered(app, label));
        let policy = if normal {
            tauri::ActivationPolicy::Regular
        } else {
            tauri::ActivationPolicy::Accessory
        };
        if normal {
            crate::app_icon::dock(app, true);
        }
        if let Err(error) = app.set_activation_policy(policy) {
            tracing::error!(%error, "activation policy failed");
        }
        let shell = app.state::<Shell>();
        let mut idle = shell.idle_exit.lock().unwrap();
        idle.cancel();
        if app.webview_windows().is_empty() {
            let app = app.clone();
            let generation = idle.generation;
            // Sharing and the status menu live in the backend. Keep a short
            // grace period only for an immediate close/reopen.
            idle.task = Some(tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                crate::app::on_main(&app, move |app| {
                    let shell = app.state::<Shell>();
                    if shell.idle_exit.lock().unwrap().generation == generation
                        && shell.creation.idle()
                        && app.webview_windows().is_empty()
                    {
                        app.exit(0);
                    }
                });
            }));
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = app;
}

pub fn shutdown(app: &AppHandle) {
    crate::viewer::shutdown(app);
    app.state::<crate::app::Backend>().control.lock().unwrap().take();
    if let Some(remote) = &app.state::<crate::app::Backend>().remote {
        remote.stop_following();
    }
    crate::app::shutdown_capture(app);
}

pub fn window_destroyed(app: &AppHandle, label: &str) {
    #[cfg(target_os = "macos")]
    app.state::<Shell>().paint.lock().unwrap().cancel(label);
    app.state::<Shell>().window_ready.lock().unwrap().forget(label);
    #[cfg(target_os = "macos")]
    if label == "main" {
        crate::main_window_macos::closed();
    }
    sync_activation(app);
}

#[test]
fn viewer_titles_keep_source_and_product_for_long_window_names() {
    let title = viewer_title(&"文".repeat(200), "工作室 Mac");
    assert_eq!(title.chars().count(), 160);
    assert!(title.starts_with("工作室 Mac · "));
    assert!(title.ends_with(" — Oink-H"));
}

#[test]
fn viewer_cannot_navigate_to_the_main_app_or_remote_pages() {
    let allow = |url| viewer_navigation(&tauri::Url::parse(url).unwrap(), None);
    assert!(allow("http://tauri.localhost/index.html?view=viewer"));
    assert!(allow("tauri://localhost/index.html?view=viewer"));
    assert!(!allow("http://tauri.localhost/index.html?view=main"));
    assert!(!allow("https://example.com/index.html?view=viewer"));
    assert!(!allow("http://localhost:1440/index.html?view=viewer"));
}

#[test]
fn extended_display_titles_use_the_viewing_devices_language() {
    use oink_agent::config::UiLanguage;
    for (language, label) in [
        (UiLanguage::English, "Extended display"),
        (UiLanguage::SimplifiedChinese, "扩展屏"),
        (UiLanguage::TraditionalChinese, "延伸螢幕"),
        (UiLanguage::Japanese, "拡張ディスプレイ"),
        (UiLanguage::Korean, "확장 디스플레이"),
        (UiLanguage::BrazilianPortuguese, "Tela estendida"),
    ] {
        assert_eq!(
            extended_display_title("工作室 Mac", language),
            format!("工作室 Mac · {label} — Oink-H")
        );
    }
}

#[cfg(all(test, windows))]
#[path = "shell_desktop_tests.rs"]
mod desktop_tests;
