//! No playout timer. Only a fresh pair already in hand can spend a refresh
//! on its first picture; a burst never becomes a queue of pictures to replay.

use crate::{Frame, effective_hz};
use std::time::{Duration, Instant};

const MAX_BACKLOG: usize = 15;
const MAX_BEHIND: usize = 3;
const MAX_REFRESH: Duration = Duration::from_millis(20);

/// Reuse the packet list across wakes. An IDR supersedes the whole prefix.
/// Beyond even the sustained overload limit, stop retaining packets until an
/// IDR: decoding a long chain just to catch up would itself grow the backlog.
#[derive(Default)]
pub(super) struct Batch {
    pub frames: Vec<Frame>,
    submitted: usize,
    waiting: usize,
}

impl Batch {
    pub fn push(&mut self, frame: Frame) {
        self.submitted += 1;
        if frame.keyframe {
            self.frames.clear();
            self.waiting = 0;
        }
        self.waiting += 1;
        if self.waiting <= MAX_BACKLOG * MAX_BEHIND {
            self.frames.push(frame);
        } else {
            self.frames.clear();
        }
    }

    /// Returns the original input count and whether we must request an IDR.
    /// The caller drains `frames` before the next wake, keeping its capacity.
    pub fn finish(&mut self, behind: &mut usize) -> (usize, bool) {
        let submitted = std::mem::take(&mut self.submitted);
        let waiting = std::mem::take(&mut self.waiting);
        if waiting > MAX_BACKLOG {
            *behind += 1;
        } else {
            *behind = 0;
        }
        if *behind >= MAX_BEHIND || waiting > self.frames.len() {
            *behind = 0;
            self.frames.clear();
            return (submitted, true);
        }
        (submitted, false)
    }
}

/// The transform can produce zero, one or several pictures per input. Release
/// GPU samples as soon as they cannot win, including both predecessors when
/// a pair turns into a burst.
pub(super) enum Ready<T> {
    Empty,
    Single(T),
    Pair(T, T),
    Burst(T),
}

impl<T> Ready<T> {
    /// Number of pictures replaced before presentation.
    pub fn push(&mut self, picture: T, generation: u64, current: u64, burst: bool) -> u64 {
        if generation != current {
            return 1;
        }
        let (next, superseded) = match std::mem::replace(self, Self::Empty) {
            Self::Empty if burst => (Self::Burst(picture), 0),
            Self::Empty => (Self::Single(picture), 0),
            Self::Single(first) => (Self::Pair(first, picture), 0),
            Self::Pair(..) => (Self::Burst(picture), 2),
            Self::Burst(_) => (Self::Burst(picture), 1),
        };
        *self = next;
        superseded
    }

    /// Try the older picture at most once. A busy chain or an arrival while
    /// decoding supersedes it; an actual output error aborts the whole pass.
    pub fn select(
        self,
        more_waiting: bool,
        try_first: impl FnOnce(T, &T) -> anyhow::Result<bool>,
    ) -> anyhow::Result<Option<(T, bool)>> {
        let (latest, replaced) = match self {
            Self::Empty => return Ok(None),
            Self::Single(latest) | Self::Burst(latest) => (latest, false),
            Self::Pair(first, latest) => {
                let replaced = more_waiting || !try_first(first, &latest)?;
                (latest, replaced)
            }
        };
        Ok(Some((latest, replaced)))
    }
}

/// Changes of visibility, client size or monitor invalidate old measurements.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Target {
    pub visibility: u32,
    pub client: (u32, u32),
    pub hz: u32,
}

#[derive(Default)]
pub(super) struct Budget {
    last: Option<(Target, Instant, Duration)>,
}

impl Budget {
    pub fn reset(&mut self) {
        self.last = None;
    }

    /// Measure actual conversion + Present cost, not how long a picture
    /// spent waiting for its sibling. A slow swap also gates the next pair.
    pub fn swapped(&mut self, target: Target, started: Instant, finished: Instant) {
        self.last = Some((target, finished, finished.saturating_duration_since(started)));
    }

    pub fn allows(&self, target: Target, first: Instant, newest: Instant, rtp: (u32, u32), now: Instant) -> bool {
        let Some((previous, finished, cost)) = self.last else {
            return false;
        };
        let refresh = Duration::from_secs(1) / effective_hz(target.hz);
        let gap = now.saturating_duration_since(finished);
        let newest_age = now.saturating_duration_since(newest);
        // A delayed pair can arrive almost simultaneously and look young
        // on both clocks. If the separation cannot even cover the last swap,
        // send the newest directly instead of putting a vsync in front of it.
        if previous != target
            || newest.saturating_duration_since(first) <= cost
            || refresh > MAX_REFRESH
            || gap < refresh
            || gap >= Duration::from_millis(100)
            || cost > refresh / 2
            || newest_age > refresh - cost
        {
            return false;
        }
        let first_age = now.saturating_duration_since(first);
        if first_age <= refresh + refresh / 2 - cost {
            return true;
        }

        // Repair can release two normally spaced pictures together. At 60 fps
        // on 120 Hz the first is already two refreshes old, even with no local
        // queue. Only extend its deadline after two idle refreshes, and by at
        // most one refresh. Budget BOTH conversions and one optional scanout
        // for the newest within the shorter of two refreshes and one RTP step.
        let two = refresh * 2;
        if two > MAX_REFRESH || gap < two {
            return false;
        }
        let ticks = rtp.1.wrapping_sub(rtp.0);
        let cadence = Duration::from_nanos(u64::from(ticks) * 1_000_000_000 / 90_000);
        let room = cadence.min(two);
        cadence <= MAX_REFRESH && newest_age + cost * 2 + refresh <= room && first_age <= room + refresh / 2 - cost
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: Target = Target {
        visibility: 1,
        client: (2880, 1800),
        hz: 60,
    };

    #[test]
    fn only_a_timely_pair_gets_two_opportunities() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut budget = Budget::default();
        budget.swapped(TARGET, at(0), at(4));
        // Arrival age starts at the first packet, not completion or decode.
        for (first, second, replaced) in [(20, 27, false), (1, 27, true), (20, 10, true)] {
            let mut ready = Ready::Empty;
            assert_eq!(ready.push(at(first), 1, 1, false), 0);
            assert_eq!(ready.push(at(second), 1, 1, false), 0);
            let selected = ready
                .select(false, |older, newest| {
                    Ok(budget.allows(TARGET, older, *newest, (0, 1500), at(30)))
                })
                .unwrap();
            assert_eq!(selected, Some((at(second), replaced)));
        }
    }

    #[test]
    fn a_compressed_pair_does_not_queue_a_refresh_ahead_of_the_latest_picture() {
        let start = Instant::now();
        let us = |n| start + Duration::from_micros(n);
        let target = Target { hz: 120, ..TARGET };
        let mut budget = Budget::default();
        budget.swapped(target, us(0), us(2_478));
        for (delta, replaced) in [(0, true), (400, true), (2478, true), (3000, false), (6000, false)] {
            let ready = Ready::Pair(us(19_000 - delta), us(19_000));
            let selected = ready
                .select(false, |older, latest| {
                    Ok(budget.allows(target, older, *latest, (0, 1500), us(20_000)))
                })
                .unwrap();
            assert_eq!(selected, Some((us(19_000), replaced)));
        }
        assert!(!budget.allows(target, us(19_000), us(18_000), (0, 1500), us(20_000)));
    }

    #[test]
    fn a_coalesced_60_fps_pair_can_use_a_spare_120_hz_refresh() {
        let start = Instant::now();
        let us = |n| start + Duration::from_micros(n);
        let target = Target { hz: 120, ..TARGET };
        let mut budget = Budget::default();
        budget.swapped(target, us(0), us(2_478));
        // First packets one video frame apart, decoded together 1 ms after
        // the second arrives. The older picture alone exceeds 1.5 refreshes.
        let replaced = |rtp| {
            let ready = Ready::Pair(us(16_667), us(33_334));
            let (latest, replaced) = ready
                .select(false, |first, latest| {
                    Ok(budget.allows(target, first, *latest, rtp, us(34_334)))
                })
                .unwrap()
                .unwrap();
            assert_eq!(latest, us(33_334));
            replaced
        };
        assert!(!replaced((0, 1500)));
        assert!(!replaced((u32::MAX - 749, 750)), "normal 90 kHz wrap");
        assert!(replaced((0, 750)), "video already at panel rate");
        assert!(replaced((0, 0)), "duplicate timestamp");
        assert!(replaced((10, 9)), "backward timestamp");
        assert!(replaced((0, 9000)), "pause in the source");
    }

    #[test]
    fn recovering_the_older_picture_cannot_spend_the_newest_pictures_budget() {
        let now = Instant::now() + Duration::from_millis(40);
        let ago = |us| now - Duration::from_micros(us);
        let target = Target { hz: 120, ..TARGET };
        let allows = |idle, first, newest| {
            let mut budget = Budget::default();
            budget.swapped(target, ago(idle + 2_478), ago(idle));
            budget.allows(target, ago(first), ago(newest), (0, 1500), now)
        };
        // 120 Hz: 16.667 ms idle. At 2.478 ms per swap the newest can
        // already be 3.377 ms old and still fit both swaps and one scanout
        // in 16.667 ms. The older must finish within 2.5 refreshes.
        assert!(allows(16_667, 18_355, 3_377));
        assert!(!allows(16_666, 18_355, 3_377));
        assert!(!allows(16_667, 18_356, 3_377));
        assert!(!allows(16_667, 18_355, 3_378));
    }

    #[test]
    fn a_spare_refresh_requires_recent_visible_slack_on_this_target() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        let mut budget = Budget::default();
        let allows =
            |budget: &Budget, target, now: u64| budget.allows(target, at(now - 6), at(now - 2), (0, 1500), at(now));
        assert!(!allows(&budget, TARGET, 30));
        budget.swapped(TARGET, at(0), at(10));
        assert!(!allows(&budget, TARGET, 30), "recent swap was slow");
        budget.swapped(TARGET, at(10), at(13));
        assert!(!allows(&budget, TARGET, 25), "no spare refresh");
        assert!(allows(&budget, TARGET, 31));
        assert!(!allows(
            &budget,
            Target {
                visibility: 2,
                ..TARGET
            },
            31
        ));
        assert!(!allows(
            &budget,
            Target {
                client: (1920, 1200),
                ..TARGET
            },
            31
        ));
        assert!(!allows(&budget, TARGET, 160), "history expired");
        for (hz, allowed) in [(0, true), (30, false), (120, true), (240, false)] {
            let target = Target { hz, ..TARGET };
            assert!(!allows(&budget, target, 31), "monitor changed");
            budget.swapped(target, at(10), at(13));
            assert_eq!(allows(&budget, target, 31), allowed);
        }
        budget.swapped(TARGET, at(10), at(13));
        budget.reset();
        assert!(!allows(&budget, TARGET, 31));
    }

    #[test]
    fn a_busy_or_failing_chain_never_retries_or_claims_the_optional_picture() {
        let pair = || Ready::Pair(1, 2);
        assert_eq!(pair().select(false, |_, _| Ok(false)).unwrap(), Some((2, true)));
        let result = pair().select(false, |_, _| anyhow::bail!("device removed"));
        assert!(result.is_err());
        let latest = pair()
            .select(true, |_, _| panic!("another input already queued"))
            .unwrap();
        assert_eq!(latest, Some((2, true)));
    }

    #[test]
    fn multiple_decoder_outputs_collapse_bursts_and_fence_the_previous_idr() {
        // The old generation can emerge first during MF_E_NOTACCEPTING.
        let mut ready = Ready::Empty;
        assert_eq!(ready.push(1, 1, 2, false), 1);
        assert!(ready.select(false, |_, _| panic!()).unwrap().is_none());
        for (burst, count) in [(true, 2_u64), (false, 3), (false, 7), (true, 7)] {
            let mut ready = Ready::Empty;
            let mut replaced = 0;
            for id in 1..=count {
                replaced += ready.push(id, 2, 2, burst);
            }
            assert_eq!(replaced, count - 1);
            let latest = ready.select(false, |_, _| panic!("burst replay")).unwrap();
            assert_eq!(latest, Some((count, false)));
        }
    }

    #[test]
    fn backlog_jumps_only_to_an_idr_or_requests_one() {
        let start = Instant::now();
        let frame = |rtp_timestamp, keyframe| Frame {
            data: Vec::new(),
            rtp_timestamp,
            keyframe,
            width: 2880,
            height: 1800,
            first_packet: start,
            completed: start,
        };
        let mut batch = Batch::default();
        let mut behind = 0;
        for i in 0..60 {
            batch.push(frame(i, i == 10 || i == 58));
        }
        assert_eq!(batch.finish(&mut behind), (60, false));
        assert_eq!(
            batch.frames.drain(..).map(|f| f.rtp_timestamp).collect::<Vec<_>>(),
            [58, 59]
        );
        for i in 0..60 {
            batch.push(frame(i, false));
        }
        assert_eq!(batch.finish(&mut behind), (60, true));
        assert!(batch.frames.is_empty());
        for pass in 0..3 {
            for i in 0..16 {
                batch.push(frame(i, false));
            }
            assert_eq!(batch.finish(&mut behind), (16, pass == 2));
            assert_eq!(batch.frames.len(), if pass == 2 { 0 } else { 16 });
            batch.frames.clear();
        }
    }
}
