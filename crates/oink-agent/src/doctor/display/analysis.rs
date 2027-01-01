use super::*;
use MetricKind as M;
use Statistic::*;

// Conservative thresholds for a visible hitch, not promises about one frame
// or the native scan-out. Measurements are interval means unless noted.
const MIN_ACTIVE_FPS_X10: u32 = 100;
const SLOW_STAGE_US: u32 = 25_000;
const LONG_QUEUE_US: u32 = 50_000;
const SLOW_INPUT_US: u32 = 100_000;

fn ms(us: u32) -> f64 {
    f64::from(us) / 1000.0
}

fn fps(x10: u32) -> f64 {
    f64::from(x10) / 10.0
}

fn time(row: &mut Finding, kind: M, value: Option<u32>, threshold: u32, reason: Reason) {
    if let Some(us) = value {
        row.metric(kind, Max, ms(us));
        if us >= threshold {
            row.flag(reason);
        }
    }
}

// An older spike is worth retaining, but one fresh interval after a gap
// cannot validate an entire stage. Count independent live reports per stage.
struct StageWindow {
    row: Finding,
    recent: u32,
}

impl StageWindow {
    fn new(stage: Stage) -> Self {
        Self {
            row: Finding::empty(stage, Unknown),
            recent: 0,
        }
    }

    fn interval(&mut self, now: Instant, at: Instant) -> &mut Finding {
        self.recent += u32::from(fresh(now, at, REPORT_LIFETIME));
        self.row.observe(now, at, 1);
        &mut self.row
    }

    fn finish(mut self, now: Instant, idle: Option<Instant>, low_motion: Option<Instant>) -> Finding {
        if self.row.samples == 0 {
            if let Some(at) = idle {
                self.row.status = Status::Idle;
                self.row.observe(now, at, 0);
            } else if let Some(at) = low_motion {
                self.row.status = Status::Insufficient;
                self.row.observe(now, at, 0);
            }
        }
        self.row.finish(REPORT_LIFETIME, self.recent >= 2);
        self.row
    }
}

impl History {
    pub(super) fn analyze(&self, now: Instant) -> Vec<Finding> {
        let mut capture = StageWindow::new(Stage::Capture);
        let mut encode = StageWindow::new(Stage::Encode);
        let mut send = StageWindow::new(Stage::Send);
        let mut receive = StageWindow::new(Stage::Receive);
        let mut decode = StageWindow::new(Stage::Decode);
        let mut present = StageWindow::new(Stage::Present);
        let mut input = Finding::empty(Stage::InputToPresent, Unknown);
        let mut idle = None;
        let mut sparse = None;
        for &(at, s) in &self.encoder {
            if !fresh(now, at, WINDOW) {
                continue;
            }
            if s.reason == DisplayPace::Idle || s.capture.is_some_and(|c| c.fresh_fps_x10 == 0 && c.repeat_fps_x10 > 0)
            {
                idle = Some(at);
                continue;
            }
            idle = None;
            // Low motion and retained pictures are not evidence of a slow
            // source or a failed encoder. A legacy sample has no capture data.
            if s.capture.map_or(s.sent_fps_x10, |c| c.fresh_fps_x10) < MIN_ACTIVE_FPS_X10 {
                sparse = Some(at);
                continue;
            }
            let send = send.interval(now, at);
            if let Some(c) = s.capture {
                let capture = capture.interval(now, at);
                capture.metric(M::FreshFps, Min, fps(c.fresh_fps_x10));
                time(capture, M::Callback, c.callback_us, SLOW_STAGE_US, Reason::SlowCapture);
                // 25 ms is ordinary cadence on a 30 Hz panel. Demand and
                // interval density must both support a missed-frame inference.
                if c.intervals >= 12 && c.panel_hz.unwrap_or(s.target_fps) > 40 && c.fresh_fps_x10 >= 400 {
                    let pct = 100.0 * f64::from(c.gaps_over_25ms) / f64::from(c.intervals);
                    capture.metric(M::CaptureGaps, Max, pct);
                    if c.gaps_over_25ms >= 2 && pct >= 10.0 {
                        capture.flag(Reason::CaptureGaps);
                    }
                }
                // Compare within the same report. A lower target, static
                // source, or absent encoder submission is not a send stall.
                let demand = c.submitted_fps_x10.min(s.target_fps * 10).min(c.fresh_fps_x10);
                if demand >= MIN_ACTIVE_FPS_X10 && s.sent_fps_x10 * 4 < demand * 3 {
                    send.flag(Reason::LowSend);
                }
            }
            if s.encode_us.is_some() {
                time(
                    encode.interval(now, at),
                    M::Encode,
                    s.encode_us,
                    SLOW_STAGE_US,
                    Reason::SlowEncode,
                );
            }
            send.metric(M::SentFps, Min, fps(s.sent_fps_x10));
            if s.target_fps > 0 {
                send.metric(M::TargetFps, Latest, f64::from(s.target_fps));
            }
        }
        let mut sparse_viewer = None;
        for &(at, v) in &self.viewer {
            if !fresh(now, at, WINDOW) {
                continue;
            }
            if v.presented_fps_x10 < MIN_ACTIVE_FPS_X10 && v.dropped < 3 && !v.overloaded {
                sparse_viewer = Some(at);
                continue;
            }
            if let Some(d) = v
                .delivery
                .filter(|d| d.receive_us.is_some() || d.queue_max_us.is_some())
            {
                let receive = receive.interval(now, at);
                time(receive, M::Receive, d.receive_us, SLOW_STAGE_US, Reason::SlowReceive);
                time(receive, M::Queue, d.queue_max_us, LONG_QUEUE_US, Reason::Queue);
            }
            if v.decode_us.is_some() {
                time(
                    decode.interval(now, at),
                    M::Decode,
                    v.decode_us,
                    SLOW_STAGE_US,
                    Reason::SlowDecode,
                );
            }
            let present = present.interval(now, at);
            present.metric(M::PresentedFps, Min, fps(v.presented_fps_x10));
            present.metric(M::Dropped, Total, f64::from(v.dropped));
            time(present, M::Present, v.present_us, SLOW_STAGE_US, Reason::SlowPresent);
            if let Some(us) = v.receive_to_present_us {
                present.metric(M::ReceiveToPresent, Max, ms(us));
            }
            if v.dropped >= 3 {
                present.flag(Reason::Dropped);
            }
        }
        // Only owner-matched input → fresh capture → presentation batches.
        // Do not add half an RTT to receive-to-present to fabricate a match.
        let mut recent_matches = 0;
        for &(at, batch) in &self.matched {
            if !fresh(now, at, WINDOW) {
                continue;
            }
            input.observe(now, at, batch.samples);
            if fresh(now, at, MATCH_LIFETIME) {
                recent_matches += batch.samples;
            }
            input.metric(M::InputToPresent, Max, ms(batch.input_to_present_us));
            input.metric(M::Uncertainty, Max, ms(batch.uncertainty_us));
            if batch.input_to_present_us.saturating_sub(batch.uncertainty_us) >= SLOW_INPUT_US {
                input.flag(Reason::SlowInput);
            }
        }
        input.finish(MATCH_LIFETIME, recent_matches >= 2);
        vec![
            capture.finish(now, idle, sparse),
            encode.finish(now, idle, sparse),
            send.finish(now, idle, sparse),
            receive.finish(now, idle, sparse_viewer),
            decode.finish(now, idle, sparse_viewer),
            present.finish(now, idle, sparse_viewer),
            input,
        ]
    }
}
