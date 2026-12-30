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
        explicit_ack: true,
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
    let id = s.view.id.clone();
    s.recovery
        .hold
        .as_mut()
        .unwrap()
        .exchange(current, restored, &id, 2, |a| matches!(a, Action::Rejoin { .. }));
    assert!(!s.eligible_offer(current, 2, offer, restored));
    s.recovery
        .hold
        .as_mut()
        .unwrap()
        .join
        .receive(LinkId(7), Signal::Rejoin);
    assert!(!s.eligible_offer(current, 2, offer, restored));
    let hold = s.recovery.hold.as_mut().unwrap();
    hold.join.receive(current, Signal::Rejoin);
    // Receiving the challenge alone does not make an offer admissible.
    hold.exchange(current, restored, &id, 2, |_| false);
    assert!(!s.eligible_offer(current, 2, offer, restored));
    s.recovery
        .hold
        .as_mut()
        .unwrap()
        .exchange(current, restored + Duration::from_millis(360), &id, 2, |a| {
            matches!(a, Action::RejoinAck { .. })
        });
    let restored = restored + Duration::from_millis(360);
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
    let expires = at + Duration::from_secs(30);
    assert!(s.eligible_offer(current, 2, offer, at + Duration::from_millis(15_960)));
    assert!(s.eligible_offer(current, 2, offer, at + Duration::from_millis(21_771)));
    assert!(s.eligible_offer(current, 2, offer, expires - Duration::from_millis(1)));
    assert!(!s.eligible_offer(current, 2, offer, expires));
    assert!(s.recovery.confirm_source());
    assert!(!s.recovery.confirm_source());
    s.view.state = WindowState::Connecting;
    assert!(!s.eligible_offer(current, 2, offer, restored));
    s.suspend(LOCAL, at + Duration::from_secs(16)).unwrap();
    assert_eq!(s.epoch(), 3);
    assert_eq!(s.recovery.deadline(), Some(expires));
    assert!(!s.eligible_offer(current, 3, offer, at + Duration::from_millis(16_010)));
    assert!(s.suspend(LOCAL, expires).is_none());
}

#[test]
fn queue_success_is_not_receipt_and_old_authentication_cannot_confirm_a_new_link() {
    let at = Deadline::now();
    let link = LinkId(9);
    let id = "a".repeat(32);
    let mut source = Hold::new(at + GRACE, WindowDirection::Source, true);
    let mut viewer = Hold::new(at + GRACE, WindowDirection::Viewer, true);
    source.join.receive(link, Signal::Ack);
    source.exchange(link, at, &id, 2, |a| matches!(a, Action::Rejoin { .. }));
    source.join.receive(link, Signal::Rejoin);
    source.join.receive(LinkId(7), Signal::Ack);
    assert!(!source.agreed(link, at));
    source.exchange(link, at + Duration::from_millis(50), &id, 2, |_| {
        panic!("busy tick retried a queued challenge")
    });
    let retry = source.wake();
    assert!(retry > at && retry < at + Duration::from_secs(1));
    source.exchange(link, retry, &id, 2, |a| {
        assert!(matches!(a, Action::Rejoin { epoch: 2, .. }));
        viewer.join.receive(link, Signal::Rejoin);
        true
    });
    // One response was queued, then missed by the remote owner. The next
    // receipt must be sufficient without creating a fresh desktop or lease.
    viewer.exchange(link, retry, &id, 2, |_| true);
    assert!(!source.agreed(link, retry));
    let ack_time = viewer.wake();
    viewer.exchange(link, ack_time, &id, 2, |a| {
        assert!(matches!(a, Action::RejoinAck { epoch: 2, .. }));
        source.join.receive(link, Signal::Ack);
        true
    });
    assert!(source.agreed(link, ack_time) && viewer.agreed(link, ack_time));
    source.begin_negotiation(link, Progress::Capture);
    assert_eq!(source.wake(), at + GRACE);
    source.exchange(link, ack_time + Duration::from_secs(1), &id, 2, |_| {
        panic!("no replay during negotiation")
    });
    assert!(!source.agreed(LinkId(10), ack_time));
    viewer.exchange(link, at + GRACE, &id, 2, |_| {
        panic!("an expired viewer must stay silent")
    });
    assert!(!viewer.agreed(link, at + GRACE));
}

#[test]
fn a_late_peer_wakes_backoff_once_and_a_fresh_link_needs_its_own_receipt() {
    let start = Deadline::now();
    let link = LinkId(12);
    let id = &fixture().0.id;
    let mut source = Hold::new(start + GRACE, WindowDirection::Source, true);
    let mut now = start;
    for attempt in 0..6 {
        source.exchange(link, now, id, 2, |a| {
            assert!(matches!(a, Action::Rejoin { epoch: 2, .. }));
            true
        });
        let next = source.wake();
        let delay = next.duration_since(now);
        if attempt == 0 {
            assert!(delay <= Duration::from_millis(100), "repair a lost challenge promptly");
        }
        if attempt >= 3 {
            assert!(delay >= Duration::from_millis(500), "bound unattended retries");
        }
        source.join.reset_lane();
        source.exchange(link, next - Duration::from_millis(1), id, 2, |_| panic!("early retry"));
        now = next;
    }
    let opened = now - Duration::from_millis(450);
    source.join.receive(link, Signal::Rejoin);
    source.exchange(link, opened, id, 2, |_| true);
    assert!(source.wake() < now);
    assert!(!source.agreed(link, opened));
    for _ in 0..8 {
        source.join.receive(link, Signal::Rejoin);
        source.exchange(link, opened, id, 2, |_| panic!("duplicate notice flooded W0"));
    }
    let fresh = LinkId(13);
    source.exchange(fresh, opened, id, 2, |a| matches!(a, Action::Rejoin { .. }));
    source.join.receive(link, Signal::Ack);
    assert!(!source.agreed(fresh, opened));
    source.join.receive(fresh, Signal::Ack);
    assert!(source.agreed(fresh, opened));
    assert!(!source.agreed(link, opened));
}

#[test]
fn a_lost_ack_lane_and_repeated_media_flaps_cannot_extend_the_original_hold() {
    let at = Deadline::now();
    let expires = at + Duration::from_secs(30);
    let mut viewer = active(WindowDirection::Viewer);
    let id = viewer.view.id.clone();
    for (index, elapsed) in [0, 1_550, 1_980, 15_960, 21_771, 29_999].into_iter().enumerate() {
        let now = at + Duration::from_millis(elapsed);
        viewer.suspend(LOCAL, now).unwrap();
        let epoch = viewer.epoch();
        let link = LinkId(index as u64 + 20);
        let hold = viewer.recovery.hold.as_mut().unwrap();
        assert_eq!(hold.expires, expires);
        assert!(!hold.requires_new_epoch(WindowDirection::Viewer));
        hold.join.receive(link, Signal::Rejoin);
        hold.exchange(link, now, &id, epoch, |a| matches!(a, Action::RejoinAck { .. }));
        assert!(
            hold.requires_new_epoch(WindowDirection::Viewer),
            "source may have accepted the receipt"
        );
        assert!(hold.agreed(link, now));
        assert!(!hold.source_confirmed);
        if index > 0 {
            hold.begin_negotiation(link, Progress::Answer);
            viewer.view.state = WindowState::Connecting;
        }
        assert!(hold.wake() <= expires);
        assert!(!hold.agreed(link, expires));
    }
    assert!(viewer.suspend(LOCAL, expires).is_none());
    assert!(viewer.suspend(LOCAL, expires + Duration::from_secs(1)).is_none());
}

#[test]
fn both_owners_wait_for_this_answers_visibility_and_visible_picture() {
    for direction in [WindowDirection::Source, WindowDirection::Viewer] {
        let mut session = active(direction);
        session.view.workspace.as_mut().unwrap().visible = false;
        session.viewer_reported = true;
        session.suspend(LOCAL, Deadline::now()).unwrap();
        session.view.state = WindowState::Ready;
        assert!(!session.recovery_ready(), "old minimized state is not confirmation");
        match direction {
            WindowDirection::Source => session.viewer_reported = true,
            WindowDirection::Viewer => assert!(session.recovery.confirm_source()),
        }
        assert!(session.recovery_ready(), "a confirmed hidden desktop sends no frames");
        session.view.workspace.as_mut().unwrap().visible = true;
        assert!(!session.recovery_ready());
        session.view.geometry.rtp_timestamp = Some(0);
        assert!(session.recovery_ready());
        session.suspend(LOCAL, Deadline::now()).unwrap();
        assert!(!session.recovery_ready());
    }
}

#[test]
fn an_offline_stop_answers_only_its_original_peers_rejoin_without_a_close_loop() {
    let (view, _) = fixture();
    let peer = view.peer;
    let retired = VecDeque::from([(peer, view.id.clone())]);
    let probe = Action::Rejoin {
        id: view.id.clone(),
        epoch: 2,
    };
    assert!(retired_close(&retired, LOCAL, probe.clone()).is_none());
    assert!(
        retired_close(
            &retired,
            peer,
            Action::Rejoin {
                id: "b".repeat(32),
                epoch: 2
            }
        )
        .is_none()
    );
    let close = retired_close(&retired, peer, probe).unwrap();
    assert_eq!(
        close,
        Action::Close {
            id: view.id.clone(),
            reason: None
        }
    );
    assert!(retired_close(&retired, peer, close).is_none());
    assert!(matches!(
        retired_close(&retired, peer, Action::RejoinAck { id: view.id, epoch: 2 }),
        Some(Action::Close { .. })
    ));
}

#[test]
fn queued_viewer_input_does_not_cross_retirement_or_a_new_picture() {
    let mut viewer = active(WindowDirection::Viewer);
    let (_, mut input) = fixture();
    let peer = viewer.view.peer;
    let mut snapshot = Snapshot::default();
    snapshot.publish(&viewer.view, true);
    assert!(snapshot.viewer_can_post(peer, &input));
    viewer.suspend(LOCAL, Deadline::now()).unwrap();
    snapshot.publish(&viewer.view, true);
    assert!(!snapshot.viewer_can_post(peer, &input));
    viewer.view.state = WindowState::Ready;
    viewer.view.geometry.revision += 1;
    viewer.view.geometry.rtp_timestamp = Some(23);
    snapshot.publish(&viewer.view, true);
    assert!(!snapshot.viewer_can_post(peer, &input));
    input.geometry_revision = viewer.view.geometry.revision;
    assert!(snapshot.viewer_can_post(peer, &input));
    assert!(snapshot.stop(&viewer.view.id).unwrap());
    assert!(!snapshot.viewer_can_post(peer, &input));
}

#[test]
fn legacy_peers_rejoin_without_exposing_unnegotiated_control_records() {
    let at = Deadline::now();
    let id = "b".repeat(32);
    for role in [WindowDirection::Source, WindowDirection::Viewer] {
        let mut hold = Hold::new(at + GRACE, role, false);
        hold.join.receive(LinkId(8), Signal::Rejoin);
        hold.exchange(LinkId(8), at, &id, 2, |a| matches!(a, Action::Rejoin { .. }));
        assert!(hold.agreed(LinkId(8), at));
        hold.join.reset_lane();
        hold.exchange(LinkId(9), at, &id, 2, |a| matches!(a, Action::Rejoin { .. }));
        hold.join.receive(LinkId(9), Signal::Ack);
        assert!(!hold.agreed(LinkId(9), at));
        hold.join.receive(LinkId(9), Signal::Rejoin);
        assert!(hold.agreed(LinkId(9), at));
    }
}

#[test]
fn a_replacement_cannot_enable_layout_edits_before_the_first_fresh_picture() {
    let mut s = active(WindowDirection::Source);
    s.view.workspace.as_mut().unwrap().docked_to = None;
    s.suspend(LOCAL, Deadline::now()).unwrap();
    s.view.state = WindowState::Ready;
    let mut snapshot = Snapshot::default();
    assert!(snapshot.publish(&s.view, false).source_display_key.is_none());
    assert!(snapshot.docked());
    s.view.geometry.rtp_timestamp = Some(354);
    assert_eq!(
        snapshot.publish(&s.view, false).source_display_key.as_deref(),
        Some(DISPLAY_KEY)
    );
    assert!(!snapshot.docked());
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
