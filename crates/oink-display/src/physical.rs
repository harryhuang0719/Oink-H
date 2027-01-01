//! Owner-local screen protection. Only the physical subset is durable. The
//! complete native read (including virtual siblings) fences each stage, but
//! is never a set of instructions to recreate, connect or disable a display.
use crate::{
    DisplayBackend, DisplayError, DisplayInfo,
    arrangement::{ArrangementError, NativeConfiguration, overlaps, valid_integer, validate_rectangles},
};
use oink_foundation::Rect;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Screen {
    pub key: String,
    pub hardware: String,
    pub name: String,
    pub primary: bool,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub rotation: u16,
    pub refresh_millihz: u32,
    /// Platform mode selection data, never a live handle or mode-array index.
    pub mode: String,
}

impl Screen {
    fn rect(&self) -> Rect {
        Rect::new(self.x.into(), self.y.into(), self.width.into(), self.height.into())
    }

    pub fn same_mode(&self, other: &Self) -> bool {
        self.width == other.width
            && self.height == other.height
            && self.pixel_width == other.pixel_width
            && self.pixel_height == other.pixel_height
            && self.rotation == other.rotation
            && self.refresh_millihz == other.refresh_millihz
    }
}

/// A virtual panel can bridge two physical components. Check connectivity
/// against the *live* desktop before a write, not against the saved subset.
pub fn valid(screens: &[Screen]) -> bool {
    let text = |s: &str, max| !s.is_empty() && s.len() <= max && !s.chars().any(char::is_control);
    !screens.is_empty()
        && screens.len() <= 32
        && screens.iter().filter(|d| d.primary).count() == 1
        && screens.windows(2).all(|w| w[0].key < w[1].key)
        && screens.iter().enumerate().all(|(i, d)| {
            text(&d.key, 1024)
                && text(&d.hardware, 1024)
                && text(&d.name, 256)
                && text(&d.mode, 4096)
                && d.primary == (d.x == 0 && d.y == 0)
                && d.x.unsigned_abs() <= 1_048_576
                && d.y.unsigned_abs() <= 1_048_576
                && [d.width, d.height, d.pixel_width, d.pixel_height]
                    .into_iter()
                    .all(|size| (1..=65536).contains(&size))
                && matches!(d.rotation, 0 | 90 | 180 | 270)
                && d.refresh_millihz <= 2_000_000
                && !screens[..i].iter().any(|other| overlaps(other.rect(), d.rect()))
        })
}

pub fn same_devices(a: &[Screen], b: &[Screen]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.key == y.key && x.hardware == y.hardware)
}

/// Display names and mode handles can change on reboot. Do not treat those
/// as an instruction to change what is already the requested picture.
pub fn same_layout(a: &[Screen], b: &[Screen]) -> bool {
    same_devices(a, b)
        && a.iter()
            .zip(b)
            .all(|(x, y)| x.primary == y.primary && x.x == y.x && x.y == y.y && x.same_mode(y))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Desktop {
    pub screens: Vec<Screen>,
    pub native: NativeConfiguration,
}

impl Desktop {
    /// Match native sources one-to-one with the active inventory. A missing
    /// identity must never fall back to order, product name or desktop bounds.
    pub fn capture(
        mut native: NativeConfiguration,
        visible: &[DisplayInfo],
        mut details: impl FnMut(&DisplayInfo) -> Result<(String, String, u32), DisplayError>,
    ) -> Result<Self, DisplayError> {
        native.canonicalize();
        if native.displays.len() > 256
            || native.displays.windows(2).any(|w| w[0].key == w[1].key)
            || native.sources().count() != visible.len()
        {
            return Err(ArrangementError::Changed.into());
        }
        let mut screens = Vec::new();
        for source in native.sources() {
            let info = visible
                .iter()
                .find(|d| d.key == source.key)
                .ok_or(ArrangementError::Changed)?;
            let r = source.bounds;
            if r != info.bounds
                || source.primary != info.is_primary
                || ![r.x, r.y, r.w, r.h].into_iter().all(valid_integer)
            {
                return Err(ArrangementError::Changed.into());
            }
            if info.is_virtual
                || native
                    .displays
                    .iter()
                    .any(|d| d.mirror_of.as_ref() == Some(&source.key))
            {
                continue;
            }
            let (hardware, mode, refresh_millihz) = details(info)?;
            screens.push(Screen {
                key: info.key.clone(),
                hardware,
                name: info.name.clone(),
                primary: info.is_primary,
                x: r.x as i32,
                y: r.y as i32,
                width: r.w as u32,
                height: r.h as u32,
                pixel_width: info.pixel_width,
                pixel_height: info.pixel_height,
                rotation: info.rotation_deg,
                refresh_millihz,
                mode,
            });
        }
        if !valid(&screens) {
            return Err(ArrangementError::Invalid.into());
        }
        Ok(Self { screens, native })
    }

    pub fn mirrored(&self) -> bool {
        self.native.displays.iter().any(|d| d.mirror_of.is_some())
    }

    pub fn validate_target(&self, target: &[Screen]) -> Result<(), DisplayError> {
        if self.mirrored() || !valid(&self.screens) || !valid(target) {
            return Err(ArrangementError::Invalid.into());
        }
        if !same_devices(&self.screens, target) {
            return Err(ArrangementError::Changed.into());
        }
        let mut rectangles = Vec::with_capacity(self.native.displays.len());
        for d in &self.native.displays {
            if let Some(i) = self.screens.iter().position(|s| s.key == d.key) {
                let current = &self.screens[i];
                if d.bounds != current.rect() || d.primary != current.primary {
                    return Err(ArrangementError::Changed.into());
                }
                rectangles.push(target[i].rect());
            } else {
                rectangles.push(d.bounds);
            }
        }
        if self
            .screens
            .iter()
            .any(|s| !self.native.displays.iter().any(|d| d.key == s.key))
        {
            return Err(ArrangementError::Changed.into());
        }
        validate_rectangles(&rectangles)?;
        Ok(())
    }

    fn compatible(&self, other: &Self) -> bool {
        same_devices(&self.screens, &other.screens)
            && !other.mirrored()
            && self.native.displays.len() == other.native.displays.len()
            && self
                .native
                .displays
                .iter()
                .zip(&other.native.displays)
                .all(|(a, b)| a == b || (a.key == b.key && self.screens.iter().any(|s| s.key == a.key)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strategy {
    Atomic,
    RotateFirst,
}

#[derive(Clone, Copy, Debug)]
pub enum Step<'a> {
    Rotate(&'a Screen),
    Configure(&'a [Screen]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    Stale,
    Unsupported,
    Failed,
    RollbackFailed,
}

impl From<DisplayError> for Failure {
    fn from(error: DisplayError) -> Self {
        match error {
            DisplayError::Unsupported => Self::Unsupported,
            DisplayError::Arrangement(ArrangementError::Changed) => Self::Stale,
            _ => Self::Failed,
        }
    }
}

/// Only a reviewed, exact snapshot can enter here. Never retry a write on a
/// newly discovered target. Rollback has the same identity and policy fences.
pub fn restore(
    backend: &dyn DisplayBackend,
    expected: &Desktop,
    target: &[Screen],
    authorized: &dyn Fn() -> bool,
) -> Result<(), Failure> {
    let mut live = backend.physical_desktop()?;
    if live != *expected || !authorized() {
        return Err(Failure::Stale);
    }
    let mut attempted = false;
    let result = execute(backend, &mut live, target, authorized, &mut attempted);
    if result.is_ok() || !attempted {
        return result;
    }
    // A rejected stage may already have taken effect. A second outside edit,
    // panel replacement or lost authority is never permission to compensate.
    let Ok(mut observed) = backend.physical_desktop() else {
        return Err(Failure::RollbackFailed);
    };
    if observed != live || !expected.compatible(&observed) {
        return Err(Failure::RollbackFailed);
    }
    if !same_layout(&observed.screens, &expected.screens)
        && (!authorized() || execute(backend, &mut observed, &expected.screens, authorized, &mut attempted).is_err())
    {
        return Err(Failure::RollbackFailed);
    }
    result
}

fn execute(
    backend: &dyn DisplayBackend,
    live: &mut Desktop,
    target: &[Screen],
    authorized: &dyn Fn() -> bool,
    attempted: &mut bool,
) -> Result<(), Failure> {
    live.validate_target(target)?;
    let strategy = backend.physical_strategy(live, target)?;
    let mut stage = |live: &mut Desktop, step: Step<'_>| -> Result<(), Failure> {
        if !authorized() {
            return Err(Failure::Stale);
        }
        let result = backend
            .apply_physical_step(live, step, authorized)
            .map_err(Failure::from);
        // Changed is reserved for refusal *before* submission. In particular,
        // never roll an outside edit back to the user's stale preview.
        if result == Err(Failure::Stale) {
            return result;
        }
        *attempted = true;
        let next = backend.physical_desktop()?;
        if !live.compatible(&next) {
            return Err(Failure::RollbackFailed);
        }
        if let Step::Rotate(s) = step
            && live
                .screens
                .iter()
                .zip(&next.screens)
                .any(|(a, b)| a.key != s.key && !a.same_mode(b))
        {
            return Err(Failure::RollbackFailed);
        }
        *live = next;
        result
    };
    if strategy == Strategy::RotateFirst {
        for (i, desired) in target.iter().enumerate() {
            if live.screens[i].rotation != desired.rotation {
                stage(live, Step::Rotate(desired))?;
                if live.screens[i].rotation != desired.rotation {
                    return Err(Failure::Failed);
                }
            }
        }
    }
    if !same_layout(&live.screens, target) {
        live.validate_target(target)?;
        stage(live, Step::Configure(target))?;
    }
    if !same_layout(&live.screens, target) {
        return Err(Failure::Failed);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
