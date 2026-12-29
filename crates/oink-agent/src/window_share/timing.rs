//! Input → next fresh picture → actual presentation. This observes timing, not
//! pixel causality or scan-out. W0 never carries an input value or a position.
use super::*;
use crate::{
    display_clock_us,
    threads::input::display::{Stamp, Tap},
};
use serde::{Deserialize, Serialize};
use std::{cmp::Reverse, sync::OnceLock};

// Native monotonic clocks and RTP timestamps wrap independently. All comparisons
// are short, forward intervals in one clock; RTP is only an exact join key.
const LIVE: u32 = 3_000_000;
const NEXT_FRAME: u32 = 150_000;
const MAX_DELAY: u32 = 500_000;
const MAX_UNCERTAINTY: u32 = 8_000;
const MAX_HITS: usize = 48;
const MAX_POINTS: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "origin", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Hit {
    Viewer { rtp: u32, sequence: u64 },
    Source { rtp: u32, at_us: u32 },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Trace {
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
}

impl Trace {
    pub(crate) fn valid(&self) -> bool {
        match self {
            Self::Probe { .. } => true,
            Self::Frames { hits, .. } => {
                !hits.is_empty()
                    && hits.len() <= MAX_HITS
                    && !hits.iter().any(|hit| matches!(hit, Hit::Viewer { sequence: 0, .. }))
            }
            Self::Report { sample, .. } => {
                sample.revision != 0
                    && (1..=MAX_HITS as u32).contains(&sample.samples)
                    && sample.input_to_present_us <= MAX_DELAY
                    && sample.input_to_present_us > sample.uncertainty_us
                    && sample.uncertainty_us <= MAX_UNCERTAINTY
                    && (sample.source == WindowDirection::Viewer) == (sample.uncertainty_us == 0)
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Timing {
    tap: OnceLock<Arc<Tap>>,
    source: Source,
    viewer: Viewer,
    reading: Option<(Instant, InputLatency)>,
}

impl Timing {
    pub(super) fn sample(&self, revision: u64) -> Option<InputLatency> {
        self.reading
            .filter(|(until, s)| s.revision == revision && Instant::now() < *until)
            .map(|(_, s)| s)
    }

    fn record(&mut self, at_us: u32, now: u32, sample: InputLatency) {
        // Batch transport and IPC delay consume lifetime; a late result cannot
        // refresh an idle display or replace a more recent input.
        let Some(left) = LIVE.checked_sub(now.wrapping_sub(at_us)) else {
            return;
        };
        let until = Instant::now() + Duration::from_micros(u64::from(left));
        if self.reading.is_none_or(|(previous, _)| until >= previous) {
            self.reading = Some((until, sample));
        }
    }

    fn collect(&mut self, sender: &oink_video::Sender, revision: u64) {
        let Some(tap) = self.tap.get() else { return };
        // Drain pictures first so input arriving concurrently can still be
        // retained for a later frame. Native completions and local callbacks
        // are separate producers, not necessarily in timestamp order.
        sender.drain_presentations(&mut self.source.frames);
        self.source.inputs.extend(tap.drain());
        self.source.match_frames(revision, display_clock_us());
    }

    fn report(&mut self, revision: u64, now: u32) -> Option<Trace> {
        let (rtp, at_us, sample) = self.viewer.measure(revision, now)?;
        self.record(at_us, now, sample);
        Some(Trace::Report { rtp, sample })
    }
}

#[derive(Clone, Copy)]
struct Anchor {
    rtp: u32,
    input: Stamp,
}

#[derive(Default)]
struct Source {
    inputs: Vec<Stamp>,
    frames: Vec<CapturedPoint>,
    ready: VecDeque<Anchor>,
    issued: VecDeque<Anchor>,
    last_probe: Option<u32>,
}

impl Source {
    fn match_frames(&mut self, revision: u64, now: u32) {
        self.ready.retain(|a| now.wrapping_sub(a.input.at_us) < LIVE);
        self.issued.retain(|a| now.wrapping_sub(a.input.at_us) < LIVE);
        self.inputs.retain(|i| now.wrapping_sub(i.at_us) < LIVE);
        self.inputs.sort_unstable_by_key(|i| Reverse(now.wrapping_sub(i.at_us)));
        let mut used = 0;
        for frame in self.frames.drain(..) {
            let age = now.wrapping_sub(frame.captured_us);
            if frame.revision != revision || age >= LIVE {
                continue;
            }
            // Consume all prior inputs now, even if this picture never reaches
            // the viewer. Never substitute the next decoded or repeated frame.
            let mut selected = None;
            while let Some(input) = self.inputs.get(used).copied()
                && now.wrapping_sub(input.at_us) > age
            {
                used += 1;
                if selected.is_none()
                    && frame.captured_us.wrapping_sub(input.at_us) <= NEXT_FRAME
                    && self
                        .ready
                        .back()
                        .is_none_or(|a| input.at_us.wrapping_sub(a.input.at_us) >= 25_000)
                {
                    selected = Some(input);
                }
            }
            if let Some(input) = selected {
                if self.ready.len() == MAX_HITS {
                    self.ready.pop_front();
                }
                self.ready.push_back(Anchor {
                    rtp: frame.rtp_timestamp,
                    input,
                });
            }
        }
        self.inputs.drain(..used);
        self.inputs.retain(|i| now.wrapping_sub(i.at_us) <= NEXT_FRAME);
    }

    fn reply(&mut self, sent_us: u32, received_us: u32) -> Option<Trace> {
        if self.ready.is_empty() {
            return None;
        }
        let hits = self
            .ready
            .drain(..)
            .map(|a| {
                if self.issued.len() == MAX_HITS * 3 {
                    self.issued.pop_front();
                }
                self.issued.push_back(a);
                match a.input.sequence {
                    0 => Hit::Source {
                        rtp: a.rtp,
                        at_us: a.input.at_us,
                    },
                    sequence => Hit::Viewer { rtp: a.rtp, sequence },
                }
            })
            .collect();
        Some(Trace::Frames {
            sent_us,
            received_us,
            returned_us: display_clock_us(),
            hits,
        })
    }

    fn reported(&mut self, rtp: u32, sample: InputLatency, now: u32) -> Option<u32> {
        let index = self.issued.iter().position(|a| a.rtp == rtp)?;
        let anchor = self.issued[index];
        if (anchor.input.sequence == 0) != (sample.source == WindowDirection::Source)
            || now.wrapping_sub(anchor.input.at_us) >= LIVE
            || self
                .issued
                .iter()
                .take(index + 1)
                .filter(|a| (a.input.sequence == 0) == (anchor.input.sequence == 0))
                .count()
                < sample.samples as usize
        {
            return None;
        }
        self.issued.drain(..=index);
        Some(anchor.input.at_us)
    }
}

#[derive(Clone, Copy)]
struct Expected {
    rtp: u32,
    start: u32,
    uncertainty: u32,
}

// t1 and t4 are Windows QPC; t2 and t3 are Mac uptime. We need no signed
// absolute offset: at t3 the Windows clock lies in [t4 - network, t4].
// Bound asymmetry by half that interval, then allow for timestamp quantization
// and 500 ppm relative drift back to the input. Never reuse a calibration.
fn calibrated(t1: u32, t2: u32, t3: u32, t4: u32, input: u32) -> Option<(u32, u32)> {
    let elapsed = t4.wrapping_sub(t1);
    let age = t3.wrapping_sub(input);
    if elapsed > 50_000 || age >= LIVE {
        return None;
    }
    let network = elapsed.checked_sub(t3.wrapping_sub(t2))?;
    let uncertainty = network.div_ceil(2) + 1 + (age + elapsed).div_ceil(2000);
    if uncertainty > MAX_UNCERTAINTY {
        return None;
    }
    Some((t4.wrapping_sub(network / 2).wrapping_sub(age), uncertainty))
}

#[derive(Default)]
struct Viewer {
    probe: Option<u32>,
    inputs: VecDeque<Stamp>,
    expected: VecDeque<Expected>,
    presented: VecDeque<PresentedPoint>,
}

impl Viewer {
    fn refresh(&mut self, tap: &Tap) {
        self.inputs.extend(tap.drain());
        let now = display_clock_us();
        while self.inputs.len() > 8192 || self.inputs.front().is_some_and(|i| now.wrapping_sub(i.at_us) >= LIVE) {
            self.inputs.pop_front();
        }
        self.expected.retain(|e| now.wrapping_sub(e.start) < LIVE);
        self.presented.retain(|p| now.wrapping_sub(p.at_us) < LIVE);
    }

    fn frames(&mut self, sent: u32, received: u32, returned: u32, now: u32, hits: Vec<Hit>) {
        if self.probe != Some(sent) || now.wrapping_sub(sent) > MAX_DELAY {
            return;
        }
        self.probe = None;
        for hit in hits {
            let expected = match hit {
                Hit::Viewer { rtp, sequence } => {
                    let Ok(index) = self.inputs.binary_search_by_key(&sequence, |i| i.sequence) else {
                        continue;
                    };
                    let start = self.inputs[index].at_us;
                    self.inputs.drain(..=index);
                    Expected {
                        rtp,
                        start,
                        uncertainty: 0,
                    }
                }
                Hit::Source { rtp, at_us } => {
                    let Some((start, uncertainty)) = calibrated(sent, received, returned, now, at_us) else {
                        continue;
                    };
                    Expected {
                        rtp,
                        start,
                        uncertainty,
                    }
                }
            };
            if self.expected.len() == MAX_HITS * 3 {
                self.expected.pop_front();
            }
            self.expected.push_back(expected);
        }
    }

    fn points(&mut self, points: Vec<PresentedPoint>, now: u32) {
        for point in points {
            if now.wrapping_sub(point.at_us) >= LIVE {
                continue;
            }
            if self.presented.len() == MAX_POINTS {
                self.presented.pop_front();
            }
            self.presented.push_back(point);
        }
    }

    fn measure(&mut self, revision: u64, now: u32) -> Option<(u32, u32, InputLatency)> {
        // Either IPC or the W0 batch may arrive first. Find the newest matching
        // presentation and average only its input origin, never mixing clocks.
        let mut sum = 0u64;
        let mut count = 0;
        let mut worst = 0;
        let mut latest = None;
        for (index, expected) in self.expected.iter().enumerate().rev() {
            if now.wrapping_sub(expected.start) >= LIVE || (count > 0 && (worst == 0) != (expected.uncertainty == 0)) {
                continue;
            }
            let Some(point) = self.presented.iter().find(|p| p.rtp_timestamp == expected.rtp) else {
                continue;
            };
            let delay = point.at_us.wrapping_sub(expected.start);
            if delay <= expected.uncertainty || delay > MAX_DELAY {
                continue;
            }
            latest.get_or_insert((index, *expected));
            sum += u64::from(delay);
            count += 1;
            worst = worst.max(expected.uncertainty);
            if count == MAX_HITS as u32 {
                break;
            }
        }
        let (index, end) = latest?;
        self.expected.drain(..=index);
        let mean = ((sum + u64::from(count / 2)) / u64::from(count)) as u32;
        if mean <= worst {
            return None;
        }
        Some((
            end.rtp,
            end.start,
            InputLatency {
                revision,
                input_to_present_us: mean,
                samples: count,
                uncertainty_us: worst,
                source: if worst == 0 {
                    WindowDirection::Viewer
                } else {
                    WindowDirection::Source
                },
            },
        ))
    }
}

fn active(s: &Session) -> bool {
    let v = &s.view;
    v.display
        && !s.recovery.pending()
        && v.state == WindowState::Ready
        && !s.resizing
        && v.error.is_none()
        && v.geometry.rtp_timestamp.is_some()
        && v.workspace
            .as_ref()
            .is_some_and(|w| w.visible && w.enhanced && w.transport_epoch != 0)
        && match v.direction {
            WindowDirection::Viewer => cfg!(windows),
            WindowDirection::Source => cfg!(target_os = "macos") && s.sender.is_some(),
        }
}

fn send(streams: &mut WindowStreams, view: &WindowSession, trace: Trace) {
    let _ = streams.send(
        view.peer,
        &Action::Trace {
            id: view.id.clone(),
            revision: view.geometry.revision,
            trace,
        },
    );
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
        let Some(tap) = s.timing.tap.get() else { return };
        if lock(&self.handle.snapshot).input_blocked(&s.view.id) {
            return;
        }
        if let Some(sender) = &s.sender {
            s.timing.collect(sender, s.view.geometry.revision);
        } else {
            s.timing.viewer.refresh(tap);
            let sent_us = display_clock_us();
            s.timing.viewer.probe = Some(sent_us);
            send(&mut self.streams, &s.view, Trace::Probe { sent_us });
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
        let Some(tap) = s.timing.tap.get() else { return };
        if lock(&self.handle.snapshot).input_blocked(id) {
            return;
        }
        let response = match (s.view.direction, trace) {
            (WindowDirection::Source, Trace::Probe { sent_us }) => {
                if s.timing
                    .source
                    .last_probe
                    .is_some_and(|last| now.wrapping_sub(last) < 250_000)
                {
                    return;
                }
                s.timing.source.last_probe = Some(now);
                let Some(sender) = &s.sender else { return };
                s.timing.collect(sender, revision);
                s.timing.source.reply(sent_us, now)
            }
            (
                WindowDirection::Viewer,
                Trace::Frames {
                    sent_us,
                    received_us,
                    returned_us,
                    hits,
                },
            ) => {
                s.timing.viewer.refresh(tap);
                s.timing.viewer.frames(sent_us, received_us, returned_us, now, hits);
                s.timing.report(revision, now)
            }
            (WindowDirection::Source, Trace::Report { rtp, sample }) if sample.revision == revision => {
                if let Some(at_us) = s.timing.source.reported(rtp, sample, now) {
                    s.timing.record(at_us, now, sample);
                }
                None
            }
            _ => None,
        };
        if let Some(trace) = response {
            send(&mut self.streams, &s.view, trace);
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
        let now = display_clock_us();
        s.timing.viewer.points(points, now);
        if let Some(trace) = s.timing.report(revision, now) {
            send(&mut self.streams, &s.view, trace);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picture(rtp_timestamp: u32, captured_us: u32) -> CapturedPoint {
        CapturedPoint {
            revision: 3,
            rtp_timestamp,
            captured_us,
        }
    }

    #[test]
    fn viewer_input_joins_native_delivery_and_first_fresh_rtp_across_both_clock_wraps() {
        let mut source = Source::default();
        source.inputs.push(Stamp {
            sequence: 13,
            at_us: u32::MAX - 500,
        });
        source.frames.extend([
            picture(91, u32::MAX - 600),
            picture(92, u32::MAX - 500),
            CapturedPoint {
                revision: 2,
                ..picture(93, u32::MAX - 10)
            },
            picture(94, 100),
            picture(95, 16_000),
        ]);
        source.match_frames(3, 20_000);
        let Some(Trace::Frames { hits, .. }) = source.reply(30_000, 21_000) else {
            panic!()
        };
        assert_eq!(hits, [Hit::Viewer { rtp: 94, sequence: 13 }]);
        let mut viewer = Viewer {
            probe: Some(30_000),
            ..Default::default()
        };
        viewer.inputs.extend([
            Stamp {
                sequence: 12,
                at_us: u32::MAX - 18_999,
            },
            Stamp {
                sequence: 13,
                at_us: u32::MAX - 12_999,
            },
        ]);
        // No amount of poor clock synchronization changes the QPC interval.
        viewer.frames(30_000, 21_000, 21_050, 100_000, hits);
        viewer.points(
            vec![PresentedPoint {
                rtp_timestamp: 95,
                at_us: 29_000,
            }],
            100_000,
        );
        assert!(viewer.measure(3, 100_000).is_none());
        viewer.points(
            vec![PresentedPoint {
                rtp_timestamp: 94,
                at_us: 13_000,
            }],
            110_000,
        );
        let (rtp, _, sample) = viewer.measure(3, 110_000).unwrap();
        assert_eq!(
            sample,
            InputLatency {
                revision: 3,
                source: WindowDirection::Viewer,
                samples: 1,
                input_to_present_us: 26_000,
                uncertainty_us: 0
            }
        );
        assert!(viewer.measure(3, 110_000).is_none());
        assert_eq!(source.reported(rtp, sample, 90_000), Some(u32::MAX - 500));
        assert!(source.reported(rtp, sample, 90_000).is_none());
    }

    #[test]
    fn mac_input_uses_four_stamps_and_reports_asymmetry_even_when_ipc_arrives_first() {
        // 6 ms total, 2 ms spent by the respondent: 4 ms of path uncertainty.
        // Windows t3 is 104 ms; Mac t3 is 1 ms just after wrap.
        let mut viewer = Viewer {
            probe: Some(100_000),
            ..Default::default()
        };
        viewer.points(
            vec![PresentedPoint {
                rtp_timestamp: 0,
                at_us: 95_000,
            }],
            99_000,
        );
        let hit = Hit::Source {
            rtp: 0,
            at_us: 1_000u32.wrapping_sub(40_000),
        };
        viewer.frames(100_000, 1_000u32.wrapping_sub(2_000), 1_000, 106_000, vec![hit]);
        let (_, start, sample) = viewer.measure(3, 106_000).unwrap();
        assert_eq!(start, 64_000);
        assert_eq!(sample.input_to_present_us, 31_000);
        assert_eq!(sample.source, WindowDirection::Source);
        assert!((2_000..2_100).contains(&sample.uncertainty_us));
        assert!(calibrated(100, 700, 2_000, 800, 600).is_none());
        assert!(calibrated(100, 700, 701, 40_000, 600).is_none());
        assert!(calibrated(100, 700, 701, 800, 701u32.wrapping_sub(LIVE)).is_none());
    }

    #[test]
    fn no_sample_for_idle_gaps_unmatched_sequences_old_probes_or_stale_presentations() {
        let mut source = Source::default();
        source.inputs.push(Stamp {
            sequence: 0,
            at_us: 100,
        });
        source.frames.push(picture(17, 500_000));
        source.match_frames(3, 501_000);
        assert!(source.reply(1, 501_001).is_none());
        let mut viewer = Viewer {
            probe: Some(50_000),
            ..Default::default()
        };
        viewer.inputs.push_back(Stamp {
            sequence: 7,
            at_us: 2_000,
        });
        viewer.points(
            vec![PresentedPoint {
                rtp_timestamp: 1,
                at_us: 45_000,
            }],
            50_001,
        );
        viewer.frames(49_000, 100, 200, 50_010, vec![Hit::Viewer { rtp: 1, sequence: 7 }]);
        assert!(viewer.measure(3, 50_010).is_none());
        viewer.frames(
            50_000,
            100,
            200,
            50_100,
            vec![Hit::Viewer { rtp: 1, sequence: 5 }, Hit::Viewer { rtp: 2, sequence: 7 }],
        );
        assert!(viewer.measure(3, 50_100).is_none());
        viewer.points(
            vec![PresentedPoint {
                rtp_timestamp: 2,
                at_us: 36_000,
            }],
            LIVE + 50_000,
        );
        assert!(viewer.measure(3, LIVE + 50_000).is_none());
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
        timing.record(10, LIVE + 10, sample);
        assert!(timing.sample(3).is_none());
        timing.record(200_000, 400_000, sample);
        timing.record(
            10,
            400_000,
            InputLatency {
                input_to_present_us: 9_000,
                ..sample
            },
        );
        assert_eq!(timing.sample(3), Some(sample));
        assert!(timing.sample(4).is_none());
    }

    #[test]
    fn trace_is_bounded_and_has_no_untyped_payload() {
        let hit = Hit::Viewer { rtp: 99, sequence: 1 };
        let trace = Trace::Frames {
            sent_us: 0,
            received_us: 1,
            returned_us: 2,
            hits: vec![hit; MAX_HITS + 1],
        };
        assert!(!trace.valid());
        assert!(serde_json::from_str::<Trace>(r#"{"kind":"frames","sent_us":1,"received_us":2,"returned_us":3,"hits":[{"origin":"viewer","rtp":1,"sequence":3,"x":12}]}"#).is_err());
    }
}
