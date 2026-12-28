//! One policy per node, shared by all interactive endpoints including manual
//! dials and replacement sockets. No socket mutation or lifetime dependency.
use arc_swap::ArcSwap;
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::time::Instant;

// Cover the final paced motion, focus return and asynchronous QUIC sends,
// well short of a link heartbeat. This never delays a send or arms a timer.
const INPUT_DRAIN: Duration = Duration::from_millis(100);
const FORWARDING: u64 = u64::MAX;

#[derive(Debug)]
pub struct NetworkPriority {
    disabled: AtomicBool,
    epoch: Instant,
    // Zero = idle, FORWARDING = live session, otherwise drain deadline in µs.
    input: AtomicU64,
    audio: ArcSwap<Vec<Arc<AudioPriority>>>,
}

impl Default for NetworkPriority {
    fn default() -> Self {
        Self {
            disabled: AtomicBool::new(false),
            epoch: Instant::now(),
            input: AtomicU64::new(0),
            audio: ArcSwap::default(),
        }
    }
}

impl NetworkPriority {
    pub fn set_enabled(&self, enabled: bool) {
        // Pair with the falling edge in update_input: if they race, at least
        // one owner must see the other's store and cancel the drain.
        self.disabled.store(!enabled, Ordering::SeqCst);
        if !enabled {
            // Preserve a live session for re-enable, never revive its tail.
            let vote = self.input.load(Ordering::SeqCst);
            if !matches!(vote, 0 | FORWARDING) {
                self.clear_drain(vote);
            }
        }
    }

    /// Hard state change, including pause, sleep and shutdown.
    pub fn set_input(&self, forwarding: bool) {
        let vote = if forwarding { FORWARDING } else { 0 };
        if self.input.load(Ordering::Relaxed) != vote {
            self.input.store(vote, Ordering::Release);
        }
    }

    /// The input owner sees the new focus *before* it posts the return batch.
    /// Only a live-to-idle edge gets a drain; local motion and idle polls cannot renew it.
    pub fn update_input(&self, forwarding: bool) {
        if forwarding {
            self.set_input(true);
        } else if self.input.load(Ordering::Relaxed) == FORWARDING {
            let until = self.elapsed_us() + INPUT_DRAIN.as_micros() as u64;
            self.input.store(until, Ordering::SeqCst);
            if self.disabled.load(Ordering::SeqCst) {
                self.set_input(false);
            }
        }
    }

    fn elapsed_us(&self) -> u64 {
        Instant::now().saturating_duration_since(self.epoch).as_micros() as u64
    }

    fn clear_drain(&self, until: u64) {
        // Neither the UDP owner nor a setting change may clear a newer session.
        let _ = self
            .input
            .compare_exchange(until, 0, Ordering::Relaxed, Ordering::Relaxed);
    }

    fn input_marking(&self) -> bool {
        match self.input.load(Ordering::Acquire) {
            0 => false,
            FORWARDING => true,
            until if self.elapsed_us() < until => true,
            until => {
                self.clear_drain(until);
                false
            }
        }
    }

    /// The audio control owner replaces the list on admission changes. Each
    /// realtime stream only updates its own burst counters. Retired writers cannot vote.
    pub fn set_audio_routes(&self, routes: Vec<Arc<AudioPriority>>) {
        self.audio.store(Arc::new(routes));
    }

    pub fn marking(&self) -> bool {
        !self.disabled.load(Ordering::Acquire)
            && (self.input_marking() || self.audio.load().iter().any(|route| route.active()))
    }
}

/// One admitted direction of one media stream. Reliable Sleep and media
/// datagrams can arrive in either order. A new burst supersedes earlier Sleep.
#[derive(Debug, Default)]
pub struct AudioPriority {
    media: AtomicU64,
    slept: AtomicU64,
}

impl AudioPriority {
    pub fn media(&self, burst: u64) {
        if self.media.load(Ordering::Relaxed) != burst {
            self.media.fetch_max(burst, Ordering::Release);
        }
    }

    pub fn sleep(&self, burst: u64) {
        self.slept.fetch_max(burst, Ordering::Release);
    }

    pub fn pause(&self) {
        self.media.store(0, Ordering::Release);
    }

    pub fn active(&self) -> bool {
        self.media.load(Ordering::Acquire) > self.slept.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn return_batch_stays_marked_through_delayed_sends_but_idle_polls_do_not_renew_it() {
        let priority = NetworkPriority::default();
        priority.update_input(false);
        assert!(!priority.marking());
        priority.update_input(true);
        assert!(priority.marking());
        // A session is not a short activity pulse.
        tokio::time::advance(crate::link::HEARTBEAT_INTERVAL).await;
        assert!(priority.marking());
        priority.update_input(false);
        assert!(priority.marking(), "pre-flush and FocusEnter");
        let mut elapsed = Duration::ZERO;
        for delay_ms in [8, 16, 32, 64, 96] {
            let delay = Duration::from_millis(delay_ms);
            tokio::time::advance(delay - elapsed).await;
            elapsed = delay;
            priority.update_input(false);
            assert!(priority.marking(), "delayed UDP send at {delay_ms} ms");
        }
        tokio::time::advance(INPUT_DRAIN - elapsed).await;
        assert!(!priority.marking());
        priority.update_input(false);
        tokio::time::advance(crate::link::HEARTBEAT_INTERVAL).await;
        assert!(!priority.marking());
    }

    #[tokio::test(start_paused = true)]
    async fn rapid_recrossing_supersedes_drain_and_suspension_cancels_it() {
        let priority = NetworkPriority::default();
        priority.update_input(true);
        priority.update_input(false);
        tokio::time::advance(INPUT_DRAIN / 2).await;
        priority.update_input(true);
        tokio::time::advance(INPUT_DRAIN).await;
        assert!(priority.marking());
        priority.update_input(false);
        assert!(priority.marking());
        priority.set_input(false);
        assert!(!priority.marking());
        priority.update_input(true);
        assert!(priority.marking());
    }

    #[tokio::test(start_paused = true)]
    async fn disabling_priority_cancels_only_the_tail_and_never_rearms_it() {
        let priority = NetworkPriority::default();
        priority.update_input(true);
        priority.set_enabled(false);
        assert!(!priority.marking());
        priority.set_enabled(true);
        assert!(priority.marking());
        priority.update_input(false);
        priority.set_enabled(false);
        assert!(!priority.marking());
        priority.set_enabled(true);
        assert!(!priority.marking());
        priority.set_enabled(false);
        priority.update_input(true);
        priority.update_input(false);
        priority.set_enabled(true);
        assert!(!priority.marking());
    }

    #[test]
    fn independent_routes_ignore_late_media_sleep_and_retired_writers() {
        let priority = NetworkPriority::default();
        let routes: [Arc<AudioPriority>; 4] = std::array::from_fn(|_| Arc::default());
        priority.set_audio_routes(routes.to_vec());
        assert!(!priority.marking());
        for route in &routes {
            route.media(1);
            assert!(priority.marking());
            route.sleep(1);
            route.media(1);
            assert!(!priority.marking());
            route.media(2);
            route.sleep(1);
            assert!(priority.marking());
            route.pause();
            assert!(!priority.marking());
        }
        routes[0].media(2);
        routes[1].media(3);
        priority.set_enabled(false);
        routes[0].sleep(2);
        assert!(!priority.marking());
        priority.set_enabled(true);
        assert!(priority.marking());
        priority.set_audio_routes(vec![routes[0].clone()]);
        routes[1].media(4);
        assert!(!priority.marking());
        priority.set_input(true);
        priority.set_audio_routes(vec![]);
        assert!(priority.marking());
        priority.set_input(false);
        assert!(!priority.marking());
    }
}
