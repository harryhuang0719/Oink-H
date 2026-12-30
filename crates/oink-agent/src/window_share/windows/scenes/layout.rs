use super::{Desktop, Screen, Window, WindowKey, WindowRect, valid_key};
use oink_foundation::window_share::valid_source_display_key;
use serde::{Deserialize, Serialize};

// A Quartz ID can be reused after unplugging. Never persist it, or use the
// primary display as a substitute for a missing named target.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Output {
    Extension,
    Mac(String),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Placement {
    pub key: WindowKey,
    // Absent on pre-restart-support scenes and whenever the original
    // application did not have one unambiguous, stable identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    pub on: Output,
    pub visible: WindowRect,
    pub frame: WindowRect,
}

impl Placement {
    pub fn valid(&self) -> bool {
        valid_key(self.key)
            && self.app.as_deref().is_none_or(valid_bundle)
            && self.frame.valid()
            && self.visible.valid()
            && self.visible.width >= 1.
            && self.visible.height >= 1.
            && match &self.on {
                Output::Extension => true,
                Output::Mac(key) => valid_source_display_key(key),
            }
    }

    // Scale endpoints, not just sizes: adjacent windows should still share
    // an edge after a mode change. Keep sub-point precision at unchanged scale.
    pub fn remap(&self, area: WindowRect) -> WindowRect {
        fn axis(start: f64, size: f64, old: f64, new: f64) -> (f64, f64) {
            let (start, size) = if old == new {
                (start, size)
            } else {
                let left = (start / old * new).round();
                (left, ((start + size) / old * new).round() - left)
            };
            let size = size.max(1.).min(new);
            (start.clamp(0., new - size), size)
        }
        let old = self.visible;
        let (x, width) = axis(self.frame.x - old.x, self.frame.width, old.width, area.width);
        let (y, height) = axis(self.frame.y - old.y, self.frame.height, old.height, area.height);
        WindowRect {
            x: area.x + x,
            y: area.y + y,
            width,
            height,
        }
    }
}

// A local bundle identifier, not a path, document, executable or display name.
pub(super) fn valid_bundle(id: &str) -> bool {
    id.len() <= 255
        && id.contains('.')
        && id
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

pub(super) struct Layout {
    pub desktop: Desktop,
    // Unknown and ambiguous physical UUIDs are deliberately not addressable.
    outputs: Vec<(Screen, Output)>,
}

impl Layout {
    pub fn new(desktop: Desktop, key: impl Fn(u32) -> Option<String>) -> Self {
        let mut outputs = Vec::with_capacity(desktop.mac.len() + 1);
        outputs.push((desktop.extension, Output::Extension));
        for &screen in &desktop.mac {
            if let Some(id) = key(screen.id).filter(|id| valid_source_display_key(id)) {
                outputs.push((screen, Output::Mac(id)));
            }
        }
        Self { desktop, outputs }
    }

    pub fn windows(&self) -> impl Iterator<Item = Window> + use<> {
        // Each native scan is capped. Reserve AX work and scene capacity for
        // the dedicated screen before considering physical windows.
        self.desktop.scan(true).chain(self.desktop.scan(false))
    }

    pub fn resolve(&self, on: &Output) -> Option<Screen> {
        let mut matches = self.outputs.iter().filter(|(_, output)| output == on);
        let screen = matches.next()?.0;
        matches.next().is_none().then_some(screen)
    }

    pub fn locate(&self, frame: WindowRect) -> Option<(&Output, Screen)> {
        let (screen, on) = self.outputs.iter().find(|(screen, _)| screen.holds(frame))?;
        (self.resolve(on)? == *screen).then_some((on, *screen))
    }

    pub fn unchanged(&self, other: &Self) -> bool {
        self.outputs == other.outputs
    }

    // Native arrange verifies dedicatedness, bounds and usable frames. Guard
    // a physical ID reassigned to another device with identical geometry too.
    pub fn bound(&self, frame: WindowRect) -> bool {
        match self.locate(frame) {
            Some((Output::Extension, _)) => true,
            Some((Output::Mac(key), screen)) => oink_display::macos_display_key(screen.id).as_ref() == Some(key),
            None => false,
        }
    }
}
