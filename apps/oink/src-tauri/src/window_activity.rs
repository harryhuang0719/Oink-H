//! Native visibility transitions and bounded replay of complete state snapshots.
use std::collections::HashMap;

#[derive(Default)]
struct Window {
    visible: bool,
    presented: bool,
    dirty: bool,
}

pub(crate) struct Activity<T> {
    windows: HashMap<String, Window>,
    latest: Option<T>,
}

impl<T> Default for Activity<T> {
    fn default() -> Self {
        Self {
            windows: HashMap::new(),
            latest: None,
        }
    }
}

impl<T: Clone> Activity<T> {
    /// Initial invisible windows must finish their DOM-ready handshake before
    /// their webview is hidden. Once presented, native visibility follows every
    /// minimize/hide and restore transition, never focus or a polling clock.
    pub fn visibility(&mut self, label: &str, visible: bool) -> (Option<bool>, Option<T>) {
        let window = self.windows.entry(label.into()).or_default();
        let changed = window.visible != visible;
        window.visible = visible;
        let native = (changed && (visible || window.presented)).then_some(visible);
        window.presented |= visible;
        let replay = if visible && std::mem::take(&mut window.dirty) {
            if self.windows.values().any(|other| other.dirty) {
                self.latest.clone()
            } else {
                self.latest.take()
            }
        } else {
            None
        };
        (native, replay)
    }

    pub fn snapshot(&mut self, capture: impl FnOnce() -> T) {
        let mut needed = false;
        for window in self.windows.values_mut() {
            window.dirty = !window.visible;
            needed |= window.dirty;
        }
        self.latest = needed.then(capture);
    }

    pub fn visible(&self, label: &str) -> bool {
        // Before the first native observation, allow normal startup delivery.
        self.windows.get(label).is_none_or(|window| window.visible)
    }

    pub fn closed(&mut self, label: &str) {
        self.windows.remove(label);
        if !self.windows.values().any(|window| window.dirty) {
            self.latest = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_hidden_dom_can_complete_before_native_hiding() {
        let mut state = Activity::<u32>::default();
        assert!(state.visible("main"));
        assert_eq!(state.visibility("main", false), (None, None));
        state.snapshot(|| 1);
        assert_eq!(state.visibility("main", true), (Some(true), Some(1)));
        assert_eq!(state.visibility("main", true), (None, None));
    }

    #[test]
    fn minimize_coalesces_to_latest_and_restore_replays_once() {
        let mut state = Activity::default();
        state.visibility("main", true);
        assert_eq!(state.visibility("main", false), (Some(false), None));
        for value in 0..1000 {
            state.snapshot(|| value);
        }
        assert!(!state.visible("main"));
        assert_eq!(state.visibility("main", false), (None, None));
        assert_eq!(state.visibility("main", true), (Some(true), Some(999)));
        assert_eq!(state.visibility("main", true), (None, None));
        state.snapshot(|| 1000);
        assert_eq!(state.visibility("main", false), (Some(false), None));
        assert_eq!(state.visibility("main", true), (Some(true), None));
    }

    #[test]
    fn retain_one_replay_only_while_hidden_windows_need_it() {
        let mut state = Activity::<u32>::default();
        state.snapshot(|| panic!("no views"));
        state.visibility("main", true);
        state.snapshot(|| panic!("live delivery needs no replay"));
        state.visibility("main", false);
        state.visibility("about", false);
        state.snapshot(|| 9);
        assert_eq!(state.visibility("about", true).1, Some(9));
        assert_eq!(state.visibility("main", true).1, Some(9));
        assert!(state.latest.is_none());
        state.visibility("main", false);
        state.snapshot(|| 10);
        state.closed("main");
        assert!(state.latest.is_none());
        assert_eq!(state.visibility("main", true).1, None);
    }

    #[test]
    fn hidden_main_does_not_pause_about_or_replay_into_recreated_window() {
        let mut state = Activity::default();
        state.visibility("main", true);
        state.visibility("about", true);
        state.visibility("main", false);
        state.snapshot(|| 4);
        assert!(state.visible("about"));
        assert!(!state.visible("main"));
        assert_eq!(state.visibility("about", true), (None, None));
        state.closed("main");
        assert_eq!(state.visibility("main", true), (Some(true), None));
        state.closed("main");
        state.closed("about");
        assert!(state.latest.is_none());
    }
}
