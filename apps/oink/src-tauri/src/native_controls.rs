//! Native shell controls resolve every click against current backend facts.
use oink_agent::{config::UiLanguage, device_cards::DeviceCardsView, native_controls::DisplaySwitch};
use std::sync::Mutex;
use tauri::{AppHandle, Manager};
#[derive(Default)]
struct Snapshot {
    view: Option<DeviceCardsView>,
    display: Option<DisplaySwitch>,
    language: UiLanguage,
    rate: Option<oink_agent::api::EventFrequency>,
    rendered: Option<oink_agent::native_controls::Model>,
}
static SNAPSHOT: Mutex<Snapshot> = Mutex::new(Snapshot {
    view: None,
    display: None,
    language: UiLanguage::Auto,
    rate: None,
    rendered: None,
});

pub fn cards(app: &AppHandle, view: &DeviceCardsView) {
    SNAPSHOT.lock().unwrap().view = Some(view.clone());
    refresh(app);
}
pub fn display(app: &AppHandle, session: Option<&oink_foundation::window_share::WindowSession>) {
    let display = session.and_then(DisplaySwitch::from_session);
    let mut snapshot = SNAPSHOT.lock().unwrap();
    if snapshot.display == display {
        return;
    }
    snapshot.display = display;
    drop(snapshot);
    refresh(app);
}
pub fn language(app: &AppHandle, language: UiLanguage) {
    SNAPSHOT.lock().unwrap().language = language;
    refresh(app);
}
#[cfg(windows)]
pub fn pointer_rate(app: &AppHandle, rate: oink_agent::api::EventFrequency) {
    if SNAPSHOT.lock().unwrap().rate.replace(rate) != Some(rate) {
        refresh(app);
    }
}
pub fn initialize(app: &AppHandle) {
    refresh(app);
    let handle = app.clone();
    let api = app.state::<crate::app::Backend>().api.clone();
    if app.state::<crate::app::Backend>().startup.ready()
        && let Some(api) = api
    {
        std::thread::spawn(move || {
            if let Ok(p) = api.ui_preferences() {
                language(&handle, p.ui_language);
            }
            if let Ok(view) = api.device_cards() {
                cards(&handle, &view);
            }
        });
    }
}
pub fn invoke(app: &AppHandle, id: &str) {
    #[cfg(windows)]
    if id == "drop-target" {
        // A tray gesture only, never exposed through --native-control or IPC.
        crate::app::on_main(app, |_| {
            let language = SNAPSHOT.lock().unwrap().language;
            crate::tray_windows::open_drop_target(resolve_language(language));
        });
        return;
    }
    let app = app.clone();
    let id = id.to_owned();
    tauri::async_runtime::spawn(async move {
        if let Some(action) = oink_agent::native_controls::shell_command(&id) {
            shell_action(&app, action).await;
            return;
        }
        let api = app.state::<crate::app::Backend>().api.clone();
        let Some(api) = api else {
            return;
        };
        let result =
            tauri::async_runtime::spawn_blocking(move || oink_agent::native_controls::dispatch(api.as_ref(), &id))
                .await;
        match result {
            Ok(Ok(Some(action))) => {
                shell_action(&app, action).await;
            }
            Ok(Ok(None)) => {}
            error => tracing::warn!(?error, "native control failed"),
        }
    });
}
/// Native Quit is already an explicit choice. Use the same graceful command as
/// the confirmed in-app flow, rather than opening that flow's confirmation view.
pub(crate) async fn shell_action(app: &AppHandle, action: oink_agent::native_controls::ShellAction) {
    route_shell_action(
        action,
        |view| async move {
            let _ = crate::shell::shell_open(app.clone(), view).await;
        },
        || async move {
            if let Err(error) = crate::commands::shell_quit(app.clone()).await {
                tracing::warn!(?error, "native quit failed");
            }
        },
    )
    .await;
}
async fn route_shell_action<O, Q>(
    action: oink_agent::native_controls::ShellAction,
    open: impl FnOnce(crate::shell_policy::View) -> O,
    quit: impl FnOnce() -> Q,
) where
    O: std::future::Future<Output = ()>,
    Q: std::future::Future<Output = ()>,
{
    use crate::shell_policy::View;
    use oink_agent::native_controls::ShellAction;
    match action {
        ShellAction::Show => open(View::Main).await,
        ShellAction::About => open(View::About).await,
        ShellAction::Quit => quit().await,
    }
}

fn resolve_language(language: UiLanguage) -> UiLanguage {
    if language == UiLanguage::Auto {
        crate::system_locale::auto_language()
    } else {
        language
    }
}

fn refresh(app: &AppHandle) {
    let mut snapshot = SNAPSHOT.lock().unwrap();
    let language = resolve_language(snapshot.language);
    let model = snapshot
        .view
        .as_ref()
        .map_or_else(
            || oink_agent::native_controls::disconnected_model(language),
            |view| oink_agent::native_controls::model(view, language, snapshot.rate),
        )
        .with_display(language, snapshot.display.as_ref());
    if snapshot.rendered.as_ref() == Some(&model) {
        return;
    }
    snapshot.rendered = Some(model.clone());
    drop(snapshot);
    crate::app::on_main(app, move |app| {
        // Snapshot callbacks may arrive on different threads. A delayed older
        // main-thread job must not overwrite a newer menu already scheduled.
        if SNAPSHOT.lock().unwrap().rendered.as_ref() != Some(&model) {
            return;
        }
        #[cfg(target_os = "macos")]
        crate::dock_controls::update(app, &model);
        #[cfg(windows)]
        if let Err(error) = windows_menu(app, &model) {
            tracing::warn!(%error,"native tray menu update failed");
        }
    });
}
#[cfg(windows)]
fn windows_menu(app: &AppHandle, model: &oink_agent::native_controls::Model) -> tauri::Result<()> {
    use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
    let menu = Menu::new(app)?;
    for group in &model.groups {
        let submenu = Submenu::new(app, &group.label, true)?;
        for item in &group.items {
            submenu.append(&CheckMenuItem::with_id(
                app,
                format!("native-{}", item.id),
                &item.label,
                item.enabled,
                item.checked.unwrap_or(false),
                None::<&str>,
            )?)?;
        }
        menu.append(&submenu)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    for item in &model.tasks {
        menu.append(&MenuItem::with_id(
            app,
            format!("native-{}", item.command()),
            &item.label,
            item.enabled,
            None::<&str>,
        )?)?;
    }
    if let Some(tray) = app.tray_by_id("main") {
        tray.set_menu(Some(menu.clone()))?;
        crate::tray_windows::set_menu(menu, model)?;
    }
    if let Err(error) = crate::jump_controls::update(app, model) {
        tracing::warn!(%error,"taskbar menu update failed");
    }
    Ok(())
}

#[cfg(test)]
mod quit_tests {
    use super::*;
    #[tokio::test]
    async fn explicit_native_quit_runs_shutdown_without_opening_any_window() {
        let quit = std::cell::Cell::new(0);
        route_shell_action(
            oink_agent::native_controls::ShellAction::Quit,
            |view| async move {
                panic!("native quit opened {view:?} instead of shutting down");
            },
            || async {
                quit.set(quit.get() + 1);
            },
        )
        .await;
        assert_eq!(quit.get(), 1);
    }
    #[tokio::test]
    async fn native_window_actions_keep_their_requested_views() {
        use crate::shell_policy::View;
        use oink_agent::native_controls::ShellAction;
        for (action, expected) in [(ShellAction::Show, View::Main), (ShellAction::About, View::About)] {
            let opened = std::cell::Cell::new(None);
            route_shell_action(
                action,
                |view| {
                    opened.set(Some(view));
                    std::future::ready(())
                },
                || async {
                    panic!("window action requested shutdown");
                },
            )
            .await;
            assert_eq!(opened.get(), Some(expected));
        }
    }
}
