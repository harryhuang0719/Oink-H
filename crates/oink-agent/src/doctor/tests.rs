use super::*;
use oink_foundation::{
    session::{Boot, BootPair, PathId},
    window_share::{
        CaptureSample, DeliverySample, DisplayPace, EncoderSample, InputLatency, ViewerSample, WindowDirection,
    },
};
use oink_network::link::LinkId;

const SCOPE: Scope = Scope {
    roster: [2; 32],
    pause_revision: 3,
};

fn link() -> LinkEntry {
    let local = Boot {
        device_id: DeviceId([1; 32]),
        nonce: [1; 16],
    };
    let peer_boot = Boot {
        device_id: DeviceId([2; 32]),
        nonce: [2; 16],
    };
    LinkEntry {
        link: LinkId(1),
        peer: peer_boot.device_id,
        peer_boot,
        path_id: PathId {
            boot_pair: BootPair::new(local, peer_boot).unwrap(),
            coordinator_counter: 1,
        },
        route_revision: 1,
        agreement: Default::default(),
        peer_formats: None,
        peer_audio: None,
        state: LinkState::Ready,
        path: LinkPath::Direct,
        remote_address: None,
        rtt: None,
        rtt_measured_at: None,
        sent_packets: 10_000,
        lost_packets: 500,
        udp_bytes_sent: 0,
        udp_datagrams_sent: 0,
        udp_bytes_received: 0,
        low_available: true,
        low_failure: None,
    }
}

fn sec(start: Instant, offset: u64) -> Instant {
    start + Duration::from_secs(offset)
}

fn metric(row: &Finding, kind: MetricKind, stat: Statistic) -> Option<f64> {
    row.metrics
        .iter()
        .find(|m| m.kind == kind && m.statistic == stat)
        .map(|m| m.value)
}

fn row(rows: &[Finding], stage: Stage) -> &Finding {
    rows.iter().find(|r| r.stage == stage).unwrap()
}

#[test]
fn repeated_heartbeat_does_not_create_jitter_or_claim_a_healthy_link() {
    let start = Instant::now();
    let mut l = link();
    let mut h = network::History::default();
    h.expire(SCOPE, false, start);
    assert_eq!(h.report(SCOPE, 1, Some(&l), start).status, Unknown);
    l.rtt = Some(Duration::from_millis(12));
    l.rtt_measured_at = Some(start);
    for i in 0..3 {
        h.record(1, &l, sec(start, i));
    }
    let sparse = h.report(SCOPE, 1, Some(&l), sec(start, 2));
    assert_eq!(
        (sparse.samples, sparse.status, sparse.age_ms),
        (1, Status::Insufficient, Some(2000))
    );
    assert_eq!(metric(&sparse, MetricKind::Jitter, Statistic::Max), None);
    assert_eq!(metric(&sparse, MetricKind::Loss, Statistic::Total), None);
    assert_eq!(h.report(SCOPE, 1, Some(&l), sec(start, 3)).status, Status::Stale);
    assert!(h.report(SCOPE, 1, Some(&l), sec(start, 30)).metrics.is_empty());
    // A current Pong after sleep is a single observation, not a jump.
    l.rtt_measured_at = Some(sec(start, 8));
    l.rtt = Some(Duration::from_millis(68));
    let after = h.report(SCOPE, 1, Some(&l), sec(start, 8));
    assert_eq!(after.status, Status::Insufficient);
    assert_eq!(metric(&after, MetricKind::Jitter, Statistic::Max), None);
}

#[test]
fn jitter_loss_and_reconnect_are_scoped_to_the_actual_path() {
    let start = Instant::now();
    let mut l = link();
    let mut h = network::History::default();
    h.expire(SCOPE, false, start);
    for (i, ms) in [8, 85, 10].into_iter().enumerate() {
        let at = sec(start, i as u64);
        l.rtt_measured_at = Some(at);
        l.rtt = Some(Duration::from_millis(ms));
        l.sent_packets += 100;
        l.lost_packets += 3;
        h.record(1, &l, at);
    }
    let now = sec(start, 2);
    let result = h.report(SCOPE, 1, Some(&l), now);
    assert_eq!((result.status, result.samples), (Status::Warning, 3));
    assert!(result.reasons.contains(&Reason::Jitter) && result.reasons.contains(&Reason::HighRtt));
    assert!(result.reasons.contains(&Reason::Loss));
    assert_eq!(metric(&result, MetricKind::Jitter, Statistic::Max), Some(77.0));
    assert_eq!(metric(&result, MetricKind::Rtt, Statistic::Latest), Some(10.0));
    assert_eq!(metric(&result, MetricKind::Loss, Statistic::Total), Some(3.0));
    assert_eq!(h.report(SCOPE, 1, None, now).status, Status::Stale);
    l.route_revision += 1;
    l.sent_packets = 0;
    l.lost_packets = 0;
    let migrated = h.report(SCOPE, 1, Some(&l), now);
    assert!(migrated.reasons.is_empty());
    assert_eq!(metric(&migrated, MetricKind::Loss, Statistic::Total), None);
    l.link = LinkId(2);
    let reconnected = h.report(SCOPE, 1, Some(&l), now);
    assert_eq!(reconnected.reasons, vec![Reason::Reconnect]);
    assert_eq!(
        metric(&reconnected, MetricKind::Reconnects, Statistic::Total),
        Some(1.0)
    );
    // Rebooted process or a former occupant of the same slot is not this link.
    l.peer_boot.nonce = [9; 16];
    assert_eq!(h.report(SCOPE, 1, Some(&l), now).samples, 1);
    assert!(h.report(SCOPE, 1, Some(&l), now).reasons.is_empty());
    assert!(
        h.report(
            Scope {
                roster: [4; 32],
                ..SCOPE
            },
            1,
            None,
            now
        )
        .metrics
        .is_empty()
    );
    h.expire(SCOPE, true, now);
    assert!(h.report(SCOPE, 1, None, now).metrics.is_empty());
}

#[test]
fn relay_counters_are_not_the_selected_devices_end_to_end_loss() {
    let start = Instant::now();
    let mut l = link();
    l.path = LinkPath::Relayed { via: DeviceId([3; 32]) };
    let mut h = network::History::default();
    h.expire(SCOPE, false, start);
    for i in 0..3 {
        let now = sec(start, i);
        l.rtt = Some(Duration::from_millis(4));
        l.rtt_measured_at = Some(now);
        l.sent_packets += 100;
        l.lost_packets += 20;
        h.record(1, &l, now);
    }
    let result = h.report(SCOPE, 1, Some(&l), sec(start, 2));
    assert_eq!(result.status, Status::Ok);
    assert_eq!(metric(&result, MetricKind::Loss, Statistic::Total), None);
}

fn active(opened: Instant, at: Instant) -> Observation {
    Observation {
        opened,
        epoch: 1,
        revision: 1,
        encoder: Some((
            at,
            EncoderSample {
                revision: 1,
                target_fps: 60,
                sent_fps_x10: 300,
                encode_us: Some(30_000),
                capture: Some(CaptureSample {
                    fresh_fps_x10: 500,
                    submitted_fps_x10: 500,
                    panel_hz: Some(60),
                    interval_us: Some(20_000),
                    intervals: 50,
                    gaps_over_25ms: 6,
                    callback_us: Some(28_000),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
        viewer: Some((
            at,
            ViewerSample {
                revision: 1,
                presented_fps_x10: 260,
                dropped: 4,
                present_us: Some(28_000),
                decode_us: Some(29_000),
                receive_to_present_us: Some(120_000),
                delivery: Some(DeliverySample {
                    receive_us: Some(31_000),
                    queue_us: Some(32_000),
                    queue_max_us: Some(65_000),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )),
        matched: Some((
            at,
            InputLatency {
                revision: 1,
                input_to_present_us: 125_000,
                uncertainty_us: 2_000,
                samples: 2,
                source: WindowDirection::Source,
            },
        )),
    }
}

#[test]
fn stage_attribution_uses_independent_clocks_and_only_matching_measurements() {
    let start = Instant::now();
    let l = link();
    let mut h = display::History::default();
    h.record(SCOPE, 1, &l, start, active(start, start));
    let now = sec(start, 1);
    let mut next = active(start, now);
    next.matched.as_mut().unwrap().0 = start; // cached reading, not a second match
    h.record(SCOPE, 1, &l, now, next);
    let rows = h.report(SCOPE, 1, Some(&l), now);
    assert!(rows.iter().all(|r| r.status == Status::Warning));
    for (stage, reason) in [
        (Stage::Capture, Reason::CaptureGaps),
        (Stage::Capture, Reason::SlowCapture),
        (Stage::Encode, Reason::SlowEncode),
        (Stage::Send, Reason::LowSend),
        (Stage::Receive, Reason::SlowReceive),
        (Stage::Receive, Reason::Queue),
        (Stage::Decode, Reason::SlowDecode),
        (Stage::Present, Reason::SlowPresent),
        (Stage::Present, Reason::Dropped),
        (Stage::InputToPresent, Reason::SlowInput),
    ] {
        assert!(row(&rows, stage).reasons.contains(&reason));
    }
    let matched = row(&rows, Stage::InputToPresent);
    assert_eq!((matched.samples, matched.age_ms), (2, Some(1000)));
    assert_eq!(metric(matched, MetricKind::Uncertainty, Statistic::Max), Some(2.0));
    assert_eq!(
        metric(row(&rows, Stage::Receive), MetricKind::Queue, Statistic::Max),
        Some(65.0)
    );
    let aged = h.report(SCOPE, 1, Some(&l), sec(start, 3));
    assert_eq!(row(&aged, Stage::InputToPresent).status, Status::Stale);
    assert_eq!(row(&aged, Stage::Send).status, Status::Warning);
    let stale = h.report(SCOPE, 1, Some(&l), sec(start, 6));
    assert!(stale.iter().all(|r| r.status == Status::Stale && r.reasons.is_empty()));
    assert!(
        h.report(SCOPE, 1, Some(&l), sec(start, 31))
            .iter()
            .all(|r| r.metrics.is_empty())
    );
}

#[test]
fn one_fresh_report_after_a_gap_cannot_refresh_a_stale_diagnosis() {
    let start = Instant::now();
    let now = sec(start, 20);
    let l = link();
    let mut h = display::History::default();
    for at in [start, sec(start, 1), now] {
        let mut report = active(start, at);
        report.matched = None;
        h.record(SCOPE, 1, &l, at, report);
    }
    let rows = h.report(SCOPE, 1, Some(&l), now);
    let send = row(&rows, Stage::Send);
    assert_eq!((send.samples, send.status), (3, Status::Insufficient));
    assert!(send.reasons.is_empty());
    let input = row(&rows, Stage::InputToPresent);
    assert_eq!(input.status, Status::Unknown);
    assert!(input.metrics.is_empty());
}

#[test]
fn idle_repeats_sparse_motion_and_uncertain_timing_do_not_blame_a_stage() {
    for idle in [true, false] {
        let start = Instant::now();
        let l = link();
        let mut h = display::History::default();
        for i in 0..3 {
            let at = sec(start, i);
            let mut sample = active(start, at);
            let encoder = &mut sample.encoder.as_mut().unwrap().1;
            encoder.reason = if idle { DisplayPace::Idle } else { DisplayPace::Steady };
            encoder.capture = Some(CaptureSample {
                fresh_fps_x10: if idle { 0 } else { 20 },
                repeat_fps_x10: 10,
                ..Default::default()
            });
            sample.viewer = None;
            sample.matched.as_mut().unwrap().1.input_to_present_us = 101_000;
            h.record(SCOPE, 1, &l, at, sample);
        }
        let rows = h.report(SCOPE, 1, Some(&l), sec(start, 2));
        assert_eq!(
            row(&rows, Stage::Capture).status,
            if idle { Status::Idle } else { Status::Insufficient }
        );
        assert!(rows.iter().all(|r| r.reasons.is_empty()));
        assert_eq!(row(&rows, Stage::InputToPresent).status, Status::Ok);
    }
}

#[test]
fn pause_roster_and_display_generations_fence_old_samples() {
    let now = Instant::now();
    let mut l = link();
    let mut h = display::History::default();
    h.record(SCOPE, 1, &l, now, active(now, now));
    let no_metrics = |rows: Vec<Finding>| rows.iter().all(|r| r.status == Unknown && r.metrics.is_empty());
    assert!(no_metrics(h.report(SCOPE, 2, Some(&l), now)));
    assert!(no_metrics(h.report(
        Scope {
            pause_revision: 4,
            ..SCOPE
        },
        1,
        Some(&l),
        now
    )));
    l.peer_boot.nonce = [8; 16];
    assert!(no_metrics(h.report(SCOPE, 1, Some(&l), now)));
    let resized = Observation {
        revision: 2,
        ..active(now, now)
    };
    h.record(SCOPE, 1, &l, now, resized);
    assert!(no_metrics(h.report(SCOPE, 1, Some(&l), now)));
    h.record(SCOPE, 1, &l, now, active(now, now));
    h.expire(SCOPE, true, now);
    assert!(no_metrics(h.report(SCOPE, 1, Some(&l), now)));
    assert!(
        display::empty(Paused)
            .iter()
            .all(|r| r.status == Paused && r.metrics.is_empty())
    );
}

#[test]
fn negotiated_features_are_independent_of_version_and_historical_facts() {
    use oink_protocol::v1::{
        self, RawValue,
        admission::Agreement,
        schema::{WireDto, WireValue},
    };
    let mut l = link();
    let blank = || {
        serde_json::from_value::<Snapshot>(serde_json::json!({
            "online":false, "local_version":"1.0", "paused":false, "emergency":false,
            "settling":false, "secure_input":false, "alerts":0, "sharing":"not_sharing",
            "permissions":[], "file_provider":"unsupported", "window_seconds":30,
            "network":Finding::empty(Stage::Network, Unknown)
        }))
        .unwrap()
    };
    let group = GroupId([3; 16]);
    let empty = RawValue::Array(Vec::new());
    let facts = dto::DeviceFacts::from_raw(
        [
            (1, oink_network::wire_identity::boot(l.peer_boot).write()),
            (2, 1u64.write()),
            (
                3,
                RawValue::Map([(1, v1::MAJOR.write()), (2, v1::MINOR.write())].into()),
            ),
            (4, RawValue::from("test")),
            (5, RawValue::Bytes(group.0.to_vec())),
            (6, RawValue::from("not-for-doctor")),
            (7, RawValue::from("test")),
            (8, RawValue::from("test")),
            (9, RawValue::from("1.0")),
            (10, empty.clone()),
            (
                11,
                RawValue::Map(
                    [
                        (1, true.write()),
                        (2, dto::RunIntent::Running.write()),
                        (4, 0u64.write()),
                    ]
                    .into(),
                ),
            ),
            (12, empty.clone()),
            (
                13,
                RawValue::Map(
                    [
                        (1, empty.clone()),
                        (2, dto::CapturePermission::Indeterminate.write()),
                        (3, empty.clone()),
                        (4, empty.clone()),
                    ]
                    .into(),
                ),
            ),
            (
                14,
                RawValue::Map(
                    [
                        (1, false.write()),
                        (2, false.write()),
                        (3, 1f32.write()),
                        (4, false.write()),
                        (5, true.write()),
                        (6, false.write()),
                    ]
                    .into(),
                ),
            ),
            (15, empty),
            (
                16,
                RawValue::Map(
                    [
                        (2, dto::SharingMode::Local.write()),
                        (3, dto::SharingMode::Shared.write()),
                    ]
                    .into(),
                ),
            ),
            (
                19,
                RawValue::Map(
                    [
                        (1, true.write()),
                        (2, dto::PauseReason::LocalUser.write()),
                        (3, 2u64.write()),
                    ]
                    .into(),
                ),
            ),
        ]
        .into(),
    )
    .unwrap();
    let mut current = blank();
    project_peer(&mut current, group, &l, Some(&facts));
    assert_eq!(current.peer_version.as_deref(), Some("1.0"));
    assert_eq!(
        (current.direct_recheck, current.direct_drop),
        (Some(false), Some(false))
    );
    assert_eq!(
        (current.peer_mouse, current.peer_keyboard),
        (Some(InputMode::Local), Some(InputMode::Disabled))
    );
    assert_eq!(current.peer_paused, Some(true));
    assert!(!serde_json::to_string(&current).unwrap().contains("not-for-doctor"));
    l.peer_boot.nonce = [7; 16];
    l.agreement = Agreement::new([registry::DIRECT_RECHECK.into(), registry::DIRECT_DROP.into()]).unwrap();
    let mut stale = blank();
    project_peer(&mut stale, group, &l, Some(&facts));
    assert_eq!((stale.direct_recheck, stale.direct_drop), (Some(true), Some(true)));
    assert_eq!(
        (stale.peer_version, stale.peer_paused, stale.peer_keyboard),
        (None, None, None)
    );
}

#[test]
fn request_is_strict_and_does_not_select_an_implicit_peer() {
    assert_eq!(
        serde_json::from_str::<Action>(r#"{"kind":"recent"}"#).unwrap(),
        Action::Recent { peer: None }
    );
    assert!(serde_json::from_str::<Action>(r#"{"kind":"check","target":"another"}"#).is_err());
    assert!(serde_json::from_str::<Action>(r#"{"kind":"probe"}"#).is_err());
}
