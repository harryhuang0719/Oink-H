//! Observation only. The session owns the sole durable strong reference. Neither
//! a delayed input command nor an injection completion can re-arm an old route.
use super::InputThread;
use crossbeam_queue::ArrayQueue;
use oink_foundation::{
    DeviceId,
    input::{CapturedEvent, InjectEvent, InputEvent, ScrollPhase},
    window_share::{WindowDirection, WindowInput, WindowInputEvent, WindowRect, WindowSession},
};
use std::sync::{Arc, Weak};

#[derive(Clone, Copy)]
pub(crate) struct Stamp {
    /// W0 sequences start at one. Zero is physical input local to the Mac.
    pub sequence: u64,
    pub at_us: u32,
}

pub(crate) struct Tap {
    id: String,
    peer: DeviceId,
    direction: WindowDirection,
    revision: u64,
    bounds: WindowRect,
    stamps: ArrayQueue<Stamp>,
}

impl InputThread {
    pub(crate) fn observe_display(&self, view: &WindowSession) -> Arc<Tap> {
        let tap = Arc::new(Tap {
            id: view.id.clone(),
            peer: view.peer,
            direction: view.direction,
            revision: view.geometry.revision,
            bounds: view.geometry.rect,
            stamps: ArrayQueue::new(4096),
        });
        // Observation has a separate replaceable slot, never consuming input capacity.
        self.shared.display_tap.force_push(Arc::downgrade(&tap));
        self.wake()();
        tap
    }
}

impl Tap {
    pub(crate) fn drain(&self) -> impl Iterator<Item = Stamp> + '_ {
        (0..self.stamps.len()).map_while(|_| self.stamps.pop())
    }

    fn record(&self, sequence: u64, at_us: u32) {
        let _ = self.stamps.push(Stamp { sequence, at_us });
    }

    fn current(&self, input: &WindowInput) -> bool {
        self.id == input.session_id && self.revision == input.geometry_revision
    }

    pub(super) fn local(&self, event: &CapturedEvent, at_us: u32) {
        // Keyboard focus is not proof that the target is on the virtual screen.
        if self.direction == WindowDirection::Source && on_display(event, self.bounds) {
            self.record(0, at_us);
        }
    }

    pub(super) fn viewer(&self, peer: DeviceId, input: &WindowInput, event: &CapturedEvent, at_us: u32) {
        // Only the physical callback which actually emitted the routed W0 input
        // may timestamp it. In particular, never timestamp a forwarded I0 event.
        if self.direction == WindowDirection::Viewer
            && self.peer == peer
            && self.current(input)
            && let Some(kind) = Kind::captured(event)
            && Kind::routed(input) == Some(kind)
        {
            self.record(input.sequence, at_us);
        }
    }

    pub(super) fn admission(&self, input: &WindowInput) -> Option<(u64, Kind)> {
        if self.direction == WindowDirection::Source && self.peer == input.origin.device_id && self.current(input) {
            Some((input.sequence, Kind::routed(input)?))
        } else {
            None
        }
    }
}

fn on_display(event: &CapturedEvent, bounds: WindowRect) -> bool {
    let Some(p) = event.cursor else { return false };
    p.x >= bounds.x
        && p.x < bounds.x + bounds.width
        && p.y >= bounds.y
        && p.y < bounds.y + bounds.height
        && matches!(Kind::captured(event), Some(Kind::Motion | Kind::Button | Kind::Scroll))
}

// Used only while routing this callback. The FIFO mark contains neither the
// input kind nor the input value. Ignore cleanup and simulated inertia.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Motion,
    Button,
    Scroll,
    Key,
    Gesture,
}

impl Kind {
    fn captured(event: &CapturedEvent) -> Option<Self> {
        if !event.physical {
            return None;
        }
        match event.event {
            InputEvent::PointerDelta { dx, dy } if dx != 0. || dy != 0. => Some(Self::Motion),
            InputEvent::Button { pressed: true, .. } => Some(Self::Button),
            InputEvent::Scroll {
                dx,
                dy,
                phase: ScrollPhase::None | ScrollPhase::Began | ScrollPhase::Changed,
                ..
            } if dx != 0. || dy != 0. => Some(Self::Scroll),
            InputEvent::Key { pressed: true, .. } => Some(Self::Key),
            InputEvent::Gesture(_) => Some(Self::Gesture),
            _ => None,
        }
    }

    fn routed(input: &WindowInput) -> Option<Self> {
        match input.event {
            WindowInputEvent::Pointer { .. } => Some(Self::Motion),
            WindowInputEvent::Button { pressed: true, .. } => Some(Self::Button),
            WindowInputEvent::Scroll { .. } => Some(Self::Scroll),
            WindowInputEvent::Key { pressed: true, .. }
            | WindowInputEvent::ResolvedKey { pressed: true, .. }
            | WindowInputEvent::Repeat { .. } => Some(Self::Key),
            WindowInputEvent::Gesture { .. } => Some(Self::Gesture),
            _ => None,
        }
    }

    pub(super) fn delivered(self, event: &InjectEvent) -> bool {
        matches!(
            (self, event),
            (Self::Motion, InjectEvent::MoveTo { .. })
                | (Self::Button, InjectEvent::Button { pressed: true, .. })
                | (
                    Self::Scroll,
                    InjectEvent::Scroll { .. } | InjectEvent::TouchpadScroll { .. }
                )
                | (
                    Self::Key,
                    InjectEvent::Key { pressed: true, .. } | InjectEvent::KeyWithoutLock { pressed: true, .. }
                )
                | (Self::Gesture, InjectEvent::Gesture(_))
        )
    }
}

pub(crate) struct Delivery {
    pub(super) tap: Weak<Tap>,
    pub(super) sequence: u64,
}

impl Delivery {
    pub(crate) fn posted(self) {
        if let Some(tap) = self.tap.upgrade() {
            tap.record(self.sequence, crate::display_clock_us());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oink_foundation::{Point, input::SourceKind};

    #[test]
    fn physical_events_must_land_inside_the_virtual_display() {
        let bounds = WindowRect {
            x: -1440.,
            y: 0.,
            width: 1440.,
            height: 900.,
        };
        let mut event = CapturedEvent {
            physical: true,
            source: SourceKind::Mouse,
            time_us: 0,
            event: InputEvent::PointerDelta { dx: 1., dy: 0. },
            cursor: Some(Point::new(-1440., 0.)),
        };
        assert!(on_display(&event, bounds));
        event.physical = false;
        assert!(!on_display(&event, bounds));
        event.physical = true;
        for p in [None, Some(Point::new(0., 0.)), Some(Point::new(-30., 900.))] {
            event.cursor = p;
            assert!(!on_display(&event, bounds));
        }
    }
}
