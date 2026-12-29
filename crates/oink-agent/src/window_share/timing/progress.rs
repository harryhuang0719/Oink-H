//! The two endpoints publish observations, never a peer-supplied stage or latency.
//! No event type, cursor position or keyboard state crosses this boundary.
use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SourceProgress {
    pub mac_inputs: Option<u32>,
    pub delivered_inputs: u32,
    pub fresh_frames: u32,
    pub anchors: u32,
    pub outside: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ViewerProgress {
    pub windows_inputs: Option<u32>,
    pub presented_frames: u32,
    pub matched_samples: u32,
    pub outside: bool,
    pub inside: bool,
    pub clock_uncertain: bool,
    pub unmatched: bool,
}

// Bounds also cover several drains after a stalled owner. A counter is never
// used as a length, a clock calibration or evidence that a report is genuine.
const MAX_INPUTS: u32 = 131_072;
const MAX_PICTURES: u32 = MAX_VIDEO_FPS * 8;

impl SourceProgress {
    pub(super) fn valid(self) -> bool {
        self.mac_inputs.unwrap_or_default() <= MAX_INPUTS
            && self.delivered_inputs <= MAX_INPUTS
            && self.fresh_frames <= MAX_PICTURES
            && self.anchors <= self.fresh_frames
    }
}

impl ViewerProgress {
    pub(super) fn valid(self) -> bool {
        self.windows_inputs.unwrap_or_default() <= MAX_INPUTS
            && self.presented_frames <= MAX_PICTURES
            && self.matched_samples <= MAX_PICTURES
    }
}

// Keep a short rolling window, not a session history. Bucket exclusively by
// local monotonic age; dividing the raw u32 clock into slots breaks on wrap.
const SLOTS: usize = 12;
const SLOT: u32 = LIVE / SLOTS as u32;

#[derive(Clone, Copy, Default)]
pub(super) struct Counts {
    pub inputs: u32,
    pub delivered: u32,
    pub pictures: u32,
    pub anchors: u32,
    pub matched: u32,
    pub inside: bool,
    pub outside: bool,
    pub unmatched: bool,
}

#[derive(Default)]
pub(super) struct Recent {
    head: Option<u32>,
    buckets: [Counts; SLOTS],
}

impl Recent {
    pub fn advance(&mut self, now: u32) {
        let head = self.head.get_or_insert(now);
        let elapsed = now.wrapping_sub(*head);
        let slots = (elapsed / SLOT) as usize;
        if slots > 0 {
            if slots < SLOTS {
                self.buckets.rotate_right(slots);
            }
            self.buckets[..slots.min(SLOTS)].fill(Counts::default());
            *head = now.wrapping_sub(elapsed % SLOT);
        }
    }

    /// Caller has already checked the age in the local clock. A partial oldest
    /// bucket is retired early rather than stretching the input's lifetime.
    pub fn at(&mut self, at_us: u32) -> &mut Counts {
        let before = self.head.unwrap().wrapping_sub(at_us);
        let slot = if before >= 1 << 31 {
            0
        } else {
            before.div_ceil(SLOT) as usize
        };
        &mut self.buckets[slot.min(SLOTS - 1)]
    }

    pub fn activity(&mut self, tap: &Tap) {
        let (inside, outside) = tap.activity();
        self.buckets[0].inside |= inside;
        self.buckets[0].outside |= outside;
    }

    fn counts(&self, now: u32) -> Counts {
        let old = (now.wrapping_sub(self.head.unwrap_or(now)) / SLOT) as usize;
        let mut total = Counts::default();
        for c in self.buckets.iter().take(SLOTS.saturating_sub(old)) {
            total.inputs += c.inputs;
            total.delivered += c.delivered;
            total.pictures += c.pictures;
            total.anchors += c.anchors;
            total.matched += c.matched;
            total.inside |= c.inside;
            total.outside |= c.outside;
            total.unmatched |= c.unmatched;
        }
        total
    }

    pub fn source(&self, now: u32, observing: bool) -> SourceProgress {
        let counts = self.counts(now);
        SourceProgress {
            mac_inputs: observing.then_some(counts.inputs.min(MAX_INPUTS)),
            delivered_inputs: counts.delivered.min(MAX_INPUTS),
            fresh_frames: counts.pictures.min(MAX_PICTURES),
            anchors: counts.anchors.min(MAX_PICTURES),
            outside: counts.outside,
        }
    }

    pub fn viewer(&self, now: u32, observing: bool, clock_uncertain: bool) -> ViewerProgress {
        let counts = self.counts(now);
        ViewerProgress {
            windows_inputs: observing.then_some(counts.inputs.min(MAX_INPUTS)),
            presented_frames: counts.pictures.min(MAX_PICTURES),
            matched_samples: counts.matched.min(MAX_PICTURES),
            outside: counts.outside,
            inside: counts.inside,
            clock_uncertain,
            unmatched: counts.unmatched,
        }
    }
}

pub(super) fn diagnostics(
    revision: u64,
    anchored: bool,
    reading: bool,
    source: Option<SourceProgress>,
    viewer: Option<ViewerProgress>,
) -> TimingDiagnostics {
    use TimingStage::*;
    let mac_inputs = source.and_then(|s| s.mac_inputs);
    let windows_inputs = viewer.and_then(|v| v.windows_inputs);
    let local = mac_inputs.is_some_and(|n| n > 0);
    let routed = windows_inputs.is_some_and(|n| n > 0);
    let stage = if !anchored {
        WaitingAnchor
    } else if reading {
        Measuring
    } else if !local && !routed && viewer.is_some_and(|v| v.inside) {
        WaitingDelivery
    } else if !local && !routed && (viewer.is_some_and(|v| v.outside) || source.is_some_and(|s| s.outside)) {
        OutsideDisplay
    } else if source.is_none() || viewer.is_none() {
        WaitingPeer
    } else if !local && !routed {
        if mac_inputs.is_some() && windows_inputs.is_some() {
            WaitingInput
        } else {
            WaitingPeer
        }
    } else if !local && source.is_some_and(|s| s.delivered_inputs == 0) {
        WaitingDelivery
    } else if source.is_some_and(|s| s.anchors == 0) {
        WaitingCapture
    } else if local && viewer.is_some_and(|v| v.clock_uncertain) {
        ClockUncertain
    } else if viewer.is_some_and(|v| v.unmatched) {
        Unmatched
    } else {
        WaitingPresentation
    };
    TimingDiagnostics {
        revision,
        stage,
        mac_inputs,
        windows_inputs,
        delivered_inputs: source.map(|s| s.delivered_inputs),
        fresh_frames: source.map(|s| s.fresh_frames),
        presented_frames: viewer.map(|v| v.presented_frames),
        matched_samples: viewer.map(|v| v.matched_samples),
    }
}
