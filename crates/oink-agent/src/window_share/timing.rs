//! Input → next fresh picture → actual presentation. This observes timing, not
//! pixel causality or scan-out. W0 never carries an input value or a position.
use super::*;
use crate::{
    display_clock_us,
    threads::input::display::{STAMP_LIMIT, Stamp, Tap},
};
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

mod progress;
mod source;
mod viewer;
use progress::Recent;
pub(crate) use progress::{SourceProgress, ViewerProgress};
use source::Source;
use viewer::{Exchange, Viewer};

// Native clocks wrap every ~72 minutes; RTP wraps independently. Compare only
// short forward intervals within one domain, and join by exact RTP identity.
const LIVE: u32 = 3_000_000;
const LIFETIME: Duration = Duration::from_micros(LIVE as u64);
const NEXT_FRAME: u32 = 150_000;
const MAX_DELAY: u32 = 500_000;
const MAX_UNCERTAINTY: u32 = 8_000;
const MAX_HITS: usize = 48;
const HISTORY: usize = MAX_HITS * 3;
const MAX_POINTS: usize = 256;

fn newer(a: u32, b: u32) -> bool {
    matches!(a.wrapping_sub(b), 1..0x8000_0000)
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "origin", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Hit {
    Viewer { rtp: u32, sequence: u64 },
    Source { rtp: u32, at_us: u32 },
}

impl Hit {
    fn rtp(self) -> u32 {
        match self {
            Self::Viewer { rtp, .. } | Self::Source { rtp, .. } => rtp,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TraceReport {
    pub rtp: u32,
    pub sample: InputLatency,
}

impl TraceReport {
    fn valid(self) -> bool {
        let sample = self.sample;
        sample.revision != 0
            && (1..=MAX_HITS as u32).contains(&sample.samples)
            && sample.input_to_present_us <= MAX_DELAY
            && sample.input_to_present_us > sample.uncertainty_us
            && sample.uncertainty_us <= MAX_UNCERTAINTY
            && (sample.source == WindowDirection::Viewer) == (sample.uncertainty_us == 0)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Trace {
    // The original continuity dialect is strict: no optional fields may be
    // added to these three messages, and Frames cannot be empty.
    Probe {
        sent_us: u32,
    },
    Frames {
        sent_us: u32,
        received_us: u32,
        returned_us: u32,
        hits: Vec<Hit>,
    },
    Report {
        rtp: u32,
        sample: InputLatency,
    },
    // A single low-priority exchange per tick. Empty Status still returns a
    // four-stamp calibration and proves the remote observation path is alive.
    Poll {
        sent_us: u32,
        progress: ViewerProgress,
        report: Option<TraceReport>,
    },
    Status {
        sent_us: u32,
        received_us: u32,
        returned_us: u32,
        progress: SourceProgress,
        hits: Vec<Hit>,
    },
}

impl Trace {
    pub(crate) fn requires_diagnostics(&self) -> bool {
        matches!(self, Self::Poll { .. } | Self::Status { .. })
    }

    pub(crate) fn valid(&self) -> bool {
        let valid_hits = |hits: &[Hit]| {
            hits.len() <= MAX_HITS && !hits.iter().any(|hit| matches!(hit, Hit::Viewer { sequence: 0, .. }))
        };
        match self {
            Self::Probe { .. } => true,
            Self::Frames { hits, .. } => !hits.is_empty() && valid_hits(hits),
            Self::Report { rtp, sample } => TraceReport {
                rtp: *rtp,
                sample: *sample,
            }
            .valid(),
            Self::Poll { progress, report, .. } => progress.valid() && report.is_none_or(TraceReport::valid),
            Self::Status { progress, hits, .. } => progress.valid() && valid_hits(hits),
        }
    }
}

#[derive(Default)]
pub(super) struct Timing {
    tap: OnceLock<Arc<Tap>>,
    source: Source,
    viewer: Viewer,
    recent: Recent,
    peer_source: Option<(u32, SourceProgress)>,
    peer_viewer: Option<(u32, ViewerProgress)>,
    updated: Option<Instant>,
    reading: Option<(Instant, u32, InputLatency)>,
    pending_report: Option<TraceReport>,
}

impl Timing {
    pub(super) fn sample(&self, revision: u64) -> Option<InputLatency> {
        self.reading
            .filter(|(until, _, s)| s.revision == revision && Instant::now() < *until)
            .map(|(_, _, s)| s)
    }

    /// The expiry was anchored at the matched input, not at report arrival.
    /// Preserve that clock so a repeated read cannot become a new match.
    pub(super) fn matched_at(&self, revision: u64, now: Instant) -> Option<(Instant, InputLatency)> {
        let (until, _, sample) = self.reading?;
        let at = until.checked_sub(LIFETIME)?;
        (sample.revision == revision && at <= now && now < until).then_some((at, sample))
    }

    pub(super) fn diagnostics(&self, view: &WindowSession, negotiated: bool) -> Option<TimingDiagnostics> {
        if !visible(view) {
            return None;
        }
        let revision = view.geometry.revision;
        let anchored = view.geometry.rtp_timestamp.is_some();
        let now = display_clock_us();
        let mut source = None;
        let mut viewer = None;
        if anchored
            && self.updated.is_some_and(|last| last.elapsed() < LIFETIME)
            && let Some(tap) = self.tap.get()
        {
            match view.direction {
                WindowDirection::Source => {
                    source = Some(self.recent.source(now, tap.observing()));
                    viewer = self
                        .peer_viewer
                        .filter(|(at, _)| negotiated && now.wrapping_sub(*at) < LIVE)
                        .map(|(_, p)| p);
                }
                WindowDirection::Viewer => {
                    viewer = Some(
                        self.recent
                            .viewer(now, tap.observing(), self.viewer.clock_uncertain(now)),
                    );
                    source = self
                        .peer_source
                        .filter(|(at, _)| negotiated && now.wrapping_sub(*at) < LIVE)
                        .map(|(_, p)| p);
                }
            }
        }
        Some(progress::diagnostics(
            revision,
            anchored,
            self.sample(revision).is_some(),
            source,
            viewer,
        ))
    }

    // Age the state on an independent non-wrapping clock, too. A suspended
    // owner must not accidentally resurrect probes after an entire u32 turn.
    fn advance(&mut self) {
        let now = Instant::now();
        if let Some(last) = self.updated.replace(now)
            && now.duration_since(last) >= LIFETIME
        {
            self.source = Source::default();
            self.viewer = Viewer::default();
            self.recent = Recent::default();
            self.peer_source = None;
            self.peer_viewer = None;
            self.reading = None;
            self.pending_report = None;
            if let Some(tap) = self.tap.get() {
                tap.activity();
                if now.duration_since(last).as_micros() >= 1 << 31 {
                    tap.drain().for_each(drop);
                }
            }
        }
    }

    fn record(&mut self, at_us: u32, now: u32, sample: InputLatency) -> bool {
        let age = now.wrapping_sub(at_us);
        if age >= LIVE
            || self
                .reading
                .is_some_and(|(until, previous, _)| Instant::now() < until && !newer(at_us, previous))
        {
            return false;
        }
        self.reading = Some((
            Instant::now() + Duration::from_micros(u64::from(LIVE - age)),
            at_us,
            sample,
        ));
        true
    }

    fn collect(&mut self, sender: &oink_video::Sender, revision: u64) {
        let Some(tap) = self.tap.get() else { return };
        // Drain pictures first; concurrent input can then wait for a later one.
        sender.drain_presentations(&mut self.source.frames);
        let retained = self.source.inputs.len();
        self.source.inputs.extend(tap.drain());
        self.source
            .match_frames(revision, display_clock_us(), retained, &mut self.recent);
        self.recent.activity(tap);
    }

    fn measure(&mut self, revision: u64, now: u32) {
        if let Some((start, report)) = self.viewer.measure(revision, now, &mut self.recent)
            && self.record(start, now, report.sample)
        {
            self.pending_report = Some(report);
        }
        if self.sample(revision).is_none() {
            self.pending_report = None;
        }
    }

    fn accept_report(&mut self, revision: u64, report: TraceReport, now: u32) {
        if report.sample.revision == revision
            && let Some(at) = self.source.reported(report.rtp, report.sample, now)
        {
            self.record(at, now, report.sample);
        }
    }

    fn accept_frames(&mut self, clock: Exchange, progress: Option<SourceProgress>, hits: Vec<Hit>) -> bool {
        if !self.viewer.frames(clock, progress.is_some(), hits) {
            return false;
        }
        if let Some(progress) = progress
            && self
                .peer_source
                .is_none_or(|(previous, _)| clock.now.wrapping_sub(previous) >= LIVE || newer(clock.sent, previous))
        {
            // Date this observation conservatively at our own probe, not the
            // potentially long-delayed response. Never regress peer counters.
            self.peer_source = Some((clock.sent, progress));
        }
        true
    }

    fn legacy_report(&mut self, streams: &mut WindowStreams, view: &WindowSession) -> bool {
        let Some(TraceReport { rtp, sample }) = self.pending_report else {
            return false;
        };
        if send(streams, view, Trace::Report { rtp, sample }) {
            self.pending_report = None;
        }
        true
    }
}

fn visible(view: &WindowSession) -> bool {
    view.display
        && view.state == WindowState::Ready
        && view.error.is_none()
        && view
            .workspace
            .as_ref()
            .is_some_and(|w| w.visible && w.enhanced && w.transport_epoch != 0)
}

fn active(s: &Session) -> bool {
    visible(&s.view)
        && !s.recovery.pending()
        && !s.resizing
        && s.view.geometry.rtp_timestamp.is_some()
        && match s.view.direction {
            WindowDirection::Viewer => cfg!(windows),
            WindowDirection::Source => cfg!(target_os = "macos") && s.sender.is_some(),
        }
}

fn send(streams: &mut WindowStreams, view: &WindowSession, trace: Trace) -> bool {
    streams
        .send(
            view.peer,
            &Action::Trace {
                id: view.id.clone(),
                revision: view.geometry.revision,
                trace,
            },
        )
        .is_ok()
}

impl Owner {
    pub(super) fn arm_timing(&self) {
        let Some(s) = self.session.as_ref().filter(|s| active(s)) else {
            return;
        };
        if s.timing.tap.get().is_none()
            && !lock(&self.handle.snapshot).input_blocked(&s.view.id)
            && let Some(input) = self.handle.input.upgrade()
        {
            s.timing.tap.get_or_init(|| input.observe_display(&s.view));
        }
    }

    pub(super) fn tick_timing(&mut self) {
        self.arm_timing();
        let Some(s) = self.session.as_mut().filter(|s| active(s)) else {
            return;
        };
        if lock(&self.handle.snapshot).input_blocked(&s.view.id) {
            return;
        }
        let timing = &mut s.timing;
        timing.advance();
        let Some(tap) = timing.tap.get() else { return };
        if let Some(sender) = &s.sender {
            timing.collect(sender, s.view.geometry.revision);
            return;
        }
        timing.viewer.refresh(tap, &mut timing.recent);
        let observing = tap.observing();
        timing.measure(s.view.geometry.revision, display_clock_us());
        let negotiated = self.streams.timing_diagnostics(s.view.peer);
        if !negotiated && timing.legacy_report(&mut self.streams, &s.view) {
            return;
        }
        let sent_us = display_clock_us();
        let trace = if negotiated {
            Trace::Poll {
                sent_us,
                progress: timing
                    .recent
                    .viewer(sent_us, observing, timing.viewer.clock_uncertain(sent_us)),
                report: timing.pending_report,
            }
        } else {
            Trace::Probe { sent_us }
        };
        if send(&mut self.streams, &s.view, trace) {
            timing.viewer.sent(sent_us, negotiated);
            timing.pending_report = None;
        }
    }

    pub(super) fn receive_trace(&mut self, id: &str, revision: u64, trace: Trace) {
        let now = display_clock_us();
        let Some(s) = self
            .session
            .as_mut()
            .filter(|s| active(s) && s.view.id == id && s.view.geometry.revision == revision)
        else {
            return;
        };
        if lock(&self.handle.snapshot).input_blocked(id) {
            return;
        }
        let timing = &mut s.timing;
        timing.advance();
        let Some(tap) = timing.tap.get() else { return };
        match s.view.direction {
            WindowDirection::Source => {
                let (sent, progress, report) = match trace {
                    Trace::Probe { sent_us } => (sent_us, None, None),
                    Trace::Poll {
                        sent_us,
                        progress,
                        report,
                    } => (sent_us, Some(progress), report),
                    Trace::Report { rtp, sample } => {
                        timing.accept_report(revision, TraceReport { rtp, sample }, now);
                        return;
                    }
                    _ => return,
                };
                let Some(sender) = &s.sender else { return };
                let observing = tap.observing();
                // Two reliable requests can emerge from a stall together. A
                // matching report is independent of the reply rate limit.
                if let Some(report) = report {
                    timing.accept_report(revision, report, now);
                }
                if !timing.source.accept_probe(sent, now) {
                    return;
                }
                if let Some(progress) = progress {
                    timing.peer_viewer = Some((now, progress));
                }
                timing.collect(sender, revision);
                let status = progress.map(|_| timing.recent.source(display_clock_us(), observing));
                if let Some(reply) = timing.source.reply(sent, now, status)
                    && send(&mut self.streams, &s.view, reply)
                {
                    timing.source.sent();
                }
            }
            WindowDirection::Viewer => {
                let (sent, received, returned, progress, hits) = match trace {
                    Trace::Frames {
                        sent_us,
                        received_us,
                        returned_us,
                        hits,
                    } => (sent_us, received_us, returned_us, None, hits),
                    Trace::Status {
                        sent_us,
                        received_us,
                        returned_us,
                        progress,
                        hits,
                    } => (sent_us, received_us, returned_us, Some(progress), hits),
                    _ => return,
                };
                let clock = Exchange {
                    sent,
                    received,
                    returned,
                    now,
                };
                if timing.accept_frames(clock, progress, hits) {
                    timing.viewer.refresh(timing.tap.get().unwrap(), &mut timing.recent);
                    timing.measure(revision, display_clock_us());
                    if progress.is_none() {
                        timing.legacy_report(&mut self.streams, &s.view);
                    }
                }
            }
        }
    }

    pub(super) fn presented(&mut self, id: &str, revision: u64, points: Vec<PresentedPoint>) -> ApiResult<()> {
        if points.is_empty() || points.len() > MAX_POINTS {
            return Err(invalid("Invalid presentation batch"));
        }
        let Some(s) = self.session.as_mut().filter(|s| {
            active(s)
                && s.view.id == id
                && s.view.direction == WindowDirection::Viewer
                && s.view.geometry.revision == revision
                && s.timing.tap.get().is_some()
                && !lock(&self.handle.snapshot).input_blocked(id)
        }) else {
            return Err(state_error("The presentation observation has expired"));
        };
        let timing = &mut s.timing;
        timing.advance();
        let now = display_clock_us();
        timing.viewer.points(points, now, &mut timing.recent);
        timing.measure(revision, now);
        if timing.pending_report.is_some() && !self.streams.timing_diagnostics(s.view.peer) {
            timing.legacy_report(&mut self.streams, &s.view);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
