//! Observation only. The session owns the sole durable strong reference. Neither
//! a delayed input command nor an injection completion can re-arm an old route.
use super::InputThread;
use crossbeam_queue::ArrayQueue;
use oink_foundation::{
    DeviceId,
    input::{CapturedEvent, InjectEvent, InputEvent, ScrollPhase},
    window_share::{WindowDirection, WindowInput, WindowInputEvent, WindowRect, WindowSession, WindowSurface},
};
use std::sync::{
    Arc, Weak,
    atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy)]
pub(crate) struct Stamp {
    /// W0 sequences start at one. Zero is physical input local to the Mac.
    pub sequence: u64,
    pub at_us: u32,
    /// On the source, only a picture strictly after acceptance is eligible.
    /// A Quartz hardware timestamp can predate the tap callback.
    pub delivered_us: u32,
}

pub(crate) const STAMP_LIMIT: usize = 8192;

pub(crate) struct Tap {
    id: String,
    peer: DeviceId,
    direction: WindowDirection,
    revision: u64,
    bounds: WindowRect,
    stamps: ArrayQueue<Stamp>,
    observing: AtomicBool,
    // Presence only. Never retain a position or count off-display events.
    inside: AtomicBool,
    outside: AtomicBool,
}

impl InputThread {
    pub(crate) fn observe_display(&self, view: &WindowSession) -> Arc<Tap> {
        let tap = Arc::new(Tap::new(
            &view.id,
            view.peer,
            view.direction,
            view.geometry.revision,
            view.geometry.rect,
        ));
        // Observation has a separate replaceable slot, never consuming input capacity.
        self.shared.display_tap.force_push(Arc::downgrade(&tap));
        self.wake()();
        tap
    }
}

impl Tap {
    pub(super) fn new(id: &str, peer: DeviceId, direction: WindowDirection, revision: u64, bounds: WindowRect) -> Self {
        Self {
            id: id.to_owned(),
            peer,
            direction,
            revision,
            bounds,
            stamps: ArrayQueue::new(STAMP_LIMIT),
            observing: AtomicBool::new(false),
            inside: AtomicBool::new(false),
            outside: AtomicBool::new(false),
        }
    }

    pub(super) fn set_observing(&self, active: bool) {
        self.observing.store(active, Ordering::Relaxed);
    }

    pub(crate) fn observing(&self) -> bool {
        self.observing.load(Ordering::Relaxed)
    }

    pub(crate) fn activity(&self) -> (bool, bool) {
        (
            self.inside.swap(false, Ordering::Relaxed),
            self.outside.swap(false, Ordering::Relaxed),
        )
    }

    pub(crate) fn drain(&self) -> impl Iterator<Item = Stamp> + '_ {
        (0..self.stamps.len()).map_while(|_| self.stamps.pop())
    }

    fn record(&self, sequence: u64, at_us: u32, delivered_us: u32) {
        // A stalled observer must not block input or crowd out newer events.
        self.stamps.force_push(Stamp {
            sequence,
            at_us,
            delivered_us,
        });
    }

    fn current(&self, input: &WindowInput) -> bool {
        self.id == input.session_id && self.revision == input.geometry_revision
    }

    pub(super) fn surface(&self, peer: DeviceId, surface: &WindowSurface) -> Option<WindowRect> {
        (self.direction == WindowDirection::Viewer
            && self.peer == peer
            && self.id == surface.session_id
            && self.revision == surface.geometry_revision
            && surface.visible
            && surface.media_ready
            && surface.content_rect.valid())
        .then_some(surface.content_rect)
    }

    pub(super) fn local(&self, event: &CapturedEvent, at_us: u32, viewer_bounds: Option<WindowRect>) {
        // Neither keyboard focus nor a parked remote cursor locates a pointer.
        let Some(p) = event.cursor else { return };
        if !matches!(Kind::captured(event), Some(Kind::Motion | Kind::Button | Kind::Scroll)) {
            return;
        }
        let bounds = match self.direction {
            WindowDirection::Source => self.bounds,
            WindowDirection::Viewer => match viewer_bounds {
                Some(bounds) => bounds,
                None => return,
            },
        };
        if !on_display(p, bounds) {
            self.outside.store(true, Ordering::Relaxed);
        } else if self.direction == WindowDirection::Source {
            self.record(0, at_us, oink_input::source_time::now().0);
        } else {
            // A physical callback inside the picture need not have a W0 route.
            self.inside.store(true, Ordering::Relaxed);
        }
    }

    pub(super) fn viewer(&self, peer: DeviceId, input: &WindowInput, event: &CapturedEvent) -> bool {
        // Only the physical callback which actually emitted the routed W0 input
        // may timestamp it. In particular, never timestamp a forwarded I0 event.
        self.direction == WindowDirection::Viewer
            && self.peer == peer
            && self.current(input)
            && Kind::captured(event).is_some_and(|kind| Kind::routed(input) == Some(kind))
    }

    pub(super) fn routed(&self, sequence: u64, at_us: u32) {
        self.record(sequence, at_us, at_us);
    }

    pub(super) fn admission(&self, input: &WindowInput) -> Option<(u64, Kind)> {
        if self.direction == WindowDirection::Source && self.peer == input.origin.device_id && self.current(input) {
            Some((input.sequence, Kind::routed(input)?))
        } else {
            None
        }
    }
}

fn on_display(p: oink_foundation::Point, bounds: WindowRect) -> bool {
    p.x >= bounds.x && p.x < bounds.x + bounds.width && p.y >= bounds.y && p.y < bounds.y + bounds.height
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
            // The LL hook's cursor readback may already equal the new position.
            // A coalesced absolute move still produces a real callback and W0.
            InputEvent::PointerDelta { dx, dy } if dx != 0. || dy != 0. || event.cursor.is_some() => Some(Self::Motion),
            InputEvent::Button { pressed: true, .. } => Some(Self::Button),
            InputEvent::Scroll {
                dx,
                dy,
                phase: ScrollPhase::None | ScrollPhase::Began | ScrollPhase::Changed,
                ..
            } if dx != 0. || dy != 0. => Some(Self::Scroll),
            InputEvent::Key { pressed: true, .. } => Some(Self::Key),
            InputEvent::Gesture(g) if !g.ends() => Some(Self::Gesture),
            _ => None,
        }
    }

    fn routed(input: &WindowInput) -> Option<Self> {
        match input.event {
            WindowInputEvent::Pointer { .. } => Some(Self::Motion),
            WindowInputEvent::Button { pressed: true, .. } => Some(Self::Button),
            WindowInputEvent::Scroll {
                dx,
                dy,
                phase: ScrollPhase::None | ScrollPhase::Began | ScrollPhase::Changed,
                ..
            } if dx != 0. || dy != 0. => Some(Self::Scroll),
            WindowInputEvent::Key { pressed: true, .. }
            | WindowInputEvent::ResolvedKey { pressed: true, .. }
            | WindowInputEvent::Repeat { .. } => Some(Self::Key),
            WindowInputEvent::Gesture { gesture, .. } if !gesture.ends() => Some(Self::Gesture),
            _ => None,
        }
    }

    pub(super) fn delivered(self, event: &InjectEvent) -> bool {
        matches!(
            (self, event),
            (
                Self::Motion,
                InjectEvent::MoveTo { .. } | InjectEvent::MoveToWithDelta { .. }
            ) | (Self::Button, InjectEvent::Button { pressed: true, .. })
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
            let now = crate::display_clock_us();
            tap.record(self.sequence, now, now);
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
        let tap = Tap::new("display", DeviceId([2; 32]), WindowDirection::Source, 1, bounds);
        tap.local(&event, 1234, None);
        assert_eq!(tap.drain().next().unwrap().at_us, 1234);
        event.event = InputEvent::PointerDelta { dx: 0., dy: 0. };
        tap.local(&event, 5678, None);
        assert_eq!(tap.drain().next().unwrap().at_us, 5678);
        event.physical = false;
        tap.local(&event, 6789, None);
        event.physical = true;
        for p in [None, Some(Point::new(0., 0.)), Some(Point::new(-30., 900.))] {
            event.cursor = p;
            tap.local(&event, 7890, None);
        }
        assert!(tap.drain().next().is_none());
        assert_eq!(tap.activity(), (false, true));
        assert_eq!(tap.activity(), (false, false));
    }

    #[test]
    fn only_current_physical_w0_and_successful_native_post_produce_the_pair() {
        let mac = DeviceId([1; 32]);
        let win = DeviceId([2; 32]);
        let rect = WindowRect {
            x: 0.,
            y: 0.,
            width: 960.,
            height: 540.,
        };
        let id = "a".repeat(32);
        let source = Arc::new(Tap::new(&id, win, WindowDirection::Source, 3, rect));
        let viewer = Tap::new(&id, mac, WindowDirection::Viewer, 3, rect);
        let mut input = WindowInput {
            session_id: id,
            origin: oink_foundation::session::Boot {
                device_id: win,
                nonce: [1; 16],
            },
            sequence: 8,
            geometry_revision: 3,
            event: WindowInputEvent::Pointer { u: 0.5, v: 0.5 },
        };
        let mut event = CapturedEvent {
            event: InputEvent::PointerDelta { dx: 0., dy: 0. },
            physical: true,
            cursor: Some(Point::new(480., 270.)),
            source: SourceKind::Mouse,
            time_us: 0,
        };
        assert!(viewer.viewer(mac, &input, &event));
        viewer.routed(input.sequence, 132);
        event.physical = false;
        assert!(!viewer.viewer(mac, &input, &event));
        input.geometry_revision = 2;
        assert!(source.admission(&input).is_none());
        input.geometry_revision = 3;
        let (sequence, kind) = source.admission(&input).unwrap();
        assert!(kind.delivered(&InjectEvent::MoveTo {
            pos: Point::new(480., 270.)
        }));
        let delivery = || Delivery {
            tap: Arc::downgrade(&source),
            sequence,
        };
        drop(delivery());
        assert!(source.drain().next().is_none());
        let _clock = oink_input::source_time::CaptureScope::new(oink_input::source_time::CaptureTime(156));
        delivery().posted();
        let posted = source.drain().next().unwrap();
        let captured = viewer.drain().next().unwrap();
        assert_eq!((captured.sequence, captured.at_us), (8, 132));
        assert_eq!((posted.sequence, posted.delivered_us), (8, 156));
        let retired = delivery();
        drop(source);
        let replacement = Tap::new(&input.session_id, win, WindowDirection::Source, 4, rect);
        retired.posted();
        assert!(replacement.drain().next().is_none());
    }
}
