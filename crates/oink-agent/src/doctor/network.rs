use super::*;
use oink_network::link::LinkId;
use std::collections::BTreeMap;

const HEARTBEAT_LIFETIME: Duration = Duration::from_secs(3);
const CONTIGUOUS: Duration = Duration::from_millis(2500);
const SLOW_RTT_MS: f64 = 80.0;
const JITTER_MS: f64 = 20.0;
const LOSS_PERCENT: f64 = 2.0;

#[derive(Clone, Copy)]
struct Point {
    at: Instant,
    route: (LinkId, u64),
    heartbeat: Option<(Instant, Duration)>,
    packets: Option<(u64, u64)>,
}

impl Point {
    fn read(link: &LinkEntry, at: Instant) -> Self {
        Self {
            at,
            route: (link.link, link.route_revision),
            heartbeat: link.rtt_measured_at.zip(link.rtt),
            // A relay's physical QUIC counters are not end-to-end counters.
            packets: (link.path == LinkPath::Direct).then_some((link.sent_packets, link.lost_packets)),
        }
    }
}

#[derive(Default)]
struct Trail {
    boot: [u8; 16],
    points: VecDeque<Point>,
}

#[derive(Default)]
pub(super) struct History {
    scope: Option<Scope>,
    peers: BTreeMap<usize, Trail>,
}

impl History {
    pub(super) fn expire(&mut self, scope: Scope, paused: bool, now: Instant) {
        if self.scope.replace(scope) != Some(scope) || paused {
            self.peers.clear();
        } else {
            self.peers.retain(|_, trail| {
                while trail.points.front().is_some_and(|p| !fresh(now, p.at, WINDOW)) {
                    trail.points.pop_front();
                }
                !trail.points.is_empty()
            });
        }
    }

    pub(super) fn record(&mut self, index: usize, link: &LinkEntry, now: Instant) {
        let trail = self.peers.entry(index).or_default();
        if trail.boot != link.peer_boot.nonce {
            trail.boot = link.peer_boot.nonce;
            trail.points.clear();
        }
        push(&mut trail.points, Point::read(link, now));
    }

    pub(super) fn report(&self, scope: Scope, index: usize, link: Option<&LinkEntry>, now: Instant) -> Finding {
        let trail = self
            .peers
            .get(&index)
            .filter(|t| self.scope == Some(scope) && link.is_none_or(|l| l.peer_boot.nonce == t.boot));
        let history = trail
            .into_iter()
            .flat_map(|t| t.points.iter().copied())
            .filter(|p| fresh(now, p.at, WINDOW));
        // Include a just-arrived Pong without writing to the ring on repeated UI reads.
        let current = link.map(|l| Point::read(l, now));
        analyze(history.chain(current), current, now)
    }
}

fn analyze(points: impl Iterator<Item = Point>, current: Option<Point>, now: Instant) -> Finding {
    use MetricKind as M;
    use Statistic::*;
    let mut result = Finding::empty(Stage::Network, Unknown);
    let mut last: Option<Point> = None;
    let mut pong: Option<(Instant, f64)> = None;
    let mut contiguous = 0;
    let mut reconnects = 0;
    let mut sent = 0u128;
    let mut lost = 0u128;
    for point in points {
        if let Some(prev) = last.replace(point) {
            if prev.route != point.route {
                // Never carry traffic or jitter from another physical route
                // into the current path. A route revision alone is not a reconnect.
                reconnects += u32::from(prev.route.0 != point.route.0);
                result = Finding::empty(Stage::Network, Unknown);
                pong = None;
                contiguous = 0;
                (sent, lost) = (0, 0);
            } else if fresh(point.at, prev.at, CONTIGUOUS)
                && let (Some((s, l)), Some((before_s, before_l))) = (point.packets, prev.packets)
                && s >= before_s
                && l >= before_l
            {
                sent += u128::from(s - before_s);
                lost += u128::from(l - before_l);
            }
        }
        let Some((at, duration)) = point.heartbeat else {
            continue;
        };
        if !fresh(now, at, WINDOW) || !fresh(point.at, at, HEARTBEAT_LIFETIME) || pong.is_some_and(|(p, _)| p >= at) {
            continue;
        }
        let ms = duration.as_secs_f64() * 1000.0;
        result.observe(now, at, 1);
        result.metric(M::Rtt, Latest, ms);
        result.metric(M::Rtt, Max, ms);
        if ms >= SLOW_RTT_MS {
            result.flag(Reason::HighRtt);
        }
        // Jitter here means peak absolute change between neighbouring
        // measured Pongs, not a comparison across sleep or missed ticks.
        if let Some((_, previous)) = pong.replace((at, ms)).filter(|(p, _)| fresh(at, *p, CONTIGUOUS)) {
            let jitter = (ms - previous).abs();
            result.metric(M::Jitter, Max, jitter);
            if jitter >= JITTER_MS {
                result.flag(Reason::Jitter);
            }
        } else {
            contiguous = 0;
        }
        contiguous += 1;
    }
    if reconnects > 0 {
        result.metric(M::Reconnects, Total, f64::from(reconnects));
        result.flag(Reason::Reconnect);
    }
    // QUIC may declare losses after the send interval. Never divide an
    // unrepresentative handful of control packets, or a counter reset.
    if sent >= 40 && lost <= sent {
        let pct = lost as f64 * 100.0 / sent as f64;
        result.metric(M::Loss, Total, pct);
        if lost >= 2 && pct >= LOSS_PERCENT {
            result.flag(Reason::Loss);
        }
    }
    let live = current
        .and_then(|p| p.heartbeat)
        .is_some_and(|(at, _)| fresh(now, at, HEARTBEAT_LIFETIME));
    if !live {
        if !result.metrics.is_empty() || current.is_some_and(|p| p.heartbeat.is_some()) {
            result.status = Status::Stale;
        }
        result.reasons.clear();
    } else if reconnects > 0 && contiguous < 3 {
        result.status = Status::Warning;
        result.reasons.retain(|r| *r == Reason::Reconnect);
    } else {
        result.finish(HEARTBEAT_LIFETIME, contiguous >= 3);
    }
    result
}
