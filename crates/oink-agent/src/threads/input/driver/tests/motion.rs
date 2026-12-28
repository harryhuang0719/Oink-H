use super::*;
use crate::api::EventFrequency;
use oink_foundation::input::{KeyCode, MouseButton, ScrollPhase, SourceKind};

fn motion(seq: u64, dx: f64, dy: f64) -> Message {
    Message::Input(InputMsg::Motion { seq, dx, dy })
}

fn heartbeat(driver: &Driver) -> Vec<Vec<u8>> {
    let (stream, _) = driver.pairs[&peer()].outbound.as_ref().unwrap();
    oink_network::link::testing::heartbeat_messages(stream)
}

#[test]
fn local_motion_reuses_heartbeat_but_still_detects_writer_loss() {
    use oink_foundation::input::InputEvent;
    let backend = Arc::new(oink_test_support::input::FakeInput::new());
    backend.set_touchpad_contacts(Some(5));
    let mut h = Harness::with_backend(backend);
    h.driver.command(InputCommand::LocalDisplays(vec![fixture_display()]));
    let (reader, _datagrams) = h.outbound(1);
    let (writer, _motion) = h.inbound(1);
    opening(&writer, &remote(), true);
    h.attach();
    h.driver.command(InputCommand::ReturnPointerHome);
    let mut event = CapturedEvent {
        physical: true,
        event: InputEvent::PointerDelta { dx: 1., dy: 0. },
        source: SourceKind::Mouse,
        time_us: 0,
        cursor: Some(fixture_display().bounds.center()),
    };
    h.driver.event(&event); // First activity can itself produce a reliable record.
    let initial = heartbeat(&h.driver);
    assert!(!initial.is_empty());
    let before = h.driver.heartbeat_refreshes;
    for i in 0..64 {
        event.event = if i % 2 == 0 {
            InputEvent::PointerDelta { dx: 1., dy: 0. }
        } else {
            InputEvent::RawPointerDelta { dx: 1., dy: 0. }
        };
        assert_eq!(h.driver.event(&event), Disposition::Pass);
    }
    // Allow for a periodic activity record without relying on wall-clock timing.
    assert!(h.driver.heartbeat_refreshes - before < 64);
    assert_eq!(heartbeat(&h.driver), initial);
    h.driver.refresh_heartbeat(peer());
    assert_eq!(heartbeat(&h.driver), initial, "full rebuild must be byte-identical");

    drop(reader);
    h.driver.event(&event);
    assert!(h.driver.pairs[&peer()].outbound.is_none());
}

#[test]
fn handoff_and_key_edges_publish_current_heartbeat_after_reliable_posts() {
    use oink_foundation::input::InputEvent;
    let mut h = Harness::new();
    h.driver.command(InputCommand::LocalDisplays(vec![fixture_display()]));
    let (_reader, _datagrams) = h.outbound(1);
    let (writer, _motion) = h.inbound(1);
    opening(&writer, &remote(), true);
    h.attach();
    h.driver.command(InputCommand::MovePointerTo(peer()));
    assert_eq!(h.driver.adapter.router().focus().holder, peer());
    let code = KeyCode::keyboard(4);
    for pressed in [true, false] {
        h.driver.event(&CapturedEvent {
            physical: true,
            event: InputEvent::Key { code, pressed },
            source: SourceKind::Keyboard,
            time_us: 0,
            cursor: None,
        });
        let current = heartbeat(&h.driver);
        assert!(current.iter().any(|frame| matches!(decode(frame),
            Ok(Message::Input(InputMsg::HeldSync { keys, .. })) if keys.contains(&code) == pressed)));
        h.driver.refresh_heartbeat(peer());
        assert_eq!(heartbeat(&h.driver), current);
    }
}

#[test]
fn first_crossing_motion_follows_the_old_tail_and_entry_without_the_old_budget_wait() {
    for (frequency, ms) in [
        (EventFrequency::Hz125, 8),
        (EventFrequency::Hz250, 4),
        (EventFrequency::Hz500, 2),
    ] {
        let (mut h, _, _writer) = target_cursor_fixture();
        let mut read = h._target_outbound.take().unwrap();
        drain(&mut read);
        let now = h.driver.now;
        let interval = Duration::from_millis(ms);
        h.driver.command(InputCommand::EventFrequency(frequency));
        for seq in 1..=4 {
            h.driver.send(peer(), motion(seq, 1., -2.));
        }
        assert_eq!(drain(&mut read), [motion(1, 1., -2.), motion(2, 1., -2.)]);
        h.driver.command(InputCommand::MovePointerTo(peer()));
        let messages = drain(&mut read);
        assert_eq!(messages[0], motion(4, 2., -4.));
        assert!(
            messages[1..]
                .iter()
                .any(|m| matches!(m, Message::Control(ControlMsg::FocusEnter { .. })))
        );

        // A capture 1 ms after that flush would ordinarily wait 7/3/1 ms.
        let first = now + Duration::from_millis(1);
        h.driver.now = first;
        assert_eq!(h.driver.budget.ready_at(first), now + interval);
        h.driver.input_time = Some(CaptureTime(1000));
        h.driver.send(peer(), motion(5, 3., 2.));
        h.driver.input_time = None;
        assert_eq!(drain(&mut read), [timed(motion(5, 3., 2.), Some(CaptureTime(1000)))]);
        h.driver.send(peer(), motion(6, 1., 2.));
        h.driver.now = first + interval - Duration::from_nanos(1);
        h.driver.send(peer(), motion(7, 3., 4.));
        assert!(drain(&mut read).is_empty());
        h.driver.poll(first + interval);
        assert_eq!(drain(&mut read), [motion(7, 4., 6.)]);
        assert!(h.driver.motion.is_none());
    }
}

#[test]
fn entry_repair_cannot_grant_another_move_and_fast_round_trips_share_one_advance() {
    let (mut h, _, _writer) = target_cursor_fixture();
    let mut read = h._target_outbound.take().unwrap();
    drain(&mut read);
    h.driver.command(InputCommand::MovePointerTo(peer()));
    let entry = drain(&mut read)
        .into_iter()
        .find(|m| matches!(m, Message::Control(ControlMsg::FocusEnter { .. })))
        .unwrap();
    // The initial entry has normal credit; replaying it cannot turn on the
    // advance once that credit has been used up.
    h.driver.send(peer(), motion(1, 2., 0.));
    h.driver.send(peer(), motion(2, 2., 0.));
    h.driver.send(peer(), entry.clone());
    h.driver.send(peer(), motion(3, 2., 0.));
    assert_eq!(drain(&mut read), [motion(1, 2., 0.), motion(2, 2., 0.), entry]);
    h.driver.command(InputCommand::ReturnPointerHome);
    h.driver.command(InputCommand::MovePointerTo(peer()));
    drain(&mut read);
    h.driver.send(peer(), motion(4, 2., 0.));
    assert_eq!(drain(&mut read), [motion(4, 2., 0.)]);
    h.driver.command(InputCommand::ReturnPointerHome);
    h.driver.command(InputCommand::MovePointerTo(peer()));
    drain(&mut read);
    h.driver.send(peer(), motion(5, 2., 0.));
    assert!(drain(&mut read).is_empty());
    assert_eq!(
        h.driver.motion.as_ref().unwrap().crossing.unwrap().0,
        TimingToken {
            epoch: h.driver.adapter.router().focus().epoch,
            sequence: 5
        }
    );
    h.driver.poll(h.driver.now + Duration::from_millis(8));
    assert_eq!(drain(&mut read), [motion(5, 2., 0.)]);
}

#[test]
fn losing_the_input_pair_retires_a_paced_tail_even_if_the_writer_survives() {
    let (mut h, _, _writer) = target_cursor_fixture();
    let mut read = h._target_outbound.take().unwrap();
    h.driver.command(InputCommand::MovePointerTo(peer()));
    for seq in 1..=3 {
        h.driver.send(peer(), motion(seq, 2., 0.));
    }
    assert!(h.driver.motion.is_some());
    drain(&mut read);
    let stream = h.driver.pairs[&peer()].inbound.as_ref().unwrap().0.id();
    h.driver.command(InputCommand::InboundGone { peer: peer(), stream });
    assert!(!h.driver.adapter.attached(peer()));
    assert!(h.driver.pairs[&peer()].outbound.is_some());
    h.driver.poll(h.driver.now + Duration::from_millis(8));
    assert!(!drain(&mut read).iter().any(|m| cursor::pointer_motion(m, false)));
}

#[test]
fn default_budget_coalesces_distance_and_flushes_the_last_move_at_eight_ms() {
    let mut h = Harness::new();
    let (mut read, _datagrams) = h.outbound(1);
    drain(&mut read); // Opening records are not motion.
    let now = h.driver.now;
    assert_eq!(h.driver.budget.frequency(), EventFrequency::Hz125);
    for seq in 0..2 {
        h.driver.send(peer(), motion(seq, 1., -2.));
    }
    assert_eq!(drain(&mut read), vec![motion(0, 1., -2.), motion(1, 1., -2.)]);
    h.driver.now = now + Duration::from_millis(1);
    h.driver.send(peer(), motion(2, 3., -4.));
    h.driver.now = now + Duration::from_millis(7);
    h.driver.send(peer(), motion(3, -1., 1.));
    assert!(drain(&mut read).is_empty());
    assert_eq!(h.driver.input_deadline(), Some(now + Duration::from_millis(8)));
    h.driver.poll(now + Duration::from_millis(8));
    assert_eq!(drain(&mut read), vec![motion(3, 2., -3.)]);
    assert!(h.driver.motion.is_none());
}

#[test]
fn pending_motion_precedes_buttons_keys_scroll_and_focus_handoff_without_waiting() {
    let barriers = [
        Message::Input(InputMsg::Button {
            button: MouseButton::Left,
            pressed: true,
        }),
        Message::Input(InputMsg::Button {
            button: MouseButton::Left,
            pressed: false,
        }),
        Message::Input(InputMsg::Key {
            code: KeyCode::keyboard(4),
            pressed: false,
        }),
        Message::Input(InputMsg::Key {
            code: KeyCode::keyboard(4),
            pressed: true,
        }),
        Message::Input(InputMsg::Scroll {
            source: SourceKind::Mouse,
            dx: 0.,
            dy: 1.,
            unit: oink_routing::input::ScrollAmount::Lines,
            phase: ScrollPhase::None,
            wheel_steps: None,
            inverted: None,
        }),
        Message::Control(ControlMsg::FocusEnter {
            epoch: 2,
            display: "remote".into(),
            pos: oink_foundation::Point::new(0., 0.),
            scope: Some(oink_routing::control::FocusScope {
                members: vec![(DeviceId([1; 32]), [1; 16]), (peer(), [2; 16])],
            }),
            pointer_source: None,
        }),
        Message::Control(ControlMsg::MovePointerEnter {
            epoch: 2,
            display: "remote".into(),
            pos: oink_foundation::Point::new(0., 0.),
            scope: Some(oink_routing::control::FocusScope {
                members: vec![(DeviceId([1; 32]), [1; 16]), (peer(), [2; 16])],
            }),
            pointer_source: None,
        }),
    ];
    for barrier in barriers {
        let mut h = Harness::new();
        let (mut read, _datagrams) = h.outbound(1);
        drain(&mut read);
        for seq in 0..4 {
            h.driver.send(peer(), motion(seq, 1., -2.));
        }
        assert_eq!(drain(&mut read).len(), 2);
        assert!(h.driver.motion.is_some());
        h.driver.send(peer(), barrier.clone());
        assert_eq!(drain(&mut read), vec![motion(3, 2., -4.), barrier]);
        assert!(h.driver.motion.is_none());
    }
}

#[test]
fn explicit_unlimited_sends_every_move_and_switching_flushes_the_old_tail() {
    let mut h = Harness::new();
    let (mut read, _datagrams) = h.outbound(1);
    drain(&mut read);
    for seq in 0..4 {
        h.driver.send(peer(), motion(seq, 1., 2.));
    }
    assert_eq!(drain(&mut read).len(), 2);
    h.driver
        .command(InputCommand::EventFrequency(EventFrequency::Unlimited));
    assert_eq!(drain(&mut read), vec![motion(3, 2., 4.)]);
    let expected: Vec<_> = (4..24).map(|seq| motion(seq, 1., 2.)).collect();
    for message in &expected {
        h.driver.send(peer(), message.clone());
    }
    assert_eq!(drain(&mut read), expected);
    assert!(h.driver.motion.is_none());
    assert!(h.driver.input_deadline().is_none());
}

#[test]
fn contact_frames_are_reliable_and_unpaced_at_both_motion_settings() {
    for frequency in [EventFrequency::Hz125, EventFrequency::Unlimited] {
        let mut h = Harness::new();
        let (mut read, _) = h.outbound(1);
        drain(&mut read);
        h.driver.budget.reset(frequency, h.driver.now);
        let messages: Vec<_> = (0..80)
            .map(|time_us| {
                use oink_foundation::contacts as c;
                let mut frame = c::Frame {
                    device: 1,
                    time_us,
                    surface: c::Surface {
                        width: 6000,
                        height: 4000,
                    },
                    phase: if time_us == 0 { c::Phase::Begin } else { c::Phase::Move },
                    len: 1,
                    ..Default::default()
                };
                frame.changes[0] = c::Change {
                    contact: c::Contact {
                        id: 1,
                        x: 1000 + time_us as i32,
                        y: 2000,
                    },
                    phase: frame.phase,
                };
                Message::Input(InputMsg::TouchpadContacts(frame))
            })
            .collect();
        for msg in &messages {
            h.driver.send(peer(), msg.clone());
        }
        assert_eq!(drain(&mut read), messages);
        assert!(h.driver.motion.is_none());
    }
}
