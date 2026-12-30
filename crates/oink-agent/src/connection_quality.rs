//! Source-clocked RTT history; no UI subscription owns measurement state.

use crate::api::{ConnectionQuality, LinkKind, PeerQuality, QualitySample};
use oink_foundation::{DeviceId, GroupId};
use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;
use std::time::Instant;

// Five minutes of source-clocked, one-second RTT samples.
const WINDOW_MS: u64 = 300_000;
const SLOTS: usize = 300;

pub(crate) fn now_ms_at(now: Instant) -> u64 {
    static ORIGIN: OnceLock<Instant> = OnceLock::new();
    now.saturating_duration_since(*ORIGIN.get_or_init(|| now)).as_secs() * 1000
}

#[derive(Debug, Default)]
pub(crate) struct History {
    roster: Option<(GroupId, [u8; 32])>,
    peers: HashMap<DeviceId, VecDeque<QualitySample>>,
    /// Only online peers have a current name and route.
    metadata: HashMap<DeviceId, (String, LinkKind)>,
    sampled_at_ms: u64,
    revision: u64,
}
impl History {
    pub(crate) fn bind_roster(&mut self, group: GroupId, digest: [u8; 32]) {
        if self.roster != Some((group, digest)) {
            self.peers.clear();
            self.metadata.clear();
            self.roster = Some((group, digest));
        }
    }

    pub fn record(&mut self, at_ms: u64, peers: impl IntoIterator<Item = (DeviceId, String, LinkKind, Option<f64>)>) {
        self.metadata.clear();
        for (peer, name, path, rtt_ms) in peers {
            self.metadata.insert(peer, (name, path));
            let samples = self.peers.entry(peer).or_default();
            // Samples are appended in source-clock order. Only the expired
            // prefix can fall outside the window, even after a long sleep.
            while samples
                .front()
                .is_some_and(|s| at_ms.saturating_sub(s.at_ms) >= WINDOW_MS)
            {
                samples.pop_front();
            }
            if samples.len() >= SLOTS {
                samples.pop_front();
            }
            samples.push_back(QualitySample {
                at_ms,
                rtt_ms: rtt_ms.filter(|v| v.is_finite() && *v >= 0.),
            });
        }
        // A radio gap is not a removal. Keep only per-device time/value samples
        // for the same roster, without publishing an offline path or backfilling.
        self.peers.retain(|peer, samples| {
            self.metadata.contains_key(peer)
                || self.roster.is_some()
                    && samples
                        .back()
                        .is_some_and(|s| at_ms.saturating_sub(s.at_ms) < WINDOW_MS)
        });
        self.sampled_at_ms = at_ms;
        self.revision += 1;
    }
    /// Status only needs the raw samples, not two sorted percentile windows
    /// and the full UI view for every peer.
    pub(crate) fn rtt_history_ms(&self, peer: DeviceId, at_ms: u64) -> Vec<f64> {
        if !self.metadata.contains_key(&peer) {
            return Vec::new();
        }
        let samples = &self.peers[&peer];
        let mut result = Vec::with_capacity(samples.len());
        result.extend(
            samples
                .iter()
                .filter(|s| at_ms.saturating_sub(s.at_ms) < WINDOW_MS)
                .filter_map(|s| s.rtt_ms),
        );
        result
    }

    #[cfg(any(target_os = "macos", test))]
    pub(crate) fn slow_samples(&self, peer: DeviceId, at_ms: u64) -> Option<(usize, usize)> {
        self.metadata.get(&peer)?;
        let history = &self.peers[&peer];
        let last = history.back()?;
        if last.rtt_ms.is_none() || at_ms.saturating_sub(last.at_ms) > 2_000 {
            return None;
        }
        let mut slow = 0;
        let mut count = 0;
        for rtt in history
            .iter()
            .rev()
            .take_while(|s| at_ms.saturating_sub(s.at_ms) < 60_000)
            .filter_map(|s| s.rtt_ms)
        {
            count += 1;
            slow += usize::from(rtt > crate::device_cards::Signal::SLOW_RTT_MS);
        }
        (count >= 5).then_some((slow, count))
    }

    pub fn view(&self, at_ms: u64) -> ConnectionQuality {
        let mut peers: Vec<_> = self
            .metadata
            .iter()
            .map(|(peer, (name, path))| {
                let samples: Vec<_> = self.peers[peer]
                    .iter()
                    .filter(|s| at_ms.saturating_sub(s.at_ms) < WINDOW_MS)
                    .cloned()
                    .collect();
                let stats = |window_ms| {
                    let mut values: Vec<_> = samples
                        .iter()
                        .filter(|s| at_ms.saturating_sub(s.at_ms) < window_ms)
                        .filter_map(|s| s.rtt_ms)
                        .collect();
                    values.sort_by(f64::total_cmp);
                    // Nearest rank over raw finite points, never bucket maxima.
                    let percentile = |p: usize| values.get((values.len() * p).div_ceil(100).saturating_sub(1)).copied();
                    crate::api::LatencyWindowStats {
                        p50_ms: percentile(50),
                        p90_ms: percentile(90),
                        p99_ms: percentile(99),
                        max_ms: values.last().copied(),
                    }
                };
                let minute = stats(60_000);
                PeerQuality {
                    stats_5m: stats(WINDOW_MS),
                    device: (*peer).into(),
                    name: name.clone(),
                    path: path.clone(),
                    current_ms: samples
                        .last()
                        .filter(|s| at_ms.saturating_sub(s.at_ms) < 2_000)
                        .and_then(|s| s.rtt_ms),
                    p50_ms: minute.p50_ms,
                    p90_ms: minute.p90_ms,
                    p99_ms: minute.p99_ms,
                    max_ms: minute.max_ms,
                    samples,
                }
            })
            .collect();
        peers.sort_by_key(|a| a.device.0);
        ConnectionQuality {
            revision: self.revision,
            sampled_at_ms: at_ms.max(self.sampled_at_ms),
            peers,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oink_foundation::DeviceId;

    #[test]
    fn nearest_rank_percentiles_cover_both_raw_rtt_windows() {
        let peer = DeviceId([2; 32]);
        let mut history = History::default();
        for second in 1..=100 {
            history.record(
                second * 1000,
                [(peer, "Peer".into(), crate::api::LinkKind::Direct, Some(second as f64))],
            );
        }
        let view = history.view(100_000);
        let row = &view.peers[0];
        assert_eq!(row.samples.len(), 100);
        assert_eq!(
            (row.stats_5m.p50_ms, row.stats_5m.p90_ms, row.stats_5m.p99_ms),
            (Some(50.), Some(90.), Some(99.))
        );
        assert_eq!(
            (row.current_ms, row.p50_ms, row.p90_ms, row.p99_ms, row.max_ms),
            (Some(100.), Some(70.), Some(94.), Some(100.), Some(100.))
        );
        assert!(history.view(400_000).peers[0].samples.is_empty());
    }

    #[test]
    fn missing_rtt_is_a_gap_not_zero_and_leaving_removes_peer_history() {
        let peer = DeviceId([2; 32]);
        let mut history = History::default();
        history.record(1000, [(peer, "Peer".into(), crate::api::LinkKind::Direct, Some(4.))]);
        history.record(2000, [(peer, "Peer".into(), crate::api::LinkKind::Direct, None)]);
        let view = history.view(2000);
        assert_eq!(view.peers[0].current_ms, None);
        assert_eq!(view.peers[0].p50_ms, Some(4.));
        history.record(3000, []);
        assert!(history.view(3000).peers.is_empty());
    }

    #[test]
    fn p90_excludes_gaps_and_invalid_rtt_and_preserves_raw_values() {
        let peer = DeviceId([2; 32]);
        let mut history = History::default();
        for (i, value) in [
            Some(f64::NAN),
            Some(-1.),
            Some(f64::INFINITY),
            None,
            Some(0.),
            Some(1.),
            Some(2.),
            Some(3.),
            Some(4.),
            Some(5.),
            Some(6.),
            Some(7.),
            Some(1500.),
            Some(2000.),
        ]
        .into_iter()
        .enumerate()
        {
            history.record(i as u64 * 1000, [(peer, "Peer".into(), LinkKind::Direct, value)]);
        }
        let view = history.view(13_000);
        let row = &view.peers[0];
        assert_eq!(row.samples.len(), 14);
        assert_eq!(row.samples.iter().filter(|s| s.rtt_ms.is_none()).count(), 4);
        assert_eq!(row.p90_ms, Some(1500.)); // Rank 9 of 10, without display clipping.
        let expired = history.view(73_000);
        assert_eq!(expired.peers[0].p90_ms, None);
        let ipc = serde_json::to_value(row).unwrap();
        assert_eq!(ipc["p90_ms"], 1500.);
        assert!(ipc.get("average_jitter_ms").is_none());
        assert!(ipc.get("max_jitter_ms").is_none());
    }

    #[test]
    fn last_minute_counts_only_recent_measured_rtt_and_never_reports_stale_data() {
        let peer = DeviceId([2; 32]);
        let mut history = History::default();
        for (i, rtt) in [Some(88.), Some(3.), None, Some(51.), Some(50.), Some(9.), Some(190.)]
            .into_iter()
            .enumerate()
        {
            history.record(i as u64 * 1000, [(peer, "Peer".into(), LinkKind::Direct, rtt)]);
        }
        assert_eq!(history.slow_samples(peer, 6_000), Some((3, 6)));
        assert_eq!(history.slow_samples(peer, 9_000), None);
        history.record(60_000, [(peer, "Peer".into(), LinkKind::Direct, Some(4.))]);
        assert_eq!(history.slow_samples(peer, 60_000), Some((2, 6)));
        assert_eq!(history.rtt_history_ms(peer, 300_000), [3., 51., 50., 9., 190., 4.]);
        history.record(61_000, [(peer, "Peer".into(), LinkKind::Direct, None)]);
        assert_eq!(history.slow_samples(peer, 61_000), None);
        history.record(62_000, []);
        assert!(history.rtt_history_ms(peer, 62_000).is_empty());
    }

    #[test]
    fn long_sleep_expires_the_entire_old_window_before_the_next_sample() {
        let mut history = History::default();
        let id = DeviceId([1; 32]);
        for at in [0, 1_000, 2_000, WINDOW_MS + 2_000] {
            history.record(at, [(id, "PC".into(), LinkKind::Direct, Some(at as f64))]);
        }
        assert_eq!(history.peers[&id].len(), 1);
        assert_eq!(
            history.view(WINDOW_MS + 2_000).peers[0].current_ms,
            Some((WINDOW_MS + 2_000) as f64)
        );
    }

    #[test]
    fn history_is_independent_of_subscriptions_and_remains_bounded() {
        let peer = DeviceId([2; 32]);
        let mut history = History::default();
        history.record(1000, [(peer, "Peer".into(), crate::api::LinkKind::Direct, Some(1.))]);
        let opened = history.view(1000);
        drop(opened); // Closing a page only drops its snapshot.
        for second in 2..=600 {
            history.record(
                second * 1000,
                [(peer, "Peer".into(), crate::api::LinkKind::Direct, Some(2.))],
            );
        }
        assert_eq!(history.view(600_000).peers[0].samples.len(), 300);
        assert!(history.peers[&peer].len() <= SLOTS);
    }

    #[test]
    fn reconnect_shows_a_gap_without_reviving_removed_members_or_old_routes() {
        let peer = DeviceId([2; 32]);
        let group = GroupId([3; 16]);
        let mut history = History::default();
        history.bind_roster(group, [1; 32]);
        for at in 1..=6 {
            history.record(at * 1000, [(peer, "Old".into(), LinkKind::Direct, Some(120.))]);
        }
        assert_eq!(history.view(8_000).peers[0].current_ms, None);
        history.record(9_000, []);
        assert!(history.view(9_000).peers.is_empty());
        assert_eq!(history.slow_samples(peer, 9_000), None);
        assert!(history.rtt_history_ms(peer, 9_000).is_empty());

        history.bind_roster(group, [1; 32]);
        history.record(12_000, [(peer, "Rejoined".into(), LinkKind::Direct, Some(5.))]);
        let row = &history.view(12_000).peers[0];
        assert_eq!(row.name, "Rejoined");
        assert_eq!((row.current_ms, row.p90_ms), (Some(5.), Some(120.)));
        assert_eq!(row.samples.len(), 7);
        assert_eq!((row.samples[5].at_ms, row.samples[6].at_ms), (6_000, 12_000));
        history.bind_roster(group, [2; 32]);
        history.record(13_000, [(peer, "New membership".into(), LinkKind::Direct, Some(9.))]);
        assert_eq!(history.rtt_history_ms(peer, 13_000), [9.]);
        history.bind_roster(GroupId([4; 16]), [2; 32]);
        history.record(14_000, [(peer, "Other group".into(), LinkKind::Direct, Some(11.))]);
        assert_eq!(history.rtt_history_ms(peer, 14_000), [11.]);
        history.record(14_000 + WINDOW_MS, []);
        assert!(history.peers.is_empty());
    }

    #[test]
    fn current_route_changes_without_resetting_latency_history() {
        let peer = DeviceId([2; 32]);
        let via = DeviceId([3; 32]);
        let mut history = History::default();
        history.record(1000, [(peer, "Peer".into(), LinkKind::Direct, Some(4.))]);
        history.record(
            2000,
            [(
                peer,
                "Peer".into(),
                LinkKind::Relay {
                    via: via.into(),
                    via_name: "Relay".into(),
                },
                Some(6.),
            )],
        );
        let view = history.view(2000);
        assert!(matches!(&view.peers[0].path, LinkKind::Relay { via_name, .. } if via_name == "Relay"));
        assert_eq!(view.peers[0].samples.len(), 2);
    }
}
