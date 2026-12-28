//! A two-event token bucket. Refill follows elapsed time, not the last flush.
use crate::api::EventFrequency;
use std::time::{Duration, Instant};

const CAPACITY: u32 = 2;

pub(super) struct RateBudget {
    frequency: EventFrequency,
    refilled: Option<Instant>,
    credit: Duration,
    handoff_advanced: bool,
}
impl Default for RateBudget {
    fn default() -> Self {
        Self {
            frequency: EventFrequency::default(),
            refilled: None,
            credit: Duration::ZERO,
            handoff_advanced: false,
        }
    }
}
impl RateBudget {
    pub(super) fn frequency(&self) -> EventFrequency {
        self.frequency
    }

    pub(super) fn reset(&mut self, frequency: EventFrequency, now: Instant) {
        self.frequency = frequency;
        self.refilled = None;
        self.refill(now);
    }

    fn interval(&self) -> Option<Duration> {
        match self.frequency {
            EventFrequency::Hz125 => Some(Duration::from_millis(8)),
            EventFrequency::Hz250 => Some(Duration::from_millis(4)),
            EventFrequency::Hz500 => Some(Duration::from_millis(2)),
            EventFrequency::Unlimited => None,
        }
    }

    fn refill(&mut self, now: Instant) {
        let Some(interval) = self.interval() else {
            return;
        };
        let capacity = interval * CAPACITY;
        self.credit = match self.refilled {
            Some(previous) => self
                .credit
                .saturating_add(now.saturating_duration_since(previous))
                .min(capacity),
            None => capacity,
        };
        if self.credit >= interval {
            self.handoff_advanced = false;
        }
        // A caller can take its timestamp before waiting for the coalescer lock.
        // Never move the clock back and subsequently count that time twice.
        self.refilled = Some(self.refilled.map_or(now, |previous| previous.max(now)));
    }

    pub(super) fn ready_at(&mut self, now: Instant) -> Instant {
        self.refill(now);
        match self.interval() {
            Some(interval) if self.credit < interval => self.refilled.unwrap_or(now) + (interval - self.credit),
            _ => now,
        }
    }

    // A real screen entry can advance one move before the next refill. The
    // caller still consumes it like an ordering flush, never refilling the
    // bucket on entry. Even rapid round trips share this one allowance.
    pub(super) fn reserve_first_motion(&mut self, now: Instant) -> Instant {
        let due = self.ready_at(now);
        if due > now && !self.handoff_advanced {
            self.handoff_advanced = true;
            now
        } else {
            due
        }
    }

    pub(super) fn consume(&mut self, now: Instant) {
        self.refill(now);
        if let Some(interval) = self.interval() {
            // An ordering boundary may flush early. It uses any current credit;
            // it does not reset the clock or delay the key/button that follows.
            self.credit = self.credit.saturating_sub(interval);
        }
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    #[test]
    fn a_timestamp_taken_before_the_lock_cannot_refill_twice() {
        let now = Instant::now();
        let mut budget = RateBudget::default();
        budget.consume(now);
        budget.consume(now);
        budget.consume(now + Duration::from_millis(8));
        assert_eq!(budget.ready_at(now), now + Duration::from_millis(16));
        assert_eq!(
            budget.ready_at(now + Duration::from_millis(8)),
            now + Duration::from_millis(16)
        );
    }

    #[test]
    fn handoff_advances_once_until_a_full_refill_even_with_reordered_timestamps() {
        let start = Instant::now();
        let mut budget = RateBudget::default();
        let interval = Duration::from_millis(8);
        budget.consume(start);
        budget.consume(start);
        let first = start + Duration::from_millis(7);
        assert_eq!(budget.reserve_first_motion(first), first);
        budget.consume(first);
        let due = first + interval;
        for at in [start, first, due - Duration::from_nanos(1)] {
            assert_eq!(budget.reserve_first_motion(at), due);
            assert_eq!(budget.ready_at(at), due);
        }
        budget.consume(due);
        assert_eq!(budget.ready_at(due), due + interval);
        assert_eq!(budget.reserve_first_motion(due), due);
    }

    #[test]
    fn faster_limits_refill_at_their_own_interval() {
        for (frequency, interval) in [
            (EventFrequency::Hz125, 8),
            (EventFrequency::Hz250, 4),
            (EventFrequency::Hz500, 2),
        ] {
            let now = Instant::now();
            let mut budget = RateBudget::default();
            budget.reset(frequency, now);
            budget.consume(now);
            budget.consume(now);
            assert_eq!(budget.ready_at(now), now + Duration::from_millis(interval));
        }
        let now = Instant::now();
        let mut budget = RateBudget::default();
        budget.reset(EventFrequency::Unlimited, now);
        for _ in 0..10 {
            budget.consume(now);
        }
        assert_eq!(budget.ready_at(now), now);
    }
}
