use super::*;
use oink_foundation::window_share::{DisplayPace, EncoderSample, InputLatency, ViewerSample};
use oink_network::link::LinkId;

mod analysis;

const REPORT_LIFETIME: Duration = Duration::from_secs(5);
const MATCH_LIFETIME: Duration = Duration::from_secs(3);

pub(crate) struct Observation {
    pub opened: Instant,
    pub epoch: u32,
    pub revision: u64,
    pub encoder: Option<(Instant, EncoderSample)>,
    pub viewer: Option<(Instant, ViewerSample)>,
    pub matched: Option<(Instant, InputLatency)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stream {
    scope: Scope,
    index: usize,
    boot: [u8; 16],
    link: LinkId,
    opened: Instant,
    epoch: u32,
    revision: u64,
}

// There is one active display owner. Keep only its current generation. The
// local opening time distinguishes two sessions without retaining an id.
#[derive(Default)]
pub(super) struct History {
    stream: Option<Stream>,
    encoder: VecDeque<(Instant, EncoderSample)>,
    viewer: VecDeque<(Instant, ViewerSample)>,
    matched: VecDeque<(Instant, InputLatency)>,
}

fn append<T>(trail: &mut VecDeque<(Instant, T)>, reading: Option<(Instant, T)>, now: Instant, lifetime: Duration) {
    if let Some((at, value)) = reading
        && fresh(now, at, lifetime)
        && trail.back().is_none_or(|(previous, _)| *previous < at)
    {
        push(trail, (at, value));
    }
}

fn trim<T>(trail: &mut VecDeque<(Instant, T)>, now: Instant) {
    while trail.front().is_some_and(|(at, _)| !fresh(now, *at, WINDOW)) {
        trail.pop_front();
    }
}

impl History {
    pub(super) fn expire(&mut self, scope: Scope, paused: bool, now: Instant) {
        let Some(stream) = self.stream else { return };
        if scope != stream.scope || paused {
            *self = Self::default();
            return;
        }
        trim(&mut self.encoder, now);
        trim(&mut self.viewer, now);
        trim(&mut self.matched, now);
        if self.encoder.is_empty() && self.viewer.is_empty() && self.matched.is_empty() {
            self.stream = None;
        }
    }

    pub(super) fn record(&mut self, scope: Scope, index: usize, link: &LinkEntry, now: Instant, sample: Observation) {
        let stream = Stream {
            scope,
            index,
            boot: link.peer_boot.nonce,
            link: link.link,
            opened: sample.opened,
            epoch: sample.epoch,
            revision: sample.revision,
        };
        if self.stream.replace(stream) != Some(stream) {
            self.encoder.clear();
            self.viewer.clear();
            self.matched.clear();
        }
        let current = |at, revision| at >= stream.opened && revision == stream.revision;
        append(
            &mut self.encoder,
            sample.encoder.filter(|(at, s)| current(*at, s.revision)),
            now,
            REPORT_LIFETIME,
        );
        append(
            &mut self.viewer,
            sample.viewer.filter(|(at, s)| current(*at, s.revision)),
            now,
            REPORT_LIFETIME,
        );
        append(
            &mut self.matched,
            sample.matched.filter(|(at, s)| current(*at, s.revision)),
            now,
            MATCH_LIFETIME,
        );
    }

    pub(super) fn report(&self, scope: Scope, index: usize, link: Option<&LinkEntry>, now: Instant) -> Vec<Finding> {
        let Some(stream) = self.stream.filter(|s| s.scope == scope && s.index == index) else {
            return empty(Unknown);
        };
        if link.is_some_and(|l| l.peer_boot.nonce != stream.boot || l.link != stream.link) {
            return empty(Unknown);
        }
        let mut findings = self.analyze(now);
        if link.is_none() {
            for row in &mut findings {
                if row.age_ms.is_some() {
                    row.status = Status::Stale;
                    row.reasons.clear();
                }
            }
        }
        findings
    }
}

pub(super) fn empty(status: Status) -> Vec<Finding> {
    use Stage::*;
    [Capture, Encode, Send, Receive, Decode, Present, InputToPresent]
        .into_iter()
        .map(|stage| Finding::empty(stage, status))
        .collect()
}

pub(crate) fn sample_display(node: &Node, peer: DeviceId, active: LinkId, now: Instant, sample: Observation) {
    let (Some(group), Some(links)) = (node.inner.group.get(), node.inner.links.get()) else {
        return;
    };
    let state = group.applied();
    let Some(index) = slot(&state, peer) else { return };
    let table = links.links();
    let Some(link) = table
        .by_peer(peer)
        .filter(|l| ready(l) && l.link == active && l.path == LinkPath::Direct)
    else {
        return;
    };
    let Ok(controls) = node.inner.controls.try_lock() else {
        return;
    };
    if controls.pause.paused() || state.paused || state.emergency {
        return;
    }
    let revision = controls.pause.revision();
    drop(controls);
    let scope = Scope::new(&state, revision);
    if let Ok(mut history) = node.inner.doctor.display.try_lock() {
        history.record(scope, index, link, now, sample);
    }
}
