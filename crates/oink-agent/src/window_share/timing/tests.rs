use super::*;

fn stamp(sequence: u64, at_us: u32) -> Stamp {
    Stamp {
        sequence,
        at_us,
        delivered_us: at_us,
    }
}

fn picture(rtp_timestamp: u32, captured_us: u32) -> CapturedPoint {
    CapturedPoint {
        revision: 3,
        rtp_timestamp,
        captured_us,
    }
}

fn point(rtp_timestamp: u32, at_us: u32) -> PresentedPoint {
    PresentedPoint { rtp_timestamp, at_us }
}

fn clock(sent: u32, now: u32) -> Exchange {
    Exchange {
        sent,
        received: 20_000,
        returned: 20_010,
        now,
    }
}

fn status(source: &mut Timing, sent: u32, now: u32) -> (SourceProgress, Vec<Hit>) {
    let progress = source.recent.source(now, true);
    let Some(Trace::Status { hits, progress, .. }) = source.source.reply(sent, now, Some(progress)) else {
        panic!()
    };
    source.source.sent();
    (progress, hits)
}

#[test]
fn viewer_input_joins_native_delivery_and_first_fresh_rtp_across_both_clock_wraps() {
    let mut source = Timing::default();
    source.source.inputs.push(stamp(13, u32::MAX - 500));
    source.source.frames.extend([
        picture(u32::MAX - 2, u32::MAX - 600),
        picture(u32::MAX - 1, u32::MAX - 500),
        CapturedPoint {
            revision: 2,
            ..picture(u32::MAX, u32::MAX - 10)
        },
        picture(0, 100),
        picture(1, 16_000),
    ]);
    source.source.match_frames(3, 20_000, 0, &mut source.recent);
    // A full W0 writer does not consume the ready batch or authorize a report.
    let Some(Trace::Frames { hits, .. }) = source.source.reply(1, 20_000, None) else {
        panic!()
    };
    assert_eq!(hits, [Hit::Viewer { rtp: 0, sequence: 13 }]);
    let (progress, hits) = status(&mut source, 30_000, 20_000);
    assert_eq!(progress.delivered_inputs, 1);
    assert_eq!((progress.fresh_frames, progress.anchors), (4, 1));
    assert_eq!(hits, [Hit::Viewer { rtp: 0, sequence: 13 }]);
    assert!(source.source.reply(40_000, 30_000, None).is_none());

    let mut viewer = Timing::default();
    viewer
        .viewer
        .inputs
        .extend([stamp(12, u32::MAX - 18_999), stamp(13, u32::MAX - 12_999)]);
    viewer.viewer.sent(30_000, true);
    viewer.viewer.sent(1_030_000, true);
    let late = clock(30_000, 1_100_000);
    // A newer probe and >500 ms transport delay don't invalidate an exact
    // live Windows-QPC interval. They cannot authorize a Mac calibration.
    assert!(viewer.accept_frames(late, Some(progress), hits));
    assert!(!viewer.accept_frames(late, Some(progress), vec![]));
    viewer
        .viewer
        .points(vec![point(1, 29_000)], late.now, &mut viewer.recent);
    viewer.measure(3, late.now);
    assert!(viewer.sample(3).is_none());
    assert!(viewer.recent.viewer(late.now, true, false).unmatched);
    viewer
        .viewer
        .points(vec![point(0, 13_000)], 1_110_000, &mut viewer.recent);
    viewer.measure(3, 1_110_000);
    let report = viewer.pending_report.unwrap();
    assert_eq!(
        report.sample,
        InputLatency {
            revision: 3,
            source: WindowDirection::Viewer,
            samples: 1,
            input_to_present_us: 26_000,
            uncertainty_us: 0,
        }
    );
    assert_eq!(viewer.sample(3), Some(report.sample));
    assert_eq!(viewer.sample(4), None);
    source.accept_report(4, report, 1_200_000);
    assert!(source.sample(3).is_none());
    source.accept_report(3, report, 1_200_000);
    assert_eq!(source.sample(3), Some(report.sample));
    assert!(source.source.reported(0, report.sample, 1_210_000).is_none());
    viewer
        .viewer
        .points(vec![point(0, 13_000)], 1_220_000, &mut viewer.recent);
    viewer.measure(3, 1_220_000);
    let observed = viewer.recent.viewer(1_220_000, true, false);
    assert_eq!((observed.presented_frames, observed.matched_samples), (2, 1));
}

#[test]
fn mac_input_uses_four_stamps_and_reports_asymmetry_even_when_ipc_arrives_first() {
    let mut source = Timing::default();
    let event = 1_000u32.wrapping_sub(40_000);
    let delivered = 1_000u32.wrapping_sub(25_000);
    source.source.inputs.push(Stamp {
        delivered_us: delivered,
        ..stamp(0, event)
    });
    source.source.frames.extend([
        picture(10, event.wrapping_add(1000)),
        picture(11, delivered),
        picture(12, delivered.wrapping_add(10_000)),
    ]);
    source.source.match_frames(3, 1000, 0, &mut source.recent);
    let (progress, hits) = status(&mut source, 100_000, 1000);
    assert_eq!(hits, [Hit::Source { rtp: 12, at_us: event }]);
    assert_eq!(progress.mac_inputs, Some(1));
    let mut viewer = Timing::default();
    viewer
        .viewer
        .points(vec![point(12, 95_000)], 99_000, &mut viewer.recent);
    viewer.viewer.sent(100_000, true);
    let exchange = Exchange {
        sent: 100_000,
        received: 1000u32.wrapping_sub(2000),
        returned: 1000,
        now: 106_000,
    };
    assert!(viewer.accept_frames(exchange, Some(progress), hits));
    viewer.measure(3, exchange.now);
    let report = viewer.pending_report.unwrap();
    assert_eq!(report.sample.input_to_present_us, 31_000);
    assert_eq!(report.sample.source, WindowDirection::Source);
    assert!((2_000..2_100).contains(&report.sample.uncertainty_us));
    source.accept_report(3, report, 1_001_000);
    assert_eq!(source.sample(3), viewer.sample(3));
    assert!(
        Exchange {
            now: 100_001,
            ..exchange
        }
        .calibrated(event)
        .is_none()
    );
    assert!(
        Exchange {
            now: 140_000,
            ..exchange
        }
        .calibrated(event)
        .is_none()
    );
    assert!(exchange.calibrated(1000u32.wrapping_sub(LIVE)).is_none());
}

#[test]
fn a_bad_clock_waits_for_a_new_bounded_exchange_even_if_the_next_status_has_no_hits() {
    let mut viewer = Timing::default();
    viewer
        .viewer
        .points(vec![point(12, 95_000)], 99_000, &mut viewer.recent);
    viewer.viewer.sent(100_000, true);
    let poor = Exchange {
        sent: 100_000,
        received: 1000u32.wrapping_sub(2000),
        returned: 1000,
        now: 145_000,
    };
    let progress = SourceProgress {
        mac_inputs: Some(1),
        anchors: 1,
        fresh_frames: 1,
        ..Default::default()
    };
    assert!(viewer.accept_frames(
        poor,
        Some(progress),
        vec![Hit::Source {
            rtp: 12,
            at_us: 1000u32.wrapping_sub(40_000)
        }]
    ));
    viewer.measure(3, poor.now);
    assert!(viewer.sample(3).is_none());
    let counters = viewer
        .recent
        .viewer(poor.now, true, viewer.viewer.clock_uncertain(poor.now));
    assert_eq!(
        progress::diagnostics(3, true, false, Some(progress), Some(counters)).stage,
        TimingStage::ClockUncertain
    );
    let fresh = Exchange {
        sent: 1_100_000,
        received: 999_000,
        returned: 1_001_000,
        now: 1_106_000,
    };
    viewer.viewer.sent(fresh.sent, true);
    assert!(viewer.accept_frames(fresh, Some(progress), vec![]));
    viewer.measure(3, fresh.now);
    let sample = viewer.sample(3).unwrap();
    assert_eq!(sample.input_to_present_us, 31_000);
    assert!((2_500..2_600).contains(&sample.uncertainty_us));
    assert!(!viewer.viewer.clock_uncertain(fresh.now));
}

#[test]
fn consecutive_captures_survive_small_batches_and_later_unrelated_pictures() {
    let mut source = Timing::default();
    source
        .source
        .inputs
        .extend([stamp(42, 16_000), stamp(40, 3_000), stamp(41, 15_000)]);
    source
        .source
        .frames
        .extend([picture(1, 5_000), picture(1, 5_000), picture(2, 17_000)]);
    source.source.match_frames(3, 30_000, 0, &mut source.recent);
    let (progress, hits) = status(&mut source, 30_000, 30_000);
    assert_eq!(
        hits,
        [
            Hit::Viewer { rtp: 1, sequence: 40 },
            Hit::Viewer { rtp: 2, sequence: 42 }
        ]
    );
    let mut viewer = Timing::default();
    viewer.viewer.inputs.extend([stamp(40, 1_000), stamp(42, 12_000)]);
    // More than one IPC batch, still within the three-second join lifetime.
    for batch in 0..2 {
        let points = (0..150)
            .map(|n| {
                let i = n + batch * 150;
                point(i + 1, 21_000 + i * 5000)
            })
            .collect();
        viewer
            .viewer
            .points(points, 800_000 + batch * 800_000, &mut viewer.recent);
    }
    viewer.viewer.sent(1_600_000, true);
    assert!(viewer.accept_frames(clock(1_600_000, 1_606_000), Some(progress), hits));
    viewer.measure(3, 1_606_000);
    let report = viewer.pending_report.unwrap();
    assert_eq!(
        (report.rtp, report.sample.samples, report.sample.input_to_present_us),
        (2, 2, 17_000)
    );
    assert_eq!(source.source.reported(2, report.sample, 1_610_000), Some(16_000));
}

#[test]
fn old_replies_do_not_overwrite_progress_and_unrelated_sequences_never_time_an_input() {
    let mut viewer = Timing::default();
    viewer.viewer.inputs.push_back(stamp(7, 2_000));
    viewer.viewer.points(vec![point(1, 45_000)], 50_001, &mut viewer.recent);
    let older = SourceProgress::default();
    let newer = SourceProgress {
        fresh_frames: 4,
        ..older
    };
    let wrong = Hit::Viewer { rtp: 1, sequence: 5 };
    let right = Hit::Viewer { rtp: 2, sequence: 7 };
    assert!(!viewer.accept_frames(clock(49_000, 50_010), Some(older), vec![right]));
    viewer.viewer.sent(50_000, true);
    viewer.viewer.sent(1_050_000, true);
    assert!(viewer.accept_frames(clock(1_050_000, 1_051_000), Some(newer), vec![wrong]));
    assert!(viewer.accept_frames(clock(50_000, 1_052_000), Some(older), vec![right]));
    assert_eq!(viewer.peer_source, Some((1_050_000, newer)));
    viewer.measure(3, 1_052_000);
    assert!(viewer.sample(3).is_none());
    viewer
        .viewer
        .points(vec![point(2, 36_000)], LIVE + 50_000, &mut viewer.recent);
    viewer.measure(3, LIVE + 50_000);
    assert!(viewer.sample(3).is_none());
    viewer.viewer.sent(60_000, false);
    assert!(!viewer.accept_frames(clock(60_000, LIVE + 60_000), None, vec![right]));
}

#[test]
fn no_sample_for_idle_gaps_or_a_completion_behind_the_capture_watermark() {
    let mut source = Timing::default();
    source.source.inputs.push(stamp(0, 100));
    source.source.frames.push(picture(17, 500_000));
    source.source.match_frames(3, 501_000, 0, &mut source.recent);
    assert!(source.source.reply(1, 501_001, None).is_none());
    let (progress, hits) = status(&mut source, 1, 501_001);
    assert!(hits.is_empty());
    assert_eq!(
        (progress.mac_inputs, progress.fresh_frames, progress.anchors),
        (Some(1), 1, 0)
    );
    source.source.inputs.push(stamp(3, 499_999));
    source.source.frames.push(picture(18, 501_500));
    source.source.match_frames(3, 502_000, 0, &mut source.recent);
    assert!(source.source.reply(2, 502_000, None).is_none());
    let current = source.recent.source(LIVE + 502_000, true);
    assert_eq!(
        (current.mac_inputs, current.fresh_frames, current.anchors),
        (Some(0), 0, 0)
    );
}

#[test]
fn a_late_packetized_picture_is_judged_by_capture_time_not_poll_time() {
    let mut source = Timing::default();
    source.source.inputs.push(stamp(9, 1_000));
    source.source.match_frames(3, 180_000, 0, &mut source.recent);
    let retained = source.source.inputs.len();
    source.source.frames.push(picture(2, 9_000));
    source.source.match_frames(3, 190_000, retained, &mut source.recent);
    let Some(Trace::Frames { hits, .. }) = source.source.reply(4_000, 190_000, None) else {
        panic!()
    };
    assert_eq!(hits, [Hit::Viewer { rtp: 2, sequence: 9 }]);
    let mut viewer = Timing::default();
    viewer.viewer.sent(4_000, false);
    assert!(!viewer.accept_frames(clock(4_000, 5_000), Some(SourceProgress::default()), vec![]));
    assert!(viewer.accept_frames(clock(4_000, 5_000), None, hits));
    viewer.viewer.inputs.push_back(stamp(9, 1_500));
    viewer.viewer.points(vec![point(2, 21_500)], 30_000, &mut viewer.recent);
    viewer.measure(3, 30_000);
    assert_eq!(viewer.sample(3).unwrap().input_to_present_us, 20_000);
}

#[test]
fn a_late_report_cannot_keep_an_idle_or_resized_display_live() {
    let mut timing = Timing::default();
    let sample = InputLatency {
        revision: 3,
        source: WindowDirection::Viewer,
        samples: 1,
        input_to_present_us: 20_000,
        uncertainty_us: 0,
    };
    assert!(!timing.record(10, LIVE + 10, sample));
    assert!(timing.sample(3).is_none());
    assert!(timing.record(200_000, 400_000, sample));
    assert!(!timing.record(
        10,
        400_000,
        InputLatency {
            input_to_present_us: 9_000,
            ..sample
        }
    ));
    assert_eq!(timing.sample(3), Some(sample));
    assert!(timing.sample(4).is_none());
    timing.viewer.sent(50_000, false);
    timing.updated = Some(Instant::now() - LIFETIME);
    timing.advance();
    assert!(timing.sample(3).is_none());
    assert!(!timing.accept_frames(clock(50_000, 50_100), None, vec![Hit::Viewer { rtp: 1, sequence: 7 }]));
}

#[test]
fn diagnostics_distinguish_no_input_no_route_capture_presentation_and_inactive_generations() {
    use TimingStage::*;
    let mut source = SourceProgress {
        mac_inputs: Some(0),
        ..Default::default()
    };
    let mut viewer = ViewerProgress {
        windows_inputs: Some(0),
        ..Default::default()
    };
    let stage = |s, v| progress::diagnostics(3, true, false, Some(s), Some(v)).stage;
    let partial = progress::diagnostics(3, true, false, Some(source), None);
    assert_eq!(
        (partial.stage, partial.windows_inputs, partial.mac_inputs),
        (WaitingPeer, None, Some(0))
    );
    assert_eq!(stage(source, viewer), WaitingInput);
    source.outside = true;
    assert_eq!(stage(source, viewer), OutsideDisplay);
    viewer.inside = true;
    assert_eq!(stage(source, viewer), WaitingDelivery);
    viewer.windows_inputs = Some(1);
    assert_eq!(stage(source, viewer), WaitingDelivery);
    source.delivered_inputs = 1;
    source.fresh_frames = 1;
    assert_eq!(stage(source, viewer), WaitingCapture);
    source.anchors = 1;
    assert_eq!(stage(source, viewer), WaitingPresentation);
    viewer.unmatched = true;
    assert_eq!(stage(source, viewer), Unmatched);
    assert_eq!(
        progress::diagnostics(3, true, true, Some(source), Some(viewer)).stage,
        Measuring
    );
    let mut view = super::super::tests::fixture().0;
    view.workspace = Some(DisplayWorkspace {
        visible: true,
        enhanced: true,
        transport_epoch: 1,
        ..Default::default()
    });
    let timing = Timing::default();
    view.geometry.rtp_timestamp = None;
    assert_eq!(timing.diagnostics(&view, true).unwrap().stage, WaitingAnchor);
    view.workspace.as_mut().unwrap().visible = false;
    assert!(timing.diagnostics(&view, true).is_none());
    view.workspace.as_mut().unwrap().visible = true;
    view.workspace.as_mut().unwrap().transport_epoch = 0;
    assert!(timing.diagnostics(&view, false).is_none());
}

#[test]
fn trace_is_bounded_and_has_no_untyped_payload() {
    let hit = Hit::Viewer { rtp: 99, sequence: 1 };
    let frames = |hits| Trace::Frames {
        sent_us: 0,
        received_us: 1,
        returned_us: 2,
        hits,
    };
    assert!(!frames(vec![hit; MAX_HITS + 1]).valid());
    assert!(!frames(vec![]).valid());
    let old = frames(vec![hit]);
    assert!(!old.requires_diagnostics());
    assert_eq!(
        serde_json::to_string(&old).unwrap(),
        r#"{"kind":"frames","sent_us":0,"received_us":1,"returned_us":2,"hits":[{"origin":"viewer","rtp":99,"sequence":1}]}"#
    );
    assert!(serde_json::from_str::<Trace>(r#"{"kind":"frames","sent_us":1,"received_us":2,"returned_us":3,"hits":[{"origin":"viewer","rtp":1,"sequence":3,"x":12}]}"#).is_err());
    let status = |hits| Trace::Status {
        sent_us: 1,
        received_us: 2,
        returned_us: 3,
        hits,
        progress: SourceProgress::default(),
    };
    assert!(status(vec![]).valid() && status(vec![]).requires_diagnostics());
    assert!(!status(vec![Hit::Viewer { rtp: 1, sequence: 0 }]).valid());
    assert!(!status(vec![hit; MAX_HITS + 1]).valid());
    let poll = Trace::Poll {
        sent_us: 1,
        progress: ViewerProgress {
            windows_inputs: Some(u32::MAX),
            ..Default::default()
        },
        report: None,
    };
    assert!(poll.requires_diagnostics() && !poll.valid());
}
