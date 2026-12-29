//! Paired nodes use real owner traffic and injected display/session state.
use super::*;
use crate::api::{DeviceKey, ScreenKey};
use oink_foundation::{
    DeviceId,
    window_share::{WindowDirection, WindowGeometry, WindowInfo, WindowRect, WindowSession, WindowState},
};

pub(super) const EXTENDED: &str = "10A04512-985A-460F-8599-7C6D9C4FC7C9";

fn session(peer: DeviceId, direction: WindowDirection) -> WindowSession {
    let rect = WindowRect {
        x: 100.,
        y: 0.,
        width: 100.,
        height: 100.,
    };
    WindowSession {
        id: "00112233445566778899aabbccddeeff".into(),
        peer,
        source_window: WindowInfo {
            id: 71,
            pid: 19,
            app_name: "Source".into(),
            title: "Display".into(),
            rect,
        },
        geometry: WindowGeometry {
            revision: 1,
            rtp_timestamp: Some(1),
            rect,
            width: 100,
            height: 100,
        },
        direction,
        state: WindowState::Ready,
        offer_sdp: None,
        error: None,
        display: true,
        source_display_key: Some(EXTENDED.into()),
        workspace: None,
    }
}

fn install_fixture(node: &Node, value: Option<WindowSession>) {
    *lock(&node.inner.profiles.extension_fixture) = value;
}

fn screen(owner: &Node) -> ScreenKey {
    ScreenKey {
        device: owner.id().into(),
        display: EXTENDED.into(),
    }
}

fn move_request(state: &LayoutProfilesState, key: ScreenKey) -> Request {
    let snapshot = state.snapshot.as_ref().unwrap();
    let placement = snapshot.placements.iter().find(|p| p.device == key.device).unwrap();
    // Pairing can put the other device on either side. Pick a free edge.
    let mut proposed = snapshot.native.iter().find(|n| n.device == key.device).unwrap().clone();
    let origin = [Point::new(-100., 0.), Point::new(0., 100.), Point::new(0., -100.)]
        .into_iter()
        .find(|p| {
            proposed.screens.iter_mut().find(|s| s.screen == key).unwrap().origin = *p;
            crate::layout_profiles::extension::move_one(snapshot, &key, &proposed).is_ok()
        })
        .unwrap();
    Request::PreviewSystemArrangement(PreviewRequest {
        sequence: "1".into(),
        expected_token: state.token.clone(),
        device: key.device,
        moved_screen: key,
        desired_canvas_origin: Point::new(
            placement.origin.x + origin.x * placement.scale,
            placement.origin.y + origin.y * placement.scale,
        ),
    })
}

fn commit(state: &LayoutProfilesState, preview: &PreviewReply, id: &str) -> Request {
    Request::CommitArrangement(CommitRequest {
        request_id: id.into(),
        expected_token: state.token.clone(),
        native_plan_tokens: vec![preview.plan_token.clone()],
        disabled: vec![],
        screen_shared: vec![],
        placements: state.snapshot.as_ref().unwrap().placements.clone(),
    })
}

#[test]
fn extension_viewer_can_move_only_its_live_virtual_screen_and_undo_in_session() {
    crate::test_watchdog::run(module_path!(), "extension owner and viewer", Some(6), async {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let displays = Displays::new();
        {
            let mut config = lock(&displays.state);
            config.displays[1].key = EXTENDED.into();
            config.canonicalize();
        }
        let owner = start(dirs[0].path(), displays.clone()).await;
        let viewer = start(dirs[1].path(), Displays::new()).await;
        let default = query(&viewer).await.active_profile_id.unwrap();
        common::pair(&owner, &viewer).await;
        common::profile_handoff(&[&owner, &viewer], &default).await;
        let key = screen(&owner);
        let original = query(&viewer).await;
        assert!(original.devices.iter().all(|d| d.editable_extension.is_none()));
        assert!(owner.projected_extension().is_none());
        let source_view = session(viewer.id(), WindowDirection::Source);
        let receiver_view = session(owner.id(), WindowDirection::Viewer);
        install_fixture(&owner, Some(source_view.clone()));
        install_fixture(&viewer, Some(receiver_view.clone()));
        assert_eq!(owner.projected_extension().as_deref(), Some(EXTENDED));
        assert!(viewer.projected_extension().is_none());
        let state = query(&viewer).await;
        assert_ne!(state.token, original.token);
        let local_state = query(&owner).await;
        for (editor, current) in [(&owner, &local_state), (&viewer, &state)] {
            let source = current.devices.iter().find(|d| d.device == key.device).unwrap();
            assert!(!source.can_edit_screens && !source.sync_system_arrangement);
            assert_eq!(source.editable_extension.as_ref(), Some(&key));
            let mut bad = key.clone();
            bad.display = "main".into();
            let denied: serde_json::Value = call(
                editor,
                Request::PreviewSystemArrangement(PreviewRequest {
                    sequence: "1".into(),
                    expected_token: current.token.clone(),
                    device: key.device,
                    moved_screen: bad,
                    desired_canvas_origin: Point::default(),
                }),
            )
            .await;
            assert_eq!(denied["error"]["code"], "setting_disabled");
        }
        let preview: PreviewReply = call(&viewer, move_request(&state, key.clone())).await;
        assert_eq!(displays.calls.load(Ordering::SeqCst), 0);
        let edited: OperationReply = call(&viewer, commit(&state, &preview, "extension-edit")).await;
        let operation = edited.state.operation.clone().unwrap();
        assert_eq!(operation.status, OperationStatus::Applied, "{operation:?}");
        assert_eq!(displays.calls.load(Ordering::SeqCst), 1);
        assert_eq!(operation.native_restore_devices, vec![key.device]);
        assert_eq!(
            operation.after.as_ref().unwrap().placements,
            operation.before.placements
        );
        let undo = |id: &str, token: String| {
            Request::ReplayArrangement(ReplayRequest {
                request_id: id.into(),
                expected_token: token,
                from: operation.after.clone().unwrap(),
                target: operation.before.clone(),
                native_restore_devices: operation.native_restore_devices.clone(),
                direction: Direction::Undo,
                original_kind: HistoryKind::Edit,
            })
        };
        let undone: OperationReply = call(&viewer, undo("extension-undo", edited.state.token)).await;
        assert_eq!(undone.state.operation.unwrap().status, OperationStatus::Applied);
        assert_eq!(displays.calls.load(Ordering::SeqCst), 2);
        let redone: OperationReply = call(
            &viewer,
            Request::ReplayArrangement(ReplayRequest {
                request_id: "extension-redo".into(),
                expected_token: undone.state.token,
                from: operation.before.clone(),
                target: operation.after.clone().unwrap(),
                native_restore_devices: operation.native_restore_devices.clone(),
                direction: Direction::Redo,
                original_kind: HistoryKind::Edit,
            }),
        )
        .await;
        assert_eq!(redone.state.operation.unwrap().status, OperationStatus::Applied);
        assert_eq!(displays.calls.load(Ordering::SeqCst), 3);
        let mut other_source = source_view;
        let mut other_viewer = receiver_view;
        other_source.id = "aa".repeat(16);
        other_viewer.id.clone_from(&other_source.id);
        install_fixture(&owner, Some(other_source));
        install_fixture(&viewer, Some(other_viewer));
        let replacement = query(&viewer).await;
        let refused: serde_json::Value = call(&viewer, undo("extension-stale", replacement.token)).await;
        assert_eq!(refused["error"]["code"], "native_changed");
        assert_eq!(displays.calls.load(Ordering::SeqCst), 3);
        owner.shutdown().await;
        viewer.shutdown().await;
    });
}

#[test]
fn extension_snaps_alone_and_saves_its_origin_with_general_system_sync_enabled() {
    crate::test_watchdog::run(module_path!(), "independent extension with sync", Some(7), async {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let displays = Displays::new();
        lock(&displays.state).displays[1].key = EXTENDED.into();
        let owner = start(dirs[0].path(), displays.clone()).await;
        let viewer = start(dirs[1].path(), Displays::new()).await;
        let default = query(&viewer).await.active_profile_id.unwrap();
        common::pair(&owner, &viewer).await;
        common::profile_handoff(&[&owner, &viewer], &default).await;
        let key = screen(&owner);
        enable(&owner, key.device, "sync-on").await;
        install_fixture(&owner, Some(session(viewer.id(), WindowDirection::Source)));
        let state = query(&owner).await;
        let mac = state.devices.iter().find(|d| d.device == key.device).unwrap();
        assert!(mac.can_edit_screens && mac.sync_system_arrangement);
        assert_eq!(mac.editable_extension.as_ref(), Some(&key));
        let before = state.snapshot.as_ref().unwrap();
        let placement = before.placements.iter().find(|p| p.device == key.device).unwrap();
        let Request::PreviewSystemArrangement(mut drag) = move_request(&state, key.clone()) else {
            unreachable!()
        };
        // Release in empty space, not exactly at an integer native edge.
        drag.desired_canvas_origin.x += (drag.desired_canvas_origin.x - placement.origin.x) * 0.25;
        drag.desired_canvas_origin.y += (drag.desired_canvas_origin.y - placement.origin.y) * 0.25;
        let preview: PreviewReply = call(&owner, Request::PreviewSystemArrangement(drag)).await;
        assert_eq!(preview.placements, before.placements);
        let moved = preview.native.screens.iter().find(|s| s.screen == key).unwrap();
        assert_ne!(moved.origin, Point::new(100., 0.));
        assert_eq!(moved.origin.x.abs() + moved.origin.y.abs(), 100.);
        assert_eq!(
            preview.native.screens.iter().find(|s| s.screen != key).unwrap().origin,
            Point::default()
        );
        let edit: OperationReply = call(&owner, commit(&state, &preview, "drop-near-edge")).await;
        let operation = edit.state.operation.unwrap();
        assert_eq!(operation.status, OperationStatus::Applied, "{operation:?}");
        assert_eq!(operation.after.unwrap().placements, before.placements);
        assert_eq!(displays.calls.load(Ordering::SeqCst), 1);
        install_fixture(&owner, None);
        assert_eq!(owner.saved_extension_origin(EXTENDED), Some(moved.origin));
        assert_eq!(owner.saved_extension_origin("main"), None);
        assert!(
            query(&owner)
                .await
                .devices
                .iter()
                .all(|d| d.editable_extension.is_none())
        );
        owner.shutdown().await;
        viewer.shutdown().await;
    });
}

#[test]
fn extension_disconnect_revokes_queued_move_without_touching_physical_screens() {
    crate::test_watchdog::run(module_path!(), "extension disconnect", Some(6), async {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let displays = Displays::new();
        {
            let mut config = lock(&displays.state);
            config.displays[1].bounds = Rect::new(-100., -32., 100., 100.);
            config.displays.push(NativeDisplay {
                key: EXTENDED.into(),
                bounds: Rect::new(100., 0., 1920., 1200.),
                primary: false,
                mirror_of: None,
                mode: "extension:1920:1200:0".into(),
            });
            config.canonicalize();
        }
        let original = lock(&displays.state).clone();
        let owner = start(dirs[0].path(), displays.clone()).await;
        let viewer = start(dirs[1].path(), Displays::new()).await;
        let default = query(&viewer).await.active_profile_id.unwrap();
        common::pair(&owner, &viewer).await;
        common::profile_handoff(&[&owner, &viewer], &default).await;
        let peer = viewer.id();
        let mut source = session(peer, WindowDirection::Source);
        source.geometry.rect.width = 1920.;
        source.geometry.rect.height = 1200.;
        source.geometry.width = 1920;
        source.geometry.height = 1200;
        source.source_window.rect = source.geometry.rect;
        install_fixture(&owner, Some(source));
        let state = query(&owner).await;
        let before = state.snapshot.as_ref().unwrap();
        let key = screen(&owner);
        let preview: PreviewReply = call(
            &owner,
            Request::PreviewSystemArrangement(PreviewRequest {
                expected_token: state.token.clone(),
                sequence: "1".into(),
                device: key.device,
                moved_screen: key.clone(),
                // Even far from an edge, the rest of the canvas must stay put.
                desired_canvas_origin: Point::new(-10., -10.),
            }),
        )
        .await;
        assert_eq!(preview.placements, before.placements);
        let live = before.native.iter().find(|n| n.device == key.device).unwrap();
        for physical in live.screens.iter().filter(|s| s.screen != key) {
            assert!(preview.native.screens.contains(physical));
        }
        assert!(!model::same_native(&preview.native, live));
        let queued = owner
            .make_arrangement_request("queued-before-disconnect", key.device, Some(&preview.native), &[])
            .unwrap();
        // The ready session fixture deliberately outlives the transport.
        viewer.shutdown().await;
        common::converge(&[&owner], "viewer link down", || {
            !owner.links().unwrap().links().ready(peer)
        })
        .await;
        let disconnected = query(&owner).await;
        assert!(disconnected.devices.iter().all(|d| d.editable_extension.is_none()));
        assert!(owner.projected_extension().is_none());
        let n = owner.clone();
        let reply = tokio::task::spawn_blocking(move || n.owner_arrangement(key.device, queued))
            .await
            .unwrap();
        assert_eq!(reply.outcome(), Ok(super::super::native::FAILED));
        assert_eq!(displays.calls.load(Ordering::SeqCst), 0);
        assert_eq!(*lock(&displays.state), original);
        owner.shutdown().await;
    });
}

#[test]
fn extension_owner_rechecks_peer_scope_and_revocation_before_native_io() {
    crate::test_watchdog::run(module_path!(), "extension request fences", Some(6), async {
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let displays = Displays::new();
        lock(&displays.state).displays[1].key = EXTENDED.into();
        let owner = start(dirs[0].path(), displays.clone()).await;
        let viewer = start(dirs[1].path(), Displays::new()).await;
        let default = query(&viewer).await.active_profile_id.unwrap();
        common::pair(&owner, &viewer).await;
        common::profile_handoff(&[&owner, &viewer], &default).await;
        let view = session(viewer.id(), WindowDirection::Source);
        install_fixture(&owner, Some(view.clone()));
        assert!(owner.active_extension(DeviceKey(DeviceId([39; 32]))).is_none());
        let state = query(&owner).await;
        let preview: PreviewReply = call(&owner, move_request(&state, screen(&owner))).await;
        for (id, pretending_viewer, revoked, patch) in [
            ("viewer-reusing-owner", true, false, false),
            ("stopped", false, true, false),
            ("smuggled-visibility", false, false, true),
            ("docked-after-preview", false, false, false),
            ("reconnecting", false, true, false),
            ("resuming", false, true, false),
        ] {
            let bits = if patch {
                vec![Disabled {
                    screen: ScreenKey {
                        device: owner.id().into(),
                        display: "main".into(),
                    },
                    disabled: true,
                }]
            } else {
                vec![]
            };
            let request = owner
                .make_arrangement_request(id, owner.id().into(), Some(&preview.native), &bits)
                .unwrap();
            let mut live = view.clone();
            if revoked {
                live.source_display_key = None;
            }
            if id == "docked-after-preview" {
                live.workspace = Some(oink_foundation::window_share::DisplayWorkspace {
                    visible: false,
                    docked_to: Some("windows-panel".into()),
                    ..Default::default()
                });
            }
            if matches!(id, "reconnecting" | "resuming") {
                live.state = if id == "reconnecting" {
                    WindowState::Reconnecting
                } else {
                    WindowState::Connecting
                };
                live.workspace = Some(oink_foundation::window_share::DisplayWorkspace {
                    transport_epoch: if id == "reconnecting" { 1 } else { 2 },
                    ..Default::default()
                });
            }
            install_fixture(&owner, Some(live));
            if matches!(id, "docked-after-preview" | "reconnecting" | "resuming") {
                let locked = query(&owner).await;
                assert!(locked.devices.iter().all(|d| d.editable_extension.is_none()));
                let rejected: serde_json::Value = call(&owner, move_request(&locked, screen(&owner))).await;
                assert_eq!(rejected["error"]["code"], "busy");
            }
            let n = owner.clone();
            let peer = if pretending_viewer { viewer.id() } else { owner.id() };
            let reply = tokio::task::spawn_blocking(move || n.owner_arrangement(peer.into(), request))
                .await
                .unwrap();
            assert_eq!(reply.outcome(), Ok(super::super::native::FAILED));
            assert_eq!(displays.calls.load(Ordering::SeqCst), 0);
        }
        install_fixture(&owner, Some(view));
        let ready = query(&owner).await;
        let preview: PreviewReply = call(&owner, move_request(&ready, screen(&owner))).await;
        let moved: OperationReply = call(&owner, commit(&ready, &preview, "local-extension")).await;
        assert_eq!(moved.state.operation.unwrap().status, OperationStatus::Applied);
        assert_eq!(displays.calls.load(Ordering::SeqCst), 1);
        owner.shutdown().await;
        viewer.shutdown().await;
    });
}
