use super::*;
use crate::window_share::tests::{DISPLAY_KEY, fixture};
use oink_network::link::LinkLost;

const LOCAL: DeviceId = DeviceId([1; 32]);

fn active(direction: WindowDirection) -> Session {
    let (mut view, input) = fixture();
    view.direction = direction;
    view.source_display_key = Some(DISPLAY_KEY.into());
    view.workspace = Some(DisplayWorkspace {
        enhanced: true,
        transport_epoch: 1,
        docked_to: Some("panel".into()),
        ..Default::default()
    });
    let mut s = Session::new(view, true);
    s.recovery.binding = Some(Binding {
        identity: Identity {
            group: GroupId([2; 16]),
            roster: [3; 32],
            boot: input.origin,
        },
        link: LinkId(7),
    });
    s.input_active = true;
    s.last_input = input.sequence;
    s
}

#[test]
fn both_ends_keep_one_panel_and_release_input_without_exposing_an_edit_grant() {
    for direction in [WindowDirection::Source, WindowDirection::Viewer] {
        let mut s = active(direction);
        let before = s.view.clone();
        let mut snapshot = Snapshot::default();
        snapshot.publish(&s.view, true);
        let InputCommand::WindowShareHold {
            session_id,
            source,
            source_display,
            viewer,
            revision,
            peer_boot,
        } = s.suspend(LOCAL, Deadline::now()).unwrap()
        else {
            panic!("retained route missing")
        };
        assert_eq!(
            (session_id, source_display, revision),
            (before.id.clone(), DISPLAY_KEY.into(), before.geometry.revision)
        );
        assert_eq!(peer_boot.device_id, before.peer);
        assert_eq!(
            (source, viewer),
            if direction == WindowDirection::Source {
                (LOCAL, before.peer)
            } else {
                (before.peer, LOCAL)
            }
        );
        assert!(!s.input_active);
        assert_eq!(s.view.source_window, before.source_window);
        assert_eq!(s.view.geometry.rect, before.geometry.rect);
        assert!(s.view.geometry.rtp_timestamp.is_none());
        assert!(s.view.offer_sdp.is_none());
        assert_eq!(s.view.source_display_key, before.source_display_key);
        let visible = snapshot.publish(&s.view, true);
        assert_eq!(visible.state, WindowState::Reconnecting);
        assert!(visible.source_display_key.is_none());
        let workspace = visible.workspace.unwrap();
        assert_eq!(workspace.docked_to, Some("panel".into()));
        assert_eq!(workspace.transport_epoch, 2);
        assert!(snapshot.docked());
        assert!(!snapshot.transport_current(&s.view.id, 1));
        assert!(snapshot.transport_current(&s.view.id, 2));
        assert!(!s.accepts_workspace(&s.view.id, false));
        let (_, input) = fixture();
        assert!(
            s.viewer_input(LOCAL, before.peer, input, Instant::now())
                .iter()
                .all(Option::is_none)
        );
    }
}

#[test]
fn a_1280_ms_outage_requires_both_receipts_on_one_new_link_and_a_fresh_geometry() {
    let mut s = active(WindowDirection::Viewer);
    let at = Deadline::now();
    s.suspend(LOCAL, at).unwrap();
    let current = LinkId(9);
    let restored = at + Duration::from_millis(1280);
    let offer = WindowGeometry {
        revision: 3,
        ..s.view.geometry
    };
    s.recovery.hold.as_mut().unwrap().announced = Some(current);
    assert!(!s.eligible_offer(current, 2, offer, restored));
    s.recovery.hold.as_mut().unwrap().accepted = Some(LinkId(7));
    assert!(!s.eligible_offer(current, 2, offer, restored));
    s.recovery.hold.as_mut().unwrap().accepted = Some(current);
    assert!(s.eligible_offer(current, 2, offer, restored));
    assert!(!s.eligible_offer(current, 1, offer, restored));
    assert!(!s.eligible_offer(current, 2, s.view.geometry, restored));
    assert!(!s.eligible_offer(
        current,
        2,
        WindowGeometry {
            rtp_timestamp: Some(123),
            ..offer
        },
        restored
    ));
    assert!(!s.eligible_offer(current, 2, offer, at + Duration::from_secs(8)));
    assert!(s.recovery.confirm_source());
    assert!(!s.recovery.confirm_source());
    s.view.state = WindowState::Connecting;
    assert!(!s.eligible_offer(current, 2, offer, restored));
    s.suspend(LOCAL, at + Duration::from_secs(7)).unwrap();
    assert_eq!(s.epoch(), 3);
    assert_eq!(s.recovery.deadline(), Some(at + Duration::from_secs(8)));
    assert!(!s.eligible_offer(current, 3, offer, at + Duration::from_millis(7010)));
    assert!(s.suspend(LOCAL, at + Duration::from_secs(8)).is_none());
}

#[test]
fn legacy_initial_negotiation_and_unverified_screens_never_enter_a_hold() {
    let mut s = active(WindowDirection::Source);
    s.view.state = WindowState::Connecting;
    assert!(s.suspend(LOCAL, Deadline::now()).is_none());
    s.view.state = WindowState::Ready;
    s.view.workspace.as_mut().unwrap().transport_epoch = 0;
    assert!(s.suspend(LOCAL, Deadline::now()).is_none());
    s.view.workspace.as_mut().unwrap().transport_epoch = u32::MAX;
    assert!(s.suspend(LOCAL, Deadline::now()).is_none());
    s.view.workspace.as_mut().unwrap().transport_epoch = 1;
    s.view.source_display_key = None;
    assert!(s.suspend(LOCAL, Deadline::now()).is_none());
    s.view.source_display_key = Some(DISPLAY_KEY.into());
    s.recovery.binding = None;
    assert!(s.suspend(LOCAL, Deadline::now()).is_none());
    assert!(recoverable_link_loss(LinkLost::ConnectionLost));
    assert!(recoverable_link_loss(LinkLost::HeartbeatTimeout));
    for reason in [LinkLost::Stopped, LinkLost::RelayLost, LinkLost::PeerRestarted] {
        assert!(!recoverable_link_loss(reason));
    }
    assert!(media::transient("window video send timed out"));
    assert!(!media::transient(screen::NOT_DEDICATED));
    assert!(!media::transient("screen_recording_permission_required"));
}

#[test]
fn an_old_capture_cannot_revoke_its_successor_and_a_live_stop_or_revocation_is_final() {
    for direction in [WindowDirection::Source, WindowDirection::Viewer] {
        let mut s = active(direction);
        s.view.workspace.as_mut().unwrap().docked_to = None;
        let mut snapshot = Snapshot::default();
        let id = s.view.id.clone();
        snapshot.publish(&s.view, true);
        snapshot.capture_fault(&id, 1, true);
        assert!(snapshot.input_blocked(&id));
        assert!(snapshot.outgoing_key(&s.view, true).is_none());
        s.suspend(LOCAL, Deadline::now()).unwrap();
        snapshot.publish(&s.view, true);
        assert!(snapshot.docked(), "an undocked display still reserves its own slot");
        snapshot.capture_fault(&id, 1, false);
        assert!(snapshot.transport_current(&id, 2));
        assert!(!snapshot.viewer_at(&id, 1));
        if direction == WindowDirection::Viewer {
            assert!(snapshot.viewer_at(&id, 2));
            assert!(snapshot.stop(&id).unwrap());
        } else {
            assert!(!snapshot.viewer_at(&id, 2));
            assert_eq!(snapshot.revoke_request(s.view.peer).as_deref(), Some(id.as_str()));
        }
        s.view.state = WindowState::Ready;
        let late = snapshot.publish(&s.view, true);
        assert!(late.workspace.is_none() && late.source_display_key.is_none());
        assert!(!snapshot.transport_current(&id, 2));
    }
}
