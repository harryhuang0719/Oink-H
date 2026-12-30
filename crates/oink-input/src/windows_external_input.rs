//! Windows external-input ownership. Kept independent of Win32 for model tests.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    Own,
    Marker,
    Physical,
    External,
}

pub(crate) fn classify(own: bool, marker: bool, injected: bool, lower: bool) -> Origin {
    if own {
        Origin::Own
    } else if marker {
        Origin::Marker
    } else if injected || lower {
        Origin::External
    } else {
        Origin::Physical
    }
}

// No Debug/Serialize: key/button identities exist only for the finite native
// press ledger, never in a diagnostic payload. Win32 virtual keys are 0..255.
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    Move,
    Button(u8, bool),
    VerticalWheel,
    HorizontalWheel,
    Key(u8, bool),
    Other,
}

pub(crate) struct ExternalInput {
    forward: bool,
    keys: [bool; 256],
    buttons: [bool; 256],
    held_keys: u16,
    held_buttons: u16,
}

impl Default for ExternalInput {
    fn default() -> Self {
        Self {
            forward: false,
            keys: [false; 256],
            buttons: [false; 256],
            held_keys: 0,
            held_buttons: 0,
        }
    }
}

impl ExternalInput {
    pub fn local_drag(&self) -> bool {
        !self.forward && self.held_buttons != 0
    }

    /// A local-only synthetic DOWN still needs its Windows UP even when
    /// there is a simultaneous swallowed hardware press of the same key.
    pub fn held_locally(&self, vk: u8) -> bool {
        !self.forward && self.keys[usize::from(vk)]
    }

    /// Native callback order is the policy boundary. Preserve an entire chord /
    /// drag (including motion, wheel and repeats) until all external holds end.
    /// Physical and Oink input never enter this ledger.
    pub fn local(&mut self, kind: Kind, requested_forward: bool) -> bool {
        if self.held_keys == 0 && self.held_buttons == 0 {
            self.forward = requested_forward;
        }
        let (held, count, down) = match kind {
            Kind::Button(button, down) => (&mut self.buttons[usize::from(button)], &mut self.held_buttons, down),
            Kind::Key(key, down) => (&mut self.keys[usize::from(key)], &mut self.held_keys, down),
            _ => return !self.forward,
        };
        if *held != down {
            if down {
                *count += 1;
            } else {
                *count -= 1;
            }
            *held = down;
        }
        !self.forward
    }

    /// Oink's ordinary capture-gap cleanup retires routed holds separately.
    /// Never synthesize a release for an external local press or infer a new
    /// DOWN from the merged OS keyboard bitmap.
    pub fn gap(&mut self) {
        self.keys.fill(false);
        self.buttons.fill(false);
        self.held_keys = 0;
        self.held_buttons = 0;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counters {
    pub move_count: u64,
    pub button_down: u64,
    pub button_up: u64,
    pub wheel_vertical: u64,
    pub wheel_horizontal: u64,
    pub key_down: u64,
    pub key_up: u64,
    pub other: u64,
    pub lower_il: u64,
    pub local: u64,
    pub downstream_rejected: u64,
    pub base_registered: u64,
    pub base_rollback: u64,
    pub position_read_failed: u64,
}

impl Counters {
    pub fn observe(&mut self, kind: Kind, lower: bool, local: bool) {
        let count = match kind {
            Kind::Move => &mut self.move_count,
            Kind::Button(_, true) => &mut self.button_down,
            Kind::Button(_, false) => &mut self.button_up,
            Kind::VerticalWheel => &mut self.wheel_vertical,
            Kind::HorizontalWheel => &mut self.wheel_horizontal,
            Kind::Key(_, true) => &mut self.key_down,
            Kind::Key(_, false) => &mut self.key_up,
            Kind::Other => &mut self.other,
        };
        *count = count.saturating_add(1);
        self.lower_il = self.lower_il.saturating_add(u64::from(lower));
        self.local = self.local.saturating_add(u64::from(local));
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;

    #[test]
    fn own_marks_precede_both_injected_flags() {
        for injected in [false, true] {
            for lower in [false, true] {
                assert_eq!(classify(true, false, injected, lower), Origin::Own);
                assert_eq!(classify(false, true, injected, lower), Origin::Marker);
                assert_eq!(
                    classify(false, false, injected, lower),
                    if injected || lower {
                        Origin::External
                    } else {
                        Origin::Physical
                    }
                );
            }
        }
    }

    #[test]
    fn neutral_switch_is_live_and_every_external_kind_obeys_it() {
        let mut policy = ExternalInput::default();
        for forward in [false, true, false] {
            for kind in [
                Kind::Move,
                Kind::VerticalWheel,
                Kind::HorizontalWheel,
                Kind::Other,
                Kind::Button(1, true),
                Kind::Button(1, false),
                Kind::Key(0x41, true),
                Kind::Key(0x41, false),
            ] {
                assert_eq!(policy.local(kind, forward), !forward);
            }
        }
    }

    #[test]
    fn toggling_during_a_drag_or_chord_preserves_the_whole_external_sequence() {
        for before in [false, true] {
            let mut policy = ExternalInput::default();
            assert_eq!(policy.local(Kind::Button(0, true), before), !before);
            for kind in [
                Kind::Move,
                Kind::Key(0x10, true),
                Kind::Key(0x10, true),
                Kind::Button(0, true),
                Kind::Button(1, true),
                Kind::Button(0, false),
                Kind::VerticalWheel,
                Kind::Key(0x10, false),
                Kind::Button(1, false),
            ] {
                assert_eq!(policy.local(kind, !before), !before);
            }
            assert_eq!(policy.local(Kind::Move, !before), before);
        }
    }

    #[test]
    fn native_drag_ends_on_the_last_distinct_button_not_the_last_modifier() {
        let mut policy = ExternalInput::default();
        assert!(policy.local(Kind::Key(0x10, true), false));
        for button in [0, 0, 4] {
            assert!(policy.local(Kind::Button(button, true), true));
        }
        for button in [0, 0] {
            assert!(policy.local(Kind::Button(button, false), true));
            assert!(policy.local_drag());
        }
        assert!(policy.local(Kind::Button(4, false), true));
        assert!(!policy.local_drag());
        assert!(policy.local(Kind::Key(0x10, false), true));
        assert!(!policy.local(Kind::Button(0, true), true));
        assert!(!policy.local_drag());
        policy.gap();
        assert!(policy.local(Kind::Button(0, true), false));
        assert!(policy.local_drag());
        policy.gap();
        assert!(!policy.local_drag());
        assert!(!policy.local(Kind::Move, true));
    }

    #[test]
    fn latest_toggle_wins_and_capture_gap_retires_unknown_holds_without_replaying() {
        let mut policy = ExternalInput::default();
        assert!(policy.local(Kind::Key(0x10, true), false));
        assert!(policy.held_locally(0x10));
        assert!(policy.local(Kind::Move, true));
        assert!(policy.local(Kind::Key(0x10, false), false));
        assert!(!policy.held_locally(0x10));
        assert!(policy.local(Kind::Move, false));
        assert!(!policy.local(Kind::Button(0, true), true));
        policy.gap();
        assert!(policy.local(Kind::Move, false));
        // No synthetic cleanup is generated; an orphan UP follows the current policy.
        assert!(policy.local(Kind::Button(0, false), false));
    }

    #[test]
    fn counters_carry_only_kind_counts_and_not_button_or_key_identity() {
        let mut a = Counters::default();
        let mut b = Counters::default();
        for (key, button, counters) in [(0x41, 0, &mut a), (0x42, 4, &mut b)] {
            for kind in [
                Kind::Move,
                Kind::Button(button, true),
                Kind::Button(button, false),
                Kind::VerticalWheel,
                Kind::HorizontalWheel,
                Kind::Key(key, true),
                Kind::Key(key, false),
                Kind::Other,
            ] {
                counters.observe(kind, true, true);
            }
        }
        assert_eq!(a, b);
        assert_eq!(a.move_count, 1);
        assert_eq!(a.button_down, 1);
        assert_eq!(a.button_up, 1);
        assert_eq!(a.key_down, 1);
        assert_eq!(a.key_up, 1);
        assert_eq!(a.wheel_vertical, 1);
        assert_eq!(a.wheel_horizontal, 1);
        assert_eq!(a.other, 1);
        assert_eq!(a.lower_il, 8);
        assert_eq!(a.local, 8);
    }
}
