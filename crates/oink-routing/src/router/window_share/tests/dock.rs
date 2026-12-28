use super::*;
use crate::TopologyLayout;
use oink_display::layout::{Layout, ScreenPlacement};
use oink_foundation::window_share::{DisplayDock, WindowRect};

const EXT: &str = "12345678-90AB-CDEF-0123-456789ABCDEF";
const MAIN: Rect = Rect::new(0., 0., 1728., 1117.);
const PANEL: Rect = Rect::new(0., 0., 2880., 1800.);
const EXTRA: Rect = Rect::new(-1920., 0., 1920., 1200.);

fn dock(visible: bool) -> Option<DisplayDock> {
    Some(DisplayDock {
        session_id: SESSION.into(),
        source: MAC,
        source_display: EXT.into(),
        viewer: WIN,
        viewer_display: "panel".into(),
        visible,
    })
}

fn display(key: &str, bounds: Rect) -> DisplayInfo {
    DisplayInfo {
        key: key.into(),
        name: key.into(),
        bounds,
        pixel_width: bounds.w as u32,
        pixel_height: bounds.h as u32,
        reference_extent: None,
        rotation_deg: 0,
        is_primary: matches!(key, "screen" | "panel"),
        is_builtin: key == "screen",
        is_virtual: key == EXT,
    }
}

fn desktops() -> Vec<DisplayInfo> {
    vec![
        display("screen", MAIN),
        display("top", Rect::new(-192., -1080., 1920., 1080.)),
        display("portrait", Rect::new(1728., -803., 1080., 1920.)),
        display(EXT, EXTRA),
    ]
}

fn layout() -> Layout {
    let mut result = Layout::default();
    let mut add = |owner, display: &DisplayInfo, rect: Rect| {
        let mut s = ScreenPlacement::from_display(owner, display, Point::default());
        s.rect = Rect::new(rect.x / 2000., rect.y / 2000., rect.w / 2000., rect.h / 2000.);
        result.screens.push(s);
    };
    for d in desktops() {
        add(MAC, &d, d.bounds);
    }
    add(WIN, &display("panel", PANEL), Rect::new(-1668., 0., 1668., 1042.));
    result
}

fn install(r: &mut Router, layout: &Layout) {
    r.set_layout(Arc::new(TopologyLayout::from_layout(layout, &Default::default())));
}

fn seat(me: DeviceId) -> Router {
    let mut r = router(me);
    let other = if me == MAC { WIN } else { MAC };
    let panel = vec![display("panel", PANEL)];
    if me == MAC {
        r.set_local_displays(desktops());
        r.set_peer_displays(WIN, panel);
    } else {
        r.set_local_displays(panel);
        r.set_peer_displays(MAC, desktops());
    }
    r.peers.get_mut(&other).unwrap().focus_ready = true;
    install(&mut r, &layout());
    r.set_cursor(Point::new(200., 200.));
    r.out.clear();
    r
}

fn physical(r: &mut Router, x: f64, y: f64, dx: f64) -> Disposition {
    r.on_local_event(
        &CapturedEvent {
            physical: true,
            source: SourceKind::Mouse,
            time_us: 10,
            cursor: Some(Point::new(x, y)),
            event: InputEvent::PointerDelta { dx, dy: 0. },
        },
        10,
    )
}

fn left(r: &Router, y: f64) -> Option<ScreenId> {
    r.layout
        .exit_through_edge(
            &ScreenPos::new(ScreenId::new(MAC, "screen"), Point::new(1., y)),
            (-10., 0.),
        )
        .map(|p| p.screen)
}

#[test]
fn dock_switch_recompiles_one_portal_and_preserves_native_source_scale() {
    let mut mac = seat(MAC);
    let original = mac.layout.clone();
    let win = ScreenId::new(WIN, "panel");
    let native = original.source_reference_per_native_unit(&win).unwrap();
    mac.set_window_share_dock(dock(true));
    assert_eq!(left(&mac, 500.), Some(ScreenId::new(MAC, EXT)));
    assert_eq!(mac.layout.source_reference_per_native_unit(&win), Some(native));
    assert!(!mac.layout.contains_device(WIN));
    assert!(original.contains_device(WIN));
    mac.set_cursor(Point::new(1., 500.));
    assert_eq!(physical(&mut mac, -15., 500., -16.), Disposition::Pass);
    assert_eq!(mac.local_pointer(), Some(Point::new(-15., 500.)));
    assert!(!mac.drain_outputs().iter().any(|o| matches!(
        o,
        Output::Inject(_)
            | Output::SetMode(_)
            | Output::WindowInput { .. }
            | Output::Send {
                msg: Message::Control(ControlMsg::FocusEnter { .. }),
                ..
            }
    )));
    mac.release_window_share(SESSION);
    assert_eq!(left(&mac, 500.), Some(ScreenId::new(MAC, EXT)));
    mac.set_window_share_dock(dock(false));
    assert_eq!(left(&mac, 500.), Some(win.clone()));
    assert_eq!(mac.local_pointer(), Some(MAIN.center()));
    assert!(matches!(&mac.out[..], [Output::Inject(InjectEvent::MoveTo { pos })] if *pos == MAIN.center()));
    let mut changed = layout();
    changed.screens.last_mut().unwrap().rect.y = 0.1;
    install(&mut mac, &changed);
    assert_eq!(left(&mac, 100.), None);
    assert_eq!(left(&mac, 500.), Some(win));
    mac.set_window_share_dock(dock(true));
    assert_eq!(left(&mac, 100.), Some(ScreenId::new(MAC, EXT)));
    mac.set_window_share_dock(None);
    assert_eq!(left(&mac, 100.), None);
    assert_eq!(left(&mac, 500.), Some(ScreenId::new(WIN, "panel")));
    mac.window_share_opening();
    assert_eq!(
        left(&mac, 100.),
        Some(ScreenId::new(MAC, EXT)),
        "a separate session can reuse the UUID"
    );
}

#[test]
fn dock_minimized_native_overshoot_hands_off_or_warps_back_outside_the_shorter_panel() {
    let mut mac = seat(MAC);
    mac.set_window_share_dock(dock(false));
    mac.set_cursor(Point::new(5., 1100.));
    assert_eq!(physical(&mut mac, -250., 1100., -255.), Disposition::Swallow);
    assert_eq!(mac.local_pointer(), Some(Point::new(0., 1100.)));
    assert!(mac.out.contains(&Output::Inject(InjectEvent::MoveTo {
        pos: Point::new(0., 1100.)
    })));
    mac.out.clear();
    mac.set_cursor(Point::new(5., 500.));
    physical(&mut mac, -50., 500., -55.);
    assert_eq!(mac.holder, WIN);
    assert!(mac.out.iter().any(|o| matches!(o, Output::Send {
        to: WIN, msg: Message::Control(ControlMsg::FocusEnter { display, pos, .. }), ..
    } if display == "panel" && PANEL.contains(*pos))));
    mac.set_window_share_dock(dock(true));
    assert_eq!(mac.holder, WIN, "restore does not steal the Windows cursor");
}

#[test]
fn dock_visibility_releases_terminal_drag_before_rehome_and_ignores_late_input() {
    let mut mac = seat(MAC);
    mac.set_window_share_dock(dock(true));
    let geometry = WindowGeometry {
        rect: WindowRect {
            x: EXTRA.x,
            y: EXTRA.y,
            width: EXTRA.w,
            height: EXTRA.h,
        },
        ..geometry()
    };
    let input = |sequence, event| WindowInput {
        session_id: SESSION.into(),
        sequence,
        origin: boot(WIN),
        geometry_revision: 1,
        event,
    };
    let down = WindowInputEvent::Button {
        button: MouseButton::Left,
        pressed: true,
    };
    let point = WindowInputEvent::Pointer { u: 0.25, v: 0.5 };
    mac.set_window_share_source(SESSION.into(), WIN, geometry);
    mac.window_share_input(input(1, point.clone()));
    mac.window_share_input(input(2, down.clone()));
    assert!(mac.pointer_buttons_held());
    mac.out.clear();
    mac.set_window_share_dock(dock(false));
    mac.release_window_share(SESSION);
    mac.set_window_share_source(SESSION.into(), WIN, geometry);
    mac.window_share_input(input(3, point.clone()));
    mac.window_share_input(input(4, down));
    assert!(matches!(&mac.out[..], [
        Output::Inject(InjectEvent::Button { button: MouseButton::Left, pressed: false }),
        Output::Inject(InjectEvent::MoveTo { pos })
    ] if *pos == MAIN.center()));
    assert!(!mac.pointer_buttons_held());
    mac.set_window_share_dock(dock(true));
    mac.set_window_share_source(SESSION.into(), WIN, geometry);
    mac.out.clear();
    mac.window_share_input(input(1, point.clone()));
    assert!(mac.out.is_empty());
    mac.window_share_input(input(5, point));
    assert_eq!(mac.local_pointer(), Some(Point::new(-1440., 600.)));
    mac.release_window_share(SESSION);
    physical(&mut mac, 400., 600., 1840.);
    mac.out.clear();
    mac.set_window_share_dock(None);
    assert_eq!(mac.local_pointer(), Some(Point::new(400., 600.)));
    assert!(mac.out.is_empty(), "an earlier W0 point is not the current pointer");
}

#[test]
fn dock_windows_viewer_preserves_keys_and_returns_to_the_physical_mac_not_itself() {
    let mut win = seat(WIN);
    win.set_window_share_dock(dock(true));
    win.set_window_share_surface(MAC, surface());
    let key = KeyCode::keyboard(4);
    let press = |pressed| local(InputEvent::Key { code: key, pressed });
    assert_eq!(win.on_local_event(&press(true), 1), Disposition::Swallow);
    assert!(
        take_window(&mut win).iter().any(
            |input| input.origin == boot(WIN) && matches!(input.event, WindowInputEvent::Key { pressed: true, .. })
        )
    );
    win.set_window_share_dock(dock(false));
    assert!(matches!(
        &take_window(&mut win)[..],
        [WindowInput {
            event: WindowInputEvent::Release,
            ..
        }]
    ));
    assert_eq!(win.on_local_event(&press(false), 2), Disposition::Swallow);
    assert_eq!(win.on_local_event(&press(true), 3), Disposition::Pass);
    assert_eq!(win.on_local_event(&press(false), 4), Disposition::Pass);
    assert!(take_window(&mut win).is_empty());
    win.set_window_share_surface(MAC, surface());
    assert!(take_window(&mut win).is_empty());
    win.set_window_share_dock(dock(true));
    assert!(matches!(
        &take_window(&mut win)[..],
        [WindowInput {
            event: WindowInputEvent::Pointer { .. },
            ..
        }]
    ));
    win.set_cursor(Point::new(2870., 500.));
    physical(&mut win, 2879., 500., 30.);
    assert_eq!(win.holder, MAC);
    assert!(win.out.iter().any(|o| matches!(o, Output::Send {
        to: MAC, msg: Message::Control(ControlMsg::FocusEnter { display, pos, .. }), ..
    } if display == "screen" && MAIN.contains(*pos))));
    assert!(matches!(
        &take_window(&mut win)[..],
        [WindowInput {
            event: WindowInputEvent::Release,
            ..
        }]
    ));
}

#[test]
fn dock_remote_mouse_traverses_the_visible_mac_seam_without_a_return_packet() {
    for gap_travel in [false, true] {
        let mut mac = seat(MAC);
        let mut geometry = layout();
        geometry.settings.gap_travel = gap_travel;
        install(&mut mac, &geometry);
        mac.set_window_share_dock(dock(true));
        mac.set_cursor(Point::new(2., 500.));
        mac.input_message(
            WIN,
            Message::Input(InputMsg::Motion {
                seq: 1,
                dx: -0.02,
                dy: 0.,
            }),
            300,
        );
        assert_eq!(mac.holder, MAC);
        assert!(EXTRA.contains(mac.local_pointer().unwrap()));
        assert!(!mac.out.iter().any(|output| matches!(
            output,
            Output::WindowInput { .. }
                | Output::Send {
                    msg: Message::Input(_),
                    ..
                }
                | Output::Send {
                    msg: Message::Control(ControlMsg::FocusEnter { .. }),
                    ..
                }
        )));
        mac.set_window_share_dock(dock(false));
        mac.set_cursor(Point::new(2., 500.));
        mac.input_message(
            WIN,
            Message::Input(InputMsg::Motion {
                seq: 2,
                dx: -0.02,
                dy: 0.,
            }),
            600,
        );
        assert_eq!(mac.holder, WIN);
    }
}

#[test]
fn dock_close_before_enumeration_does_not_resurrect_a_ghost_portal() {
    let mut mac = seat(MAC);
    let without_extension = desktops().into_iter().filter(|d| d.key != EXT).collect::<Vec<_>>();
    mac.set_local_displays(without_extension.clone());
    mac.set_window_share_dock(dock(true));
    mac.set_window_share_dock(None);
    mac.set_local_displays(desktops());
    assert_eq!(left(&mac, 500.), Some(ScreenId::new(WIN, "panel")));
    mac.set_local_displays(without_extension);
    assert_eq!(left(&mac, 500.), Some(ScreenId::new(WIN, "panel")));
    assert!(
        !mac.layout
            .gap_topology()
            .unwrap()
            .screens()
            .iter()
            .any(|s| s.id.display == EXT)
    );
}

#[test]
fn dock_retirement_is_idempotent_and_prevents_stale_entries_during_detach() {
    for stop in [
        |r: &mut Router| {
            r.set_window_share_dock(None);
        },
        |r: &mut Router| r.keyboard_session_locked(Some(true)),
        |r: &mut Router| r.set_paused(true),
        |r: &mut Router| r.retire_boot(boot(WIN)),
    ] {
        let mut mac = seat(MAC);
        mac.set_window_share_dock(dock(true));
        stop(&mut mac);
        mac.set_window_share_dock(None);
        assert!(!mac.set_window_share_dock(dock(true)));
        install(&mut mac, &layout());
        assert_eq!(left(&mac, 500.), Some(ScreenId::new(WIN, "panel")));
        mac.set_cursor(EXTRA.center());
        assert!(MAIN.contains(mac.local_pointer().unwrap()));
        let mut changed = layout();
        changed.screens.retain(|s| s.id.display != EXT);
        install(&mut mac, &changed);
        mac.set_cursor(EXTRA.center());
        assert!(MAIN.contains(mac.local_pointer().unwrap()));
    }
}

#[test]
fn dock_needs_current_participants_and_native_attestation_even_when_facts_arrive_last() {
    let mut mac = seat(MAC);
    mac.set_peer_displays(WIN, Vec::new());
    mac.set_window_share_dock(dock(true));
    assert!(mac.layout.contains_device(WIN));
    let mut viewer = display("panel", PANEL);
    viewer.is_virtual = true;
    mac.set_peer_displays(WIN, vec![viewer]);
    assert!(mac.layout.contains_device(WIN));
    mac.set_peer_displays(WIN, vec![display("panel", PANEL)]);
    assert!(!mac.layout.contains_device(WIN));
    let keyboard = boot(DeviceId([3; 32]));
    mac.admit_boot(keyboard);
    assert!(mac.layout.contains_device(WIN));
    mac.retire_boot(keyboard);
    assert!(!mac.layout.contains_device(WIN));
    let mut third = layout();
    third.screens.push(ScreenPlacement::from_display(
        DeviceId([3; 32]),
        &display("panel", PANEL),
        Point::new(5., 0.),
    ));
    install(&mut mac, &third);
    assert!(mac.layout.contains_device(WIN));
    install(&mut mac, &layout());
    assert!(!mac.layout.contains_device(WIN));
    let mut wrong = dock(false).unwrap();
    wrong.viewer_display = "foreign".into();
    assert!(!mac.set_window_share_dock(Some(wrong)));
    assert_eq!(left(&mac, 500.), Some(ScreenId::new(MAC, EXT)));
    mac.set_window_share_dock(dock(false));
    let at = mac.local_pointer();
    mac.input_message(
        WIN,
        Message::Control(ControlMsg::MovePointerEnter {
            epoch: 2,
            display: EXT.into(),
            pos: EXTRA.center(),
            scope: Some(mac.new_focus_scope()),
            pointer_source: Some(WIN),
        }),
        10,
    );
    assert_eq!(
        mac.local_pointer(),
        at,
        "a shortcut cannot override a withdrawn desktop"
    );
}
