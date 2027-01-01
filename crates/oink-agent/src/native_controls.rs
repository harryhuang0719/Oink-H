//! One device-control model for native tray, Dock and taskbar menus.
#[cfg(target_os = "macos")]
pub mod macos;

use crate::{
    api::{EventFrequency, HotkeyAction},
    config::UiLanguage,
    device_cards::*,
};
use oink_foundation::window_share::{
    DisplayCommand, WindowDirection, WindowSession, WindowState, WindowTile, valid_session_id, valid_source_display_key,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub id: &'static str,
    pub label: String,
    pub checked: Option<bool>,
    pub enabled: bool,
    // Only ephemeral menu actions carry a session ID, never taskbar launch arguments.
    command: Option<String>,
}
impl Item {
    pub fn command(&self) -> &str {
        self.command.as_deref().unwrap_or(self.id)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub id: &'static str,
    pub label: String,
    pub items: Vec<Item>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Model {
    pub groups: Vec<Group>,
    pub tasks: Vec<Item>,
}

/// Shared projection for ephemeral menu commands and physical shortcuts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplaySwitch {
    pub(crate) session_id: String,
    pub(crate) visible: bool,
    pub(crate) can_move: bool,
}

pub(crate) fn display_visibility(session: &WindowSession) -> Option<bool> {
    if !session.display
        || session.state != WindowState::Ready
        || session.error.is_some()
        || !valid_session_id(&session.id)
    {
        return None;
    }
    Some(session.workspace.as_ref()?.visible)
}

impl DisplaySwitch {
    pub fn from_session(session: &WindowSession) -> Option<Self> {
        let visible = display_visibility(session)?;
        Some(Self {
            visible,
            session_id: session.id.clone(),
            // A v0.8 workspace is sufficient. Viewer visibility alone never
            // authorizes an action on the peer's windows.
            can_move: cfg!(target_os = "macos")
                && visible
                && session.direction == WindowDirection::Source
                && session.geometry.rtp_timestamp.is_some()
                && session
                    .source_display_key
                    .as_deref()
                    .is_some_and(valid_source_display_key),
        })
    }
}

fn display_action(visible: bool) -> &'static str {
    if visible { "display-windows" } else { "display-return" }
}

/// A physical shortcut and its ephemeral menu item always refer to the same
/// operation. Only the existing reversible transfer has no explicit tile.
#[derive(Clone, Copy)]
pub(crate) struct WindowAction {
    pub(crate) hotkey: HotkeyAction,
    id: &'static str,
    tile: Option<WindowTile>,
}

pub(crate) const WINDOW_ACTIONS: [WindowAction; 4] = [
    WindowAction {
        hotkey: HotkeyAction::MoveActiveWindow,
        id: "move-window",
        tile: None,
    },
    WindowAction {
        hotkey: HotkeyAction::SnapWindowLeft,
        id: "snap-window-left",
        tile: Some(WindowTile::Left),
    },
    WindowAction {
        hotkey: HotkeyAction::SnapWindowRight,
        id: "snap-window-right",
        tile: Some(WindowTile::Right),
    },
    WindowAction {
        hotkey: HotkeyAction::SnapWindowFill,
        id: "snap-window-fill",
        tile: Some(WindowTile::Fill),
    },
];

impl Model {
    pub fn with_display(mut self, language: UiLanguage, display: Option<&DisplaySwitch>) -> Self {
        if let Some(display) = display {
            let item = |id| Item {
                id,
                command: Some(format!("{id}:{}", display.session_id)),
                label: label(language, id).into(),
                checked: None,
                enabled: true,
            };
            self.tasks.insert(0, item(display_action(display.visible)));
            if display.can_move {
                self.tasks
                    .splice(1..1, WINDOW_ACTIONS.iter().map(|action| item(action.id)));
            }
        }
        self
    }
}

// A menu item describes an absolute direction. A hotkey toggles the current
// direction, but both must still refer to the session that received the input.
fn resolve_display(session: &WindowSession, session_id: &str, action: Option<&str>) -> Option<DisplayCommand> {
    let visible = display_visibility(session)?;
    if session.id != session_id || action.is_some_and(|id| id != display_action(visible)) {
        return None;
    }
    Some(DisplayCommand::Show { visible: !visible })
}

pub(crate) fn switch_display(
    api: &dyn crate::api::AgentApi,
    session_id: &str,
    action: Option<&str>,
) -> crate::api::ApiResult<()> {
    let sessions = api.window_share_sessions()?;
    let command = sessions
        .first()
        .and_then(|session| resolve_display(session, session_id, action))
        .ok_or_else(|| crate::api::ApiError::Unavailable {
            message: "display switch is unavailable".into(),
        })?;
    api.window_display_control(session_id.to_owned(), command)
}

/// A tracked menu or queued key press can outlive its workspace. Never resolve
/// an old command against the replacement session or reveal a hidden viewer.
fn window_target(session: &WindowSession, session_id: &str) -> Option<DisplaySwitch> {
    if session.id != session_id {
        return None;
    }
    DisplaySwitch::from_session(session).filter(|display| display.can_move)
}

impl WindowAction {
    pub(crate) fn for_hotkey(action: HotkeyAction) -> Option<Self> {
        WINDOW_ACTIONS.iter().find(|a| a.hotkey == action).copied()
    }

    pub(crate) fn apply(self, api: &dyn crate::api::AgentApi, session_id: &str) -> crate::api::ApiResult<()> {
        let display = api
            .window_share_sessions()?
            .first()
            .and_then(|session| window_target(session, session_id))
            .ok_or_else(|| crate::api::ApiError::Unavailable {
                message: "No visible extended display for this window".into(),
            })?;
        let result = match self.tile {
            None => api.window_move_active(display.session_id).map(|_| ()),
            Some(tile) => api.window_snap_active(display.session_id, tile).map(|_| ()),
        };
        // Keep focus on the frontmost app. No window title, peer notification,
        // helper activation or fallback to another app.
        #[cfg(target_os = "macos")]
        if result.is_err()
            && let Err(error) = notify_move_failed(api)
        {
            tracing::warn!(?error, "window move notice unavailable");
        }
        result
    }
}

#[cfg(target_os = "macos")]
fn notify_move_failed(api: &dyn crate::api::AgentApi) -> crate::api::ApiResult<()> {
    use crate::api::{Notification, NotificationLevel};
    let prefs = api.ui_preferences()?;
    if !prefs.notification_level.allows(NotificationLevel::Notice) {
        return Ok(());
    }
    // An unspecified destination follows group pointer focus, possibly a peer.
    let local = api.overview()?.this_device.id;
    let Some(screen) = api
        .layout()?
        .geometry
        .screens
        .into_iter()
        .filter(|s| s.key.device == local && !s.display.is_virtual)
        .max_by_key(|s| s.display.is_primary)
    else {
        return Ok(());
    };
    let system = objc2_foundation::NSLocale::preferredLanguages()
        .firstObject()
        .map_or_else(String::new, |s| s.to_string());
    let language = prefs.ui_language.resolve(&system);
    api.notify(Notification {
        level: NotificationLevel::Notice,
        title: label(language, "move-failed").into(),
        description: label(language, "move-hint").into(),
        screen: Some(screen.key),
        persistent: false,
    })?;
    Ok(())
}

const POINTER_RATES: [(&str, EventFrequency); 4] = [
    ("rate-125", EventFrequency::Hz125),
    ("rate-250", EventFrequency::Hz250),
    ("rate-500", EventFrequency::Hz500),
    ("rate-unlimited", EventFrequency::Unlimited),
];

fn rate_command(id: &str) -> Option<EventFrequency> {
    POINTER_RATES
        .iter()
        .find_map(|&(key, rate)| (id == key).then_some(rate))
}

fn label(language: UiLanguage, id: &str) -> &'static str {
    let text = match id {
        "keyboard" => ["Keyboard", "键盘", "キーボード", "키보드", "鍵盤", "Teclado"],
        "mouse" => ["Mouse", "鼠标", "マウス", "마우스", "滑鼠", "Mouse"],
        "game" => [
            "Game mode",
            "游戏模式",
            "ゲームモード",
            "게임 모드",
            "遊戲模式",
            "Modo de jogo",
        ],
        "microphone" => ["Microphone", "麦克风", "マイク", "마이크", "麥克風", "Microfone"],
        "audio" => ["Audio", "音频", "オーディオ", "오디오", "音訊", "Áudio"],
        "keyboard-disabled" | "mouse-disabled" => ["Disabled", "禁用", "無効", "비활성화", "停用", "Desativar"],
        "keyboard-local" | "mouse-local" | "audio-local" | "microphone-local" => {
            ["Local", "本地", "ローカル", "로컬", "本地", "Local"]
        }
        "keyboard-shared" | "mouse-shared" | "microphone-shared" => {
            ["Shared", "共享", "共有", "공유", "共享", "Compartilhar"]
        }
        "game-auto" => ["Automatic", "自动", "自動", "자동", "自動", "Automático"],
        "game-on" => ["On", "开启", "オン", "켜기", "開啟", "Ativado"],
        "game-off" => ["Off", "关闭", "オフ", "끄기", "關閉", "Desativado"],
        "audio-forward" => ["Forward", "转发", "転送", "전달", "轉送", "Redirecionar"],
        "audio-exit" => ["Audio exit", "出口", "音声出力先", "오디오 출력", "出口", "Saída"],
        "pointer-rate" => [
            "Pointer rate",
            "指针发送频率",
            "ポインタ送信頻度",
            "포인터 전송 빈도",
            "指標傳送頻率",
            "Frequência do ponteiro",
        ],
        "rate-125" => ["125 Hz"; 6],
        "rate-250" => ["250 Hz"; 6],
        "rate-500" => ["500 Hz"; 6],
        "rate-unlimited" => ["Unlimited", "不限制", "制限なし", "제한 없음", "不限制", "Sem limite"],
        "minute" => [
            "Last minute",
            "近 1 分钟",
            "過去 1 分",
            "지난 1분",
            "近 1 分鐘",
            "Último minuto",
        ],
        #[cfg(windows)]
        "recall" => [
            "Bring pointer back to this PC",
            "召回指针到本机",
            "この PC にポインタを戻す",
            "이 PC로 포인터 가져오기",
            "將指標移回本機",
            "Trazer o ponteiro para este PC",
        ],
        #[cfg(not(windows))]
        "recall" => [
            "Bring pointer back to this Mac",
            "召回指针到本机",
            "ポインタをこのMacに戻す",
            "이 Mac으로 포인터 가져오기",
            "將指標移回本機",
            "Trazer o ponteiro para este Mac",
        ],
        "online" => ["Connected", "已连接", "接続中", "연결됨", "已連線", "Conectados"],
        "waiting" => [
            "Waiting for devices",
            "等待设备连接",
            "接続待ち",
            "연결 대기 중",
            "等待裝置連線",
            "Aguardando dispositivos",
        ],
        "paused" => [
            "Sharing paused",
            "共享已暂停",
            "共有を一時停止中",
            "공유 일시 중지됨",
            "共享已暫停",
            "Compartilhamento pausado",
        ],
        "direct" => ["Direct", "直连", "直接接続", "직접 연결", "直連", "Direta"],
        "relay" => ["Relayed", "中继", "リレー接続", "릴레이", "中繼", "Via retransmissão"],
        "lock" => [
            "Lock pointer",
            "锁定指针",
            "ポインターをロック",
            "포인터 잠금",
            "鎖定指標",
            "Travar ponteiro",
        ],
        "unlock" => [
            "Unlock pointer",
            "解锁指针",
            "ポインターのロックを解除",
            "포인터 잠금 해제",
            "解鎖指標",
            "Destravar ponteiro",
        ],
        "hide-screens" => [
            "Hide all screens",
            "隐藏全部屏幕",
            "すべての画面を隠す",
            "모든 화면 숨기기",
            "隱藏全部螢幕",
            "Ocultar todas as telas",
        ],
        "show-screens" => [
            "Show all screens",
            "显示全部屏幕",
            "すべての画面を表示",
            "모든 화면 표시",
            "顯示全部螢幕",
            "Mostrar todas as telas",
        ],
        "pause" => [
            "Pause sharing",
            "暂停共享",
            "共有を一時停止",
            "공유 일시 중지",
            "暫停共享",
            "Pausar compartilhamento",
        ],
        "resume" => [
            "Resume sharing",
            "恢复共享",
            "共有を再開",
            "공유 재개",
            "恢復共享",
            "Retomar compartilhamento",
        ],
        "display-windows" => [
            "Switch to Windows",
            "切换到 Windows 桌面",
            "Windows に切り替える",
            "Windows로 전환",
            "切換到 Windows 桌面",
            "Alternar para o Windows",
        ],
        "move-window" => [
            "Move active window between displays",
            "在扩展屏和 Mac 之间移动当前窗口",
            "現在のウインドウをディスプレイ間で移動",
            "디스플레이 간에 현재 윈도우 이동",
            "在延伸螢幕和 Mac 之間移動目前視窗",
            "Mover a janela ativa entre telas",
        ],
        "snap-window-left" => [
            "Move active window to left half of extended display",
            "前台窗口移到扩展屏左半边",
            "現在のウインドウを拡張ディスプレイの左半分に移動",
            "현재 윈도우를 확장 디스플레이 왼쪽 절반으로 이동",
            "將前景視窗移到延伸螢幕左半部",
            "Mover a janela ativa para a metade esquerda da tela estendida",
        ],
        "snap-window-right" => [
            "Move active window to right half of extended display",
            "前台窗口移到扩展屏右半边",
            "現在のウインドウを拡張ディスプレイの右半分に移動",
            "현재 윈도우를 확장 디스플레이 오른쪽 절반으로 이동",
            "將前景視窗移到延伸螢幕右半部",
            "Mover a janela ativa para a metade direita da tela estendida",
        ],
        "snap-window-fill" => [
            "Fill extended display with active window",
            "前台窗口铺满扩展屏",
            "現在のウインドウで拡張ディスプレイを埋める",
            "현재 윈도우로 확장 디스플레이 채우기",
            "讓前景視窗填滿延伸螢幕",
            "Preencher a tela estendida com a janela ativa",
        ],
        "move-failed" => [
            "Couldn't move the active window",
            "无法移动当前窗口",
            "現在のウインドウを移動できませんでした",
            "현재 윈도우를 이동할 수 없습니다",
            "無法移動目前視窗",
            "Não foi possível mover a janela ativa",
        ],
        "move-hint" => [
            "Select a movable window outside full screen and try again.",
            "请选择可移动的非全屏窗口，然后重试。",
            "フルスクリーンではない移動可能なウインドウを選択して、もう一度お試しください。",
            "전체 화면이 아닌 이동 가능한 윈도우를 선택하고 다시 시도하세요.",
            "請選擇可移動的非全螢幕視窗，然後再試一次。",
            "Escolha uma janela móvel fora da tela cheia e tente novamente.",
        ],
        "display-return" => [
            "Return to extended display",
            "返回扩展屏",
            "拡張ディスプレイに戻る",
            "확장 디스플레이로 돌아가기",
            "返回延伸螢幕",
            "Voltar à tela estendida",
        ],
        "drop-target" => {
            let english = "Open Oink Drop window…";
            [
                english,
                "打开 Oink Drop 拖放窗口…",
                english,
                english,
                "開啟 Oink Drop 拖放視窗…",
                english,
            ]
        }
        "show" => [
            "Show main window",
            "显示主界面",
            "メインウインドウを表示",
            "주 창 표시",
            "顯示主視窗",
            "Mostrar janela principal",
        ],
        "about" => [
            "About Oink-H",
            "关于 Oink-H",
            "Oink-H について",
            "Oink-H 정보",
            "關於 Oink-H",
            "Sobre o Oink-H",
        ],
        "quit" => [
            "Quit Oink-H",
            "退出 Oink-H",
            "Oink-H を終了",
            "Oink-H 종료",
            "結束 Oink-H",
            "Encerrar o Oink-H",
        ],
        _ => ["", "", "", "", "", ""],
    };
    text[match language {
        UiLanguage::SimplifiedChinese => 1,
        UiLanguage::Japanese => 2,
        UiLanguage::Korean => 3,
        UiLanguage::TraditionalChinese => 4,
        UiLanguage::BrazilianPortuguese => 5,
        UiLanguage::English | UiLanguage::Auto => 0,
    }]
}

#[cfg(any(target_os = "macos", test))]
pub(crate) struct MenuLink {
    pub path: oink_network::link::LinkPath,
    pub rtt: Option<std::time::Duration>,
    pub slow_samples: Option<(usize, usize)>,
}

/// Card snapshots omit timing-only changes. Read the current link table once
/// when the menu opens, never subscribe the resident backend to UI telemetry.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn status_lines(
    view: &DeviceCardsView,
    language: UiLanguage,
    mut lookup: impl FnMut(crate::api::DeviceKey) -> Option<MenuLink>,
) -> Vec<String> {
    use oink_network::link::LinkPath;
    use std::fmt::Write;

    let mut lines = vec![String::new()];
    let mut count = 0;
    let mut paused = false;
    for card in &view.cards {
        let suspended = card.pause.as_ref().is_some_and(|p| p.paused);
        if card.is_self {
            paused = suspended;
            continue;
        }
        if !matches!(card.connection, CardConnection::Online { .. }) {
            continue;
        }
        let Some(MenuLink {
            path,
            rtt,
            slow_samples,
        }) = lookup(card.device)
        else {
            continue;
        };
        count += 1;
        let kind = match path {
            LinkPath::Direct => "direct",
            LinkPath::Relayed { .. } => "relay",
        };
        let name = card.name.replace(char::is_control, " ");
        let mut line = format!("{} · {}", name.trim(), label(language, kind));
        if let Some(rtt) = rtt {
            let _ = write!(line, " · {:.0} ms", rtt.as_secs_f64() * 1000.);
        }
        if suspended {
            let _ = write!(line, " · {}", label(language, "paused"));
        }
        lines.push(line);
        if !suspended
            && rtt.is_some()
            && let Some((slow, total)) = slow_samples
        {
            lines.push(format!(
                "{} · {slow}/{total} > {:.0} ms",
                label(language, "minute"),
                Signal::SLOW_RTT_MS
            ));
        }
    }
    lines[0] = if paused {
        format!("Oink-H · {}", label(language, "paused"))
    } else if count == 0 {
        format!("Oink-H · {}", label(language, "waiting"))
    } else {
        format!("Oink-H · {} ({count})", label(language, "online"))
    };
    #[cfg(target_os = "macos")]
    if count == 0
        && !paused
        && view.cards.iter().any(|c| !c.is_self)
        && crate::local_access::permission() == oink_foundation::input::PermissionState::Denied
    {
        lines.push(match language {
            UiLanguage::SimplifiedChinese => "请在「隐私与安全性 → 本地网络」中允许 Oink-H".into(),
            UiLanguage::TraditionalChinese => "請在「隱私權與安全性 → 區域網路」中允許 Oink-H".into(),
            _ => "Allow Oink-H in Privacy & Security → Local Network".into(),
        });
    }
    lines
}

fn invokable(action: Option<&CardAction>) -> bool {
    matches!(action, Some(CardAction::Invoke { .. }))
}

/// The caller resolves Auto using the native process's preferred UI language.
/// Unknown facts never imply a selected mode or an available mutation.
pub fn model(view: &DeviceCardsView, language: UiLanguage, rate: Option<EventFrequency>) -> Model {
    let card = view.cards.iter().find(|c| c.is_self);
    let status = card.and_then(|c| c.status.as_ref());
    let entry = |id, checked, enabled| Item {
        id,
        command: None,
        label: label(language, id).into(),
        checked,
        enabled,
    };
    let group = |id, items| Group {
        id,
        label: label(language, id).into(),
        items,
    };
    let keyboard = |id, mode| {
        let checked = status.is_some_and(|s| {
            if mode == SharingMode::Disabled {
                s.keyboard.disabled == Some(true)
            } else {
                s.keyboard.disabled == Some(false) && s.keyboard.resource.configured_mode == Some(mode)
            }
        });
        let action = status.map(|s| match mode {
            SharingMode::Disabled => &s.actions.keyboard_disabled,
            SharingMode::Local => &s.actions.keyboard_local,
            SharingMode::Shared => &s.actions.keyboard_shared,
        });
        entry(id, Some(checked), invokable(action))
    };
    let mouse = |id, mode| {
        entry(
            id,
            Some(status.is_some_and(|s| s.mouse.configured_mode == Some(mode))),
            invokable(status.map(|s| match mode {
                SharingMode::Disabled => &s.actions.mouse_disabled,
                SharingMode::Local => &s.actions.mouse_local,
                SharingMode::Shared => &s.actions.mouse_shared,
            })),
        )
    };
    let game = |id, mode| {
        entry(
            id,
            Some(status.is_some_and(|s| s.game.preference == Some(mode))),
            invokable(status.map(|s| match mode {
                GamePreference::Auto => &s.game.actions.auto,
                GamePreference::On => &s.game.actions.on,
                GamePreference::Off => &s.game.actions.off,
            })),
        )
    };
    let mut audio = vec![entry(
        "audio-local",
        Some(status.is_some_and(|s| s.speaker.resource.configured_mode == Some(SpeakerMode::Unused))),
        invokable(status.map(|s| {
            if s.speaker.resource.configured_mode == Some(SpeakerMode::Receiver) {
                &s.speaker.resource.action
            } else {
                &s.actions.forwarding_disabled
            }
        })),
    )];
    let exit = view.exit_volume.as_ref().map(|v| v.receiver_device).or_else(|| {
        view.cards
            .iter()
            .find(|c| {
                c.status
                    .as_ref()
                    .is_some_and(|s| s.speaker.resource.configured_mode == Some(SpeakerMode::Receiver))
            })
            .map(|c| c.device)
    });
    if exit.is_some() && exit != card.map(|c| c.device) {
        audio.push(entry(
            "audio-forward",
            Some(status.is_some_and(|s| s.speaker.forwarding_enabled == Some(true))),
            invokable(status.map(|s| &s.actions.forwarding_enabled)),
        ));
    }
    audio.push(entry(
        "audio-exit",
        Some(status.is_some_and(|s| s.speaker.resource.configured_mode == Some(SpeakerMode::Receiver))),
        invokable(status.map(|s| &s.speaker.make_exit_action)),
    ));
    let locked = status.is_some_and(|s| s.cursor.locked_device.is_some());
    let hidden = status.is_some_and(|s| s.screen.configured_mode == Some(SharingMode::Local));
    let pause = card.and_then(|c| c.pause.as_ref());
    let mut menu = Model {
        groups: vec![
            group(
                "keyboard",
                vec![
                    keyboard("keyboard-disabled", SharingMode::Disabled),
                    keyboard("keyboard-local", SharingMode::Local),
                    keyboard("keyboard-shared", SharingMode::Shared),
                ],
            ),
            group(
                "mouse",
                vec![
                    mouse("mouse-disabled", SharingMode::Disabled),
                    mouse("mouse-local", SharingMode::Local),
                    mouse("mouse-shared", SharingMode::Shared),
                ],
            ),
            group(
                "game",
                vec![
                    game("game-auto", GamePreference::Auto),
                    game("game-on", GamePreference::On),
                    game("game-off", GamePreference::Off),
                ],
            ),
            group("audio", audio),
            group(
                "microphone",
                vec![
                    entry(
                        "microphone-local",
                        Some(status.is_some_and(|s| {
                            s.microphone.permission_granted && s.microphone.mode != MicrophoneMode::Source
                        })),
                        invokable(status.map(|s| &s.microphone.local_action)),
                    ),
                    entry(
                        "microphone-shared",
                        Some(status.is_some_and(|s| s.microphone.mode == MicrophoneMode::Source)),
                        invokable(status.map(|s| &s.microphone.share_action)),
                    ),
                ],
            ),
        ],
        tasks: vec![
            entry("recall", None, status.is_some() && !pause.is_some_and(|p| p.paused)),
            entry(
                if locked { "unlock" } else { "lock" },
                None,
                status
                    .is_some_and(|s| !matches!(s.cursor.context, CursorContext::Unknown | CursorContext::LocalPaused)),
            ),
            entry(
                if hidden { "show-screens" } else { "hide-screens" },
                None,
                invokable(status.map(|s| {
                    if hidden {
                        &s.actions.screen_shared
                    } else {
                        &s.actions.screen_local
                    }
                })),
            ),
            entry(
                if pause.is_some_and(|p| p.paused) {
                    "resume"
                } else {
                    "pause"
                },
                None,
                invokable(pause.map(|p| &p.action)) && pause.is_none_or(|p| !p.paused || p.can_resume),
            ),
            #[cfg(windows)]
            entry("drop-target", None, true),
            entry("show", None, true),
            entry("quit", None, true),
        ],
    };
    if let Some(current) = rate {
        let rates = POINTER_RATES
            .iter()
            .map(|&(id, rate)| entry(id, Some(rate == current), true))
            .collect();
        menu.groups.insert(2, group("pointer-rate", rates));
    }
    menu
}

/// Stable argument values contain no device identity or revision token. A launch
/// resolves its action against fresh local facts in the running backend.
pub const ARGUMENT: &str = "--native-control";
/// Accept exactly one recognized command; extra arguments cannot become a
/// partially applied action or an arbitrary backend request.
pub fn launch_command(args: impl IntoIterator<Item = String>) -> Option<String> {
    let args: Vec<_> = args.into_iter().collect();
    if args.len() != 2 || args[0] != ARGUMENT {
        return None;
    }
    let id = &args[1];
    (rate_command(id).is_some()
        || matches!(
            id.as_str(),
            "keyboard-disabled"
                | "keyboard-local"
                | "keyboard-shared"
                | "mouse-disabled"
                | "mouse-local"
                | "mouse-shared"
                | "game-auto"
                | "game-on"
                | "game-off"
                | "audio-local"
                | "audio-forward"
                | "audio-exit"
                | "microphone-local"
                | "microphone-shared"
                | "recall"
                | "lock"
                | "unlock"
                | "show"
                | "pause"
                | "resume"
                | "quit"
        ))
    .then(|| id.clone())
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShellAction {
    Show,
    About,
    Quit,
}

pub fn dispatch(api: &dyn crate::api::AgentApi, id: &str) -> crate::api::ApiResult<Option<ShellAction>> {
    use crate::api::ApiError;
    if let Some(action) = shell_command(id) {
        return Ok(Some(action));
    }
    if let Some((action @ ("display-windows" | "display-return"), session_id)) = id.split_once(':') {
        switch_display(api, session_id, Some(action))?;
        return Ok(None);
    }
    if let Some((name, session_id)) = id.split_once(':')
        && let Some(action) = WINDOW_ACTIONS.iter().find(|action| action.id == name)
    {
        action.apply(api, session_id)?;
        return Ok(None);
    }
    if let Some(rate) = rate_command(id) {
        api.set_input_settings(
            serde_json::from_value(serde_json::json!({"event_frequency": rate})).expect("typed motion frequency"),
        )?;
        return Ok(None);
    }
    let unavailable = || ApiError::Unavailable {
        message: "native control is unavailable".into(),
    };
    let mut view = api.device_cards()?;
    let menu = model(&view, UiLanguage::English, None);
    if !menu
        .tasks
        .iter()
        .chain(menu.groups.iter().flat_map(|g| &g.items))
        .any(|i| i.id == id && i.enabled)
    {
        return Err(unavailable());
    }
    let card = view.cards.iter().find(|c| c.is_self).ok_or_else(unavailable)?;
    if id == "recall" {
        api.return_pointer_home()?;
        return Ok(None);
    }
    if id == "lock" {
        api.lock_focus_to(card.device)?;
        return Ok(None);
    }
    if id == "unlock" {
        api.set_focus_locked(false)?;
        return Ok(None);
    }
    if id == "audio-local"
        && view
            .cards
            .iter()
            .find(|c| c.is_self)
            .and_then(|c| c.status.as_ref())
            .is_some_and(|s| s.speaker.resource.configured_mode == Some(SpeakerMode::Receiver))
    {
        // Relinquishing the exit alone preserves the old source preference.
        // Clear it first so choosing Local cannot start forwarding to a peer
        // when that peer becomes the next exit.
        api.set_audio_settings(
            serde_json::from_value(serde_json::json!({
                "forwarding_enabled": false
            }))
            .expect("static audio preference patch"),
        )?;
        view = api.device_cards()?;
    }
    let card = view.cards.iter().find(|c| c.is_self).ok_or_else(unavailable)?;
    let status = card.status.as_ref();
    let action = match id {
        "pause" | "resume" => card.pause.as_ref().map(|p| &p.action),
        "hide-screens" => status.map(|s| &s.actions.screen_local),
        "show-screens" => status.map(|s| &s.actions.screen_shared),
        "keyboard-disabled" => status.map(|s| &s.actions.keyboard_disabled),
        "keyboard-local" => status.map(|s| &s.actions.keyboard_local),
        "keyboard-shared" => status.map(|s| &s.actions.keyboard_shared),
        "mouse-disabled" => status.map(|s| &s.actions.mouse_disabled),
        "mouse-local" => status.map(|s| &s.actions.mouse_local),
        "mouse-shared" => status.map(|s| &s.actions.mouse_shared),
        "game-auto" => status.map(|s| &s.game.actions.auto),
        "game-on" => status.map(|s| &s.game.actions.on),
        "game-off" => status.map(|s| &s.game.actions.off),
        "microphone-local" => status.map(|s| &s.microphone.local_action),
        "microphone-shared" => status.map(|s| &s.microphone.share_action),
        "audio-exit" => status.map(|s| &s.speaker.make_exit_action),
        "audio-forward" => status.map(|s| &s.actions.forwarding_enabled),
        "audio-local" => status.map(|s| {
            if s.speaker.resource.configured_mode == Some(SpeakerMode::Receiver) {
                &s.speaker.resource.action
            } else {
                &s.actions.forwarding_disabled
            }
        }),
        _ => None,
    };
    let Some(CardAction::Invoke { token, .. }) = action else {
        return Err(unavailable());
    };
    let request_id = crate::device_controls::runtime::fresh_request_id();
    let reply = if matches!(id, "pause" | "resume") {
        api.set_device_paused(request_id, token.clone(), id == "pause")?
    } else {
        api.invoke_device_card_action(request_id, token.clone())?
    };
    if let DeviceControlReply::Completed(done) = reply {
        match done.result {
            DeviceControlResult::Applied | DeviceControlResult::NoChange => {}
            _ => {
                return Err(ApiError::Unavailable {
                    message: format!("native control refused: {:?}", done.result),
                });
            }
        }
    }
    Ok(None)
}

pub fn shell_command(id: &str) -> Option<ShellAction> {
    match id {
        "show" => Some(ShellAction::Show),
        "about" => Some(ShellAction::About),
        "quit" => Some(ShellAction::Quit),
        _ => None,
    }
}
/// A usable shell remains available before connection and after launch failure.
pub fn disconnected_model(language: UiLanguage) -> Model {
    Model {
        groups: Vec::new(),
        tasks: ["show", "about", "quit"]
            .into_iter()
            .map(|id| Item {
                id,
                command: None,
                label: label(language, id).into(),
                checked: None,
                enabled: true,
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn cards() -> DeviceCardsView {
        let mut projector = Projector::new().unwrap();
        let inputs = CardInputs {
            group: None,
            members: vec![CardMember {
                device: oink_foundation::DeviceId([1; 32]).into(),
                name: "This device".into(),
                os: "macos".into(),
                is_self: true,
                ready: true,
                offline_reason: OfflineKind::Disconnected,
                last_seen_ms: None,
                rtt_ms: None,
                live_boot: Some([1; 16]),
                facts: None,
                capabilities: vec![],
                order: None,
            }],
            screen_shared: vec![],
            focus: FocusObservation::default(),
            exit_baseline: false,
            microphone_resolution: Default::default(),
            local_exit_selection_ready: false,
            selected_exit: None,
            exit_claim: None,
            emergency_delivery: None,
        };
        (*projector.update(&inputs, 0).unwrap()).clone()
    }
    fn item<'a>(model: &'a Model, id: &str) -> &'a Item {
        model
            .tasks
            .iter()
            .chain(model.groups.iter().flat_map(|g| &g.items))
            .find(|i| i.id == id)
            .unwrap()
    }
    #[test]
    fn display_menu_follows_native_visibility_and_rejects_obsolete_items() {
        use oink_foundation::window_share::{DisplayWorkspace, WindowGeometry, WindowInfo, WindowRect};
        let rect = WindowRect {
            x: -1668.,
            y: 0.,
            width: 1668.,
            height: 1042.,
        };
        let mut session = WindowSession {
            id: "a".repeat(32),
            peer: oink_foundation::DeviceId([1; 32]),
            source_window: WindowInfo {
                id: 1,
                pid: 1,
                app_name: "Mac".into(),
                title: String::new(),
                rect,
            },
            geometry: WindowGeometry {
                revision: 1,
                rtp_timestamp: None,
                rect,
                width: 1920,
                height: 1200,
            },
            direction: WindowDirection::Source,
            state: WindowState::Ready,
            offer_sdp: None,
            error: None,
            display: true,
            source_display_key: None,
            workspace: None,
        };
        assert!(DisplaySwitch::from_session(&session).is_none());
        session.workspace = Some(DisplayWorkspace::default());
        for state in [WindowState::Connecting, WindowState::Closed, WindowState::Failed] {
            session.state = state;
            assert!(DisplaySwitch::from_session(&session).is_none());
            assert!(resolve_display(&session, &session.id, None).is_none());
        }
        session.state = WindowState::Ready;
        for (direction, visible, title) in [
            (WindowDirection::Source, true, "Switch to Windows"),
            (WindowDirection::Viewer, false, "Return to extended display"),
        ] {
            session.direction = direction;
            session.workspace.as_mut().unwrap().visible = visible;
            let language = UiLanguage::English;
            let menu =
                model(&cards(), language, None).with_display(language, DisplaySwitch::from_session(&session).as_ref());
            let task = &menu.tasks[0];
            assert_eq!(task.label, title);
            assert!(task.enabled);
            let (action, id) = task.command().split_once(':').unwrap();
            assert!(launch_command([ARGUMENT.into(), task.command().to_owned()]).is_none());
            let expected = Some(DisplayCommand::Show { visible: !visible });
            assert_eq!(resolve_display(&session, id, Some(action)), expected);
            assert_eq!(resolve_display(&session, id, None), expected);
            session.workspace.as_mut().unwrap().visible = !visible;
            assert!(resolve_display(&session, id, Some(action)).is_none());
            assert_eq!(
                resolve_display(&session, id, None),
                Some(DisplayCommand::Show { visible })
            );
            session.workspace.as_mut().unwrap().visible = visible;
            session.id = "b".repeat(32);
            assert!(resolve_display(&session, id, Some(action)).is_none());
            assert!(resolve_display(&session, id, None).is_none());
            session.id = "a".repeat(32);
        }
        session.source_display_key = Some("12345678-90AB-CDEF-0123-456789ABCDEF".into());
        session.workspace.as_mut().unwrap().visible = true;
        session.direction = WindowDirection::Source;
        assert!(!DisplaySwitch::from_session(&session).unwrap().can_move);
        session.geometry.rtp_timestamp = Some(0);
        for (direction, visible, eligible) in [
            (WindowDirection::Source, true, cfg!(target_os = "macos")),
            (WindowDirection::Source, false, false),
            (WindowDirection::Viewer, true, false),
        ] {
            session.direction = direction;
            let workspace = session.workspace.as_mut().unwrap();
            workspace.visible = visible;
            for enhanced in [false, true] {
                session.workspace.as_mut().unwrap().enhanced = enhanced;
                let display = DisplaySwitch::from_session(&session).unwrap();
                let menu = Model::default().with_display(UiLanguage::English, Some(&display));
                assert_eq!(window_target(&session, &session.id).is_some(), eligible);
                assert!(window_target(&session, &"b".repeat(32)).is_none());
                for id in [
                    "move-window",
                    "snap-window-left",
                    "snap-window-right",
                    "snap-window-fill",
                ] {
                    let command = menu.tasks.iter().find(|task| task.id == id);
                    assert_eq!(command.is_some(), eligible);
                    assert!(launch_command([ARGUMENT.into(), id.into()]).is_none());
                    if let Some(task) = command {
                        assert_eq!(task.command(), format!("{id}:{}", session.id));
                        assert!(launch_command([ARGUMENT.into(), task.command().into()]).is_none());
                        assert!(shell_command(task.command()).is_none());
                    }
                }
            }
        }
        session.direction = WindowDirection::Source;
        for key in [None, Some("unrelated".into())] {
            session.source_display_key = key;
            assert!(!DisplaySwitch::from_session(&session).unwrap().can_move);
        }
        session.display = false;
        assert!(DisplaySwitch::from_session(&session).is_none());
    }
    #[test]
    fn native_menu_keeps_unknown_modes_unchecked_and_unavailable() {
        let model = model(&cards(), UiLanguage::English, None);
        assert_eq!(
            model.groups.iter().map(|g| g.id).collect::<Vec<_>>(),
            ["keyboard", "mouse", "game", "audio", "microphone"]
        );
        for id in [
            "keyboard-disabled",
            "keyboard-local",
            "keyboard-shared",
            "mouse-disabled",
            "mouse-local",
            "mouse-shared",
        ] {
            assert_eq!(item(&model, id).checked, Some(false));
            assert!(!item(&model, id).enabled);
        }
        assert!(
            !model
                .groups
                .iter()
                .flat_map(|g| &g.items)
                .any(|i| i.id == "audio-forward")
        );
        assert!(item(&model, "show").enabled);
    }
    #[test]
    fn native_menu_uses_configured_modes_and_absolute_pause_actions() {
        let mut view = cards();
        let status = view.cards[0].status.as_mut().unwrap();
        status.mouse.configured_mode = Some(SharingMode::Disabled);
        status.actions.mouse_disabled = CardAction::Invoke {
            command: CardCommand::SetLocalOption,
            token: "mouse".into(),
        };
        status.keyboard.disabled = Some(true);
        status.keyboard.resource.configured_mode = Some(SharingMode::Local);
        status.game.preference = Some(GamePreference::Off);
        view.cards[0].pause = Some(LocalPauseCard {
            action: CardAction::Invoke {
                command: CardCommand::SetDevicePaused,
                token: "pause".into(),
            },
            paused: true,
            can_resume: true,
            reason: PauseReason::LocalUser,
            revision: DecimalU64(1),
        });
        let model = model(&view, UiLanguage::English, None);
        for id in ["mouse-disabled", "keyboard-disabled", "game-off"] {
            assert_eq!(item(&model, id).checked, Some(true));
        }
        assert_eq!(item(&model, "keyboard-local").checked, Some(false));
        assert!(item(&model, "mouse-disabled").enabled);
        assert_eq!(item(&model, "resume").label, "Resume sharing");
        assert_eq!(
            status_lines(&view, UiLanguage::English, |_| None),
            ["Oink-H · Sharing paused"]
        );
        assert!(!item(&model, "recall").enabled);
    }
    #[test]
    fn native_menu_audio_forwarding_appears_only_with_a_group_exit() {
        let mut view = cards();
        view.exit_volume = Some(ExitVolumeCard {
            receiver_device: oink_foundation::DeviceId([2; 32]).into(),
            receiver_name: "Other device".into(),
            output_name: None,
            volume_percent: None,
            muted: None,
            condition: ExitVolumeCondition::StateUnknown,
            version_token: None,
            can_set: false,
            refusal: None,
        });
        let menu = model(&view, UiLanguage::SimplifiedChinese, None);
        assert_eq!(
            menu.groups.iter().map(|g| g.label.as_str()).collect::<Vec<_>>(),
            ["键盘", "鼠标", "游戏模式", "音频", "麦克风"]
        );
        assert_eq!(item(&menu, "audio-forward").label, "转发");
        assert!(!item(&menu, "audio-forward").enabled);
    }

    #[test]
    fn status_uses_current_links_and_never_replays_stale_latency() {
        use oink_network::link::LinkPath;
        let mut view = cards();
        let mut pc = view.cards[0].clone();
        pc.is_self = false;
        pc.device = oink_foundation::DeviceId([2; 32]).into();
        pc.name = "Desk\nPC".into();
        pc.connection = CardConnection::Online {
            signal: Signal::online(Some(999.)),
        };
        view.cards.push(pc);
        let en = UiLanguage::English;
        assert_eq!(status_lines(&view, en, |_| None), ["Oink-H · Waiting for devices"]);
        let current = status_lines(&view, en, |_| {
            Some(MenuLink {
                path: LinkPath::Direct,
                rtt: Some(std::time::Duration::from_millis(17)),
                slow_samples: Some((4, 58)),
            })
        });
        assert_eq!(
            current,
            [
                "Oink-H · Connected (1)",
                "Desk PC · Direct · 17 ms",
                "Last minute · 4/58 > 50 ms"
            ]
        );
        let relay = LinkPath::Relayed {
            via: oink_foundation::DeviceId([3; 32]),
        };
        let rows = status_lines(&view, UiLanguage::SimplifiedChinese, |_| {
            Some(MenuLink {
                path: relay,
                rtt: None,
                slow_samples: Some((2, 6)),
            })
        });
        assert_eq!(rows, ["Oink-H · 已连接 (1)", "Desk PC · 中继"]);
    }

    #[test]
    fn every_menu_label_is_translated_in_every_language() {
        let ids = [
            "move-window",
            "snap-window-left",
            "snap-window-right",
            "snap-window-fill",
            "move-failed",
            "move-hint",
            "display-windows",
            "display-return",
            "pointer-rate",
            "rate-unlimited",
            "minute",
            "recall",
            "online",
            "waiting",
            "paused",
            "direct",
            "relay",
            "keyboard",
            "mouse",
            "game",
            "microphone",
            "audio",
            "keyboard-disabled",
            "mouse-disabled",
            "keyboard-local",
            "mouse-local",
            "audio-local",
            "microphone-local",
            "keyboard-shared",
            "mouse-shared",
            "microphone-shared",
            "game-auto",
            "game-on",
            "game-off",
            "audio-forward",
            "audio-exit",
            "lock",
            "unlock",
            "hide-screens",
            "show-screens",
            "pause",
            "resume",
            "drop-target",
            "show",
        ];
        // Every id the model can emit must be in the list above.
        let menu = model(&cards(), UiLanguage::English, None);
        for id in menu
            .groups
            .iter()
            .flat_map(|g| std::iter::once(g.id).chain(g.items.iter().map(|i| i.id)))
            .chain(menu.tasks.iter().map(|i| i.id))
        {
            assert!(ids.contains(&id) || ["about", "quit"].contains(&id), "{id}");
        }
        for language in [
            UiLanguage::English,
            UiLanguage::SimplifiedChinese,
            UiLanguage::TraditionalChinese,
            UiLanguage::Japanese,
            UiLanguage::Korean,
            UiLanguage::BrazilianPortuguese,
        ] {
            for id in ids.into_iter().chain(["about", "quit"]) {
                let text = label(language, id);
                assert!(!text.trim().is_empty(), "{language:?} {id}");
                // Oink Drop supports Chinese and English. Portuguese also
                // spells "Mouse" and "Local" like English.
                let same = language == UiLanguage::BrazilianPortuguese && (id == "mouse" || id.ends_with("-local"))
                    || id == "drop-target"
                        && !matches!(language, UiLanguage::SimplifiedChinese | UiLanguage::TraditionalChinese);
                if language != UiLanguage::English && !same {
                    assert_ne!(text, label(UiLanguage::English, id), "{language:?} {id}");
                }
            }
        }
        let menu = model(&cards(), UiLanguage::TraditionalChinese, None);
        assert_eq!(
            menu.groups.iter().map(|g| g.label.as_str()).collect::<Vec<_>>()[..3],
            ["鍵盤", "滑鼠", "遊戲模式"]
        );
        assert_eq!(item(&menu, "quit").label, "結束 Oink-H");
    }
}

#[cfg(test)]
mod launch_tests {
    use super::*;
    #[test]
    fn launch_accepts_only_one_fixed_command_without_trailing_arguments() {
        let command = |args: &[&str]| launch_command(args.iter().map(|s| s.to_string()));
        assert_eq!(command(&[ARGUMENT, "mouse-disabled"]), Some("mouse-disabled".into()));
        assert_eq!(command(&[ARGUMENT, "pause"]), Some("pause".into()));
        assert_eq!(command(&[ARGUMENT, "recall"]), Some("recall".into()));
        assert_eq!(command(&[ARGUMENT, "rate-1000"]), None);
        for (id, _) in POINTER_RATES {
            assert_eq!(command(&[ARGUMENT, id]).as_deref(), Some(id));
        }
        for args in [
            vec![],
            vec![ARGUMENT],
            vec![ARGUMENT, "arbitrary"],
            vec![ARGUMENT, "drop-target"],
            vec![ARGUMENT, "show", "extra"],
            vec!["--background", "show"],
        ] {
            assert_eq!(command(&args), None);
        }
    }
}

// The live-node fixture uses debug-only test controls; parser tests above run in both profiles.
#[cfg(all(test, debug_assertions))]
mod dispatch_tests {
    use super::*;
    use crate::{
        api::AgentApi,
        snapshot_tests::{Displays, start_with_clip, until},
    };
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_menu_and_shortcut_cannot_open_a_display() {
        let home = tempfile::tempdir().unwrap();
        let net = oink_test_support::network_config(home.path().into(), "synthetic", 0);
        let node = start_with_clip(&net, &Displays::new("screen"), None).await;
        let stale = "a".repeat(32);
        assert!(dispatch(&node, &format!("display-return:{stale}")).is_err());
        assert!(dispatch(&node, &format!("display-windows:{stale}")).is_err());
        node.on_hotkey(&format!("toggle_display_desktop:{stale}"));
        for action in WINDOW_ACTIONS {
            assert!(dispatch(&node, &format!("{}:{stale}", action.id)).is_err());
            node.on_hotkey(&format!("{}:{stale}", action.hotkey.as_str()));
            node.on_hotkey(action.hotkey.as_str());
        }
        assert!(node.window_share_sessions().unwrap().is_empty());
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tray_rate_choices_preserve_other_input_settings_and_follow_external_changes() {
        let home = tempfile::tempdir().unwrap();
        let net = oink_test_support::network_config(home.path().into(), "synthetic", 0);
        let node = start_with_clip(&net, &Displays::new("screen"), None).await;
        let n = node.clone();
        tokio::task::spawn_blocking(move || {
            n.set_input_settings(serde_json::from_value(serde_json::json!({"device_gain":1.25})).unwrap())
                .unwrap();
            for (id, rate) in POINTER_RATES.into_iter().rev() {
                dispatch(&n, id).unwrap();
                let settings = n.input_settings().unwrap();
                assert_eq!(settings.event_frequency, rate);
                assert_eq!(settings.device_gain, 1.25);
                let view = n.device_cards().unwrap();
                let menu = model(&view, UiLanguage::English, Some(settings.event_frequency));
                for (action, _) in POINTER_RATES {
                    assert_eq!(item_checked(&menu, action), action == id);
                }
            }
            fn item_checked(menu: &Model, action: &str) -> bool {
                menu.groups
                    .iter()
                    .flat_map(|g| &g.items)
                    .find(|i| i.id == action)
                    .unwrap()
                    .checked
                    .unwrap()
            }
        })
        .await
        .unwrap();
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_exit_choice_remains_checked_when_output_is_unavailable() {
        let home = tempfile::tempdir().unwrap();
        let net = oink_test_support::network_config(home.path().into(), "synthetic", 0);
        let node = start_with_clip(&net, &Displays::new("screen"), None).await;
        let n = node.clone();
        tokio::task::spawn_blocking(move || {
            n.set_audio_settings(serde_json::from_value(serde_json::json!({"forwarding_enabled": true})).unwrap())
        })
        .await
        .unwrap()
        .unwrap();
        until("exit action ready", || {
            model(&node.device_cards().unwrap(), UiLanguage::English, None)
                .groups
                .iter()
                .flat_map(|g| &g.items)
                .any(|i| i.id == "audio-exit" && i.enabled)
        })
        .await;
        let n = node.clone();
        tokio::task::spawn_blocking(move || dispatch(&n, "audio-exit"))
            .await
            .unwrap()
            .unwrap();
        until("native exit selected", || {
            model(&node.device_cards().unwrap(), UiLanguage::English, None)
                .groups
                .iter()
                .flat_map(|g| &g.items)
                .any(|i| i.id == "audio-exit" && i.checked == Some(true))
        })
        .await;
        // This node deliberately has no native output. The durable exit choice
        // remains selected, while Local remains an available recovery action.
        let menu = model(&node.device_cards().unwrap(), UiLanguage::English, None);
        let local = menu
            .groups
            .iter()
            .flat_map(|g| &g.items)
            .find(|i| i.id == "audio-local")
            .unwrap();
        assert!(local.enabled);
        let n = node.clone();
        tokio::task::spawn_blocking(move || dispatch(&n, "audio-local"))
            .await
            .unwrap()
            .unwrap();
        assert!(!node.audio_status().unwrap().settings.forwarding_enabled);
        until("failed exit released", || {
            node.audio_status().unwrap().resolution.owner().is_none()
        })
        .await;
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_commands_apply_requested_modes_and_pause_without_toggling_twice() {
        let home = tempfile::tempdir().unwrap();
        let net = oink_test_support::network_config(home.path().into(), "synthetic", 0);
        let node = start_with_clip(&net, &Displays::new("screen"), None).await;
        let (completed, received) = std::sync::mpsc::channel();
        let subscription = node.subscribe(std::sync::Arc::new(move |event| {
            if let crate::api::ApiEvent::DeviceControlCompleted(done) = event {
                let _ = completed.send(done.clone());
            }
        }));
        for id in [
            "keyboard-disabled",
            "keyboard-local",
            "mouse-disabled",
            "mouse-shared",
            "pause",
            "resume",
        ] {
            until("native action is available", || {
                let menu = model(&node.device_cards().unwrap(), UiLanguage::English, None);
                menu.tasks
                    .iter()
                    .chain(menu.groups.iter().flat_map(|g| &g.items))
                    .any(|i| i.id == id && i.enabled)
            })
            .await;
            let n = node.clone();
            tokio::task::spawn_blocking(move || dispatch(&n, id))
                .await
                .unwrap()
                .unwrap_or_else(|error| panic!("{id}: {error:?}"));
            // Card actions acknowledge admission before their owner transaction
            // finishes. Observe the same published facts the native menu uses.
            until("native menu reflects completed action", || {
                // Admission is not success. Report an asynchronous owner refusal
                // with the action ID instead of hiding it behind a menu timeout.
                for done in received.try_iter() {
                    assert!(
                        matches!(
                            done.result,
                            DeviceControlResult::Applied | DeviceControlResult::NoChange
                        ),
                        "{id}: owner completion {:?}",
                        done.result,
                    );
                }
                let menu = model(&node.device_cards().unwrap(), UiLanguage::English, None);
                match id {
                    "pause" => menu.tasks.iter().any(|item| item.id == "resume"),
                    "resume" => menu.tasks.iter().any(|item| item.id == "pause"),
                    _ => menu
                        .groups
                        .iter()
                        .flat_map(|group| &group.items)
                        .any(|item| item.id == id && item.checked == Some(true)),
                }
            })
            .await;
            match id {
                "keyboard-disabled" => {
                    assert_eq!(
                        node.settings().routing.keyboard_mode,
                        oink_foundation::input::InputMode::Disabled
                    )
                }
                "keyboard-local" => {
                    assert!(node.settings().routing.keyboard_mode != oink_foundation::input::InputMode::Disabled);
                    assert_eq!(
                        node.settings().routing.keyboard_mode,
                        oink_foundation::input::InputMode::Local
                    );
                }
                "mouse-disabled" => assert_eq!(
                    node.settings().routing.mouse_mode,
                    oink_foundation::input::InputMode::Disabled
                ),
                "mouse-shared" => assert_eq!(
                    node.settings().routing.mouse_mode,
                    oink_foundation::input::InputMode::Shared
                ),
                "pause" | "resume" => {
                    let paused = id == "pause";
                    until("native absolute pause applied", || {
                        node.device_cards()
                            .unwrap()
                            .cards
                            .iter()
                            .find(|c| c.is_self)
                            .and_then(|c| c.pause.as_ref())
                            .is_some_and(|p| p.paused == paused)
                    })
                    .await;
                    let n = node.clone();
                    let result = tokio::task::spawn_blocking(move || dispatch(&n, id)).await.unwrap();
                    assert!(
                        result.is_err(),
                        "an obsolete pause/resume item cannot toggle the opposite state"
                    );
                }
                _ => unreachable!(),
            }
        }
        node.unsubscribe(subscription);
        node.shutdown().await;
    }
}

#[cfg(test)]
mod startup_menu_tests {
    use super::*;
    #[test]
    fn backend_startup_failure_keeps_show_about_and_quit_available() {
        for language in [
            UiLanguage::English,
            UiLanguage::SimplifiedChinese,
            UiLanguage::TraditionalChinese,
            UiLanguage::Japanese,
            UiLanguage::Korean,
            UiLanguage::BrazilianPortuguese,
        ] {
            let menu = disconnected_model(language);
            assert!(menu.groups.is_empty());
            assert_eq!(
                menu.tasks.iter().map(|i| i.id).collect::<Vec<_>>(),
                ["show", "about", "quit"]
            );
            assert!(
                menu.tasks
                    .iter()
                    .all(|i| i.enabled && !i.label.is_empty() && shell_command(i.id).is_some())
            );
        }
        assert!(shell_command("mouse-shared").is_none());
    }
}
