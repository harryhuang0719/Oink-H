//! Quartz has no public rotation setter. Rotate only the freshly resolved
//! physical UUID using BetterDisplay's CLI, then select modes and origins
//! together in the existing isolated, session-scoped Quartz writer.
use super::{arrangement, check, describe, origin_helper};
use crate::{
    DisplayError,
    arrangement::ArrangementError,
    physical::{Desktop, Screen, Step, Strategy},
};
use objc2::MainThreadMarker;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFRetained};
use objc2_core_graphics::{
    CGConfigureDisplayOrigin, CGConfigureDisplayWithDisplayMode, CGDirectDisplayID, CGDisplayCopyAllDisplayModes,
    CGDisplayCopyDisplayMode, CGDisplayIsActive, CGDisplayIsInMirrorSet, CGDisplayMode, CGDisplayModelNumber,
    CGDisplaySerialNumber, CGDisplayVendorNumber, kCGDisplayShowDuplicateLowResolutionModes,
};
use std::{
    collections::BTreeMap,
    io::Read,
    os::unix::{fs::PermissionsExt, net::UnixStream},
    path::Path,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const BETTER_DISPLAY: &str = "/Applications/BetterDisplay.app/Contents/MacOS/BetterDisplay";
const POLL: Duration = Duration::from_millis(25);

fn refresh(mode: &CGDisplayMode) -> u32 {
    (CGDisplayMode::refresh_rate(Some(mode)) * 1000.).round() as u32
}

fn read() -> Result<(Desktop, BTreeMap<String, CGDirectDisplayID>), DisplayError> {
    let (native, ids) = arrangement::read()?;
    let visible = native.sources().map(|d| describe(ids[&d.key])).collect::<Vec<_>>();
    let desktop = Desktop::capture(native, &visible, |info| {
        let id = ids[&info.key];
        let vendor = CGDisplayVendorNumber(id);
        let product = CGDisplayModelNumber(id);
        let serial = CGDisplaySerialNumber(id);
        if !CGDisplayIsActive(id) || CGDisplayIsInMirrorSet(id) || (!info.is_builtin && vendor == 0 && product == 0) {
            return Err(DisplayError::Unsupported);
        }
        let mode = CGDisplayCopyDisplayMode(id).ok_or(ArrangementError::Changed)?;
        Ok((
            format!("mac:{}:{vendor}:{product}:{serial}", info.is_builtin),
            CGDisplayMode::io_display_mode_id(Some(&mode)).to_string(),
            refresh(&mode),
        ))
    })?;
    if arrangement::configuration()? != desktop.native {
        return Err(ArrangementError::Changed.into());
    }
    Ok((desktop, ids))
}

pub(super) fn desktop() -> Result<Desktop, DisplayError> {
    read().map(|(desktop, _)| desktop)
}

fn trusted_cli() -> bool {
    let path = Path::new(BETTER_DISPLAY);
    path.canonicalize().is_ok_and(|p| p == path)
        && path.metadata().is_ok_and(|m| {
            let mode = m.permissions().mode();
            m.is_file() && mode & 0o111 != 0 && mode & 0o022 == 0
        })
}

pub(super) fn strategy(current: &Desktop, target: &[Screen]) -> Result<Strategy, DisplayError> {
    if target.iter().any(|s| s.mode.parse::<i32>().is_err())
        || (current
            .screens
            .iter()
            .zip(target)
            .any(|(a, b)| a.rotation != b.rotation)
            && !trusted_cli())
    {
        return Err(DisplayError::Unsupported);
    }
    Ok(Strategy::RotateFirst)
}

// https://betterdisplay.pro/guide/integration/cli-reference/ — a UUID comes
// from ColorSync, not an index, display name, transient CG ID or CLI guess.
fn arguments(uuid: &str, rotation: Option<u16>) -> Result<[String; 3], DisplayError> {
    if uuid.len() != 36
        || !uuid.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
        || !uuid.bytes().any(|c| c != b'-' && c != b'0')
        || rotation.is_some_and(|r| !matches!(r, 0 | 90 | 180 | 270))
    {
        return Err(DisplayError::Unsupported);
    }
    Ok([
        if rotation.is_some() { "set" } else { "get" }.into(),
        format!("-UUID={uuid}"),
        rotation.map_or_else(|| "-rotation".into(), |r| format!("-rotation={r}")),
    ])
}

fn cli(uuid: &str, rotation: Option<u16>) -> Result<Option<u16>, DisplayError> {
    if !trusted_cli() {
        return Err(DisplayError::Unsupported);
    }
    let args = arguments(uuid, rotation)?;
    let run = || -> std::io::Result<Option<u16>> {
        let (output, writer) = UnixStream::pair()?;
        output.set_read_timeout(Some(Duration::from_millis(100)))?;
        let mut child = Command::new(BETTER_DISPLAY)
            .args(args)
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::from(std::os::fd::OwnedFd::from(writer)))
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return Err(std::io::ErrorKind::Unsupported.into()),
                Ok(None) if Instant::now() < deadline => thread::sleep(POLL),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
            }
        }
        if rotation.is_some() {
            return Ok(None);
        }
        let mut data = String::new();
        output.take(32).read_to_string(&mut data)?;
        // Require exactly one sensor value; never accept a list of matches.
        if data.len() >= 32 {
            return Ok(None);
        }
        Ok(data.trim().parse().ok())
    };
    run().map_err(|_| DisplayError::Unsupported)
}

fn rotate(expected: &Desktop, desired: &Screen, authorized: &dyn Fn() -> bool) -> Result<(), DisplayError> {
    let observed = desktop()?;
    if observed != *expected || observed.mirrored() {
        return Err(ArrangementError::Changed.into());
    }
    let panel = observed
        .screens
        .iter()
        .find(|d| d.key == desired.key && d.hardware == desired.hardware)
        .ok_or(ArrangementError::Changed)?;
    if cli(&panel.key, None)? != Some(panel.rotation) {
        return Err(DisplayError::Unsupported);
    }
    // The read-only command can take time. Recheck topology and authority
    // immediately before submitting the only potentially mutating command.
    if desktop()? != *expected || !authorized() {
        return Err(ArrangementError::Changed.into());
    }
    cli(&panel.key, Some(desired.rotation))?;
    Ok(())
}

pub(super) fn apply(expected: &Desktop, step: Step<'_>, authorized: &dyn Fn() -> bool) -> Result<(), DisplayError> {
    if MainThreadMarker::new().is_some() || !authorized() {
        return Err(ArrangementError::Changed.into());
    }
    let result = match step {
        Step::Rotate(screen) => rotate(expected, screen, authorized),
        Step::Configure(target) => origin_helper::restore(expected, target),
    };
    if matches!(result, Err(DisplayError::Arrangement(ArrangementError::Changed))) {
        return result;
    }
    // WindowServer can acknowledge before the owner's Quartz cache catches
    // up. Wait only on the exact old image, never reissue the command.
    let deadline = Instant::now() + Duration::from_millis(650);
    while Instant::now() < deadline && desktop().is_ok_and(|d| d == *expected) {
        thread::sleep(POLL);
    }
    result
}

fn oriented(w: usize, h: usize, target: &Screen) -> (u32, u32) {
    if matches!(target.rotation, 90 | 270) && (w > h) != (target.width > target.height) {
        (h as u32, w as u32)
    } else {
        (w as u32, h as u32)
    }
}

fn select_mode(id: CGDirectDisplayID, desired: &Screen) -> Result<CFRetained<CGDisplayMode>, DisplayError> {
    let saved_id = desired.mode.parse::<i32>().map_err(|_| DisplayError::Unsupported)?;
    // SAFETY: immutable framework key; both arrays contain one CF object.
    let options = CFDictionary::from_slices(
        &[unsafe { kCGDisplayShowDuplicateLowResolutionModes }],
        &[CFBoolean::new(true)],
    );
    // SAFETY: the option is a documented CFString -> CFBoolean entry.
    let modes =
        unsafe { CGDisplayCopyAllDisplayModes(id, Some(options.as_opaque())) }.ok_or(DisplayError::Unsupported)?;
    // SAFETY: CoreGraphics returns an immutable array of CGDisplayMode objects.
    let modes = unsafe { modes.cast_unchecked::<CGDisplayMode>() };
    let mut candidates = modes.iter().filter(|mode| {
        oriented(
            CGDisplayMode::width(Some(mode)),
            CGDisplayMode::height(Some(mode)),
            desired,
        ) == (desired.width, desired.height)
            && oriented(
                CGDisplayMode::pixel_width(Some(mode)),
                CGDisplayMode::pixel_height(Some(mode)),
                desired,
            ) == (desired.pixel_width, desired.pixel_height)
            && refresh(mode) == desired.refresh_millihz
    });
    let first = candidates.next().ok_or(DisplayError::Unsupported)?;
    if CGDisplayMode::io_display_mode_id(Some(&first)) == saved_id {
        return Ok(first);
    }
    let Some(second) = candidates.next() else {
        return Ok(first);
    };
    std::iter::once(second)
        .chain(candidates)
        .find(|m| CGDisplayMode::io_display_mode_id(Some(m)) == saved_id)
        .ok_or(DisplayError::Unsupported)
}

/// Runs only in the parent-authenticated helper. No persisted value is ever
/// used as a Quartz handle. All mode lookups precede the first staging call.
pub(super) fn configure(expected: &Desktop, target: &[Screen]) -> Result<(), DisplayError> {
    let (current, ids) = read()?;
    if current != *expected {
        return Err(ArrangementError::Changed.into());
    }
    current.validate_target(target)?;
    let mut modes = Vec::new();
    for (a, b) in current.screens.iter().zip(target) {
        if a.rotation != b.rotation {
            return Err(ArrangementError::Changed.into());
        }
        if !a.same_mode(b) {
            let id = ids[&a.key];
            modes.push((id, select_mode(id, b)?));
        }
    }
    let (fresh, handles) = arrangement::read()?;
    if fresh != current.native || handles != ids {
        return Err(ArrangementError::Changed.into());
    }
    arrangement::configure(|config| {
        for (id, mode) in &modes {
            check(
                // SAFETY: fresh matching display/mode and a live Quartz transaction.
                unsafe { CGConfigureDisplayWithDisplayMode(config, *id, Some(mode), None) },
                "CGConfigureDisplayWithDisplayMode",
            )?;
        }
        // Vacate the old main origin before placing the new primary at (0,0).
        for primary in [false, true] {
            for (a, b) in current.screens.iter().zip(target) {
                if b.primary != primary || (a.x, a.y, a.primary) == (b.x, b.y, b.primary) && a.same_mode(b) {
                    continue;
                }
                check(
                    // SAFETY: fresh matching physical ID; validated integer coordinates.
                    unsafe { CGConfigureDisplayOrigin(config, ids[&a.key], b.x, b.y) },
                    "CGConfigureDisplayOrigin",
                )?;
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rotation_requires_a_single_quartz_uuid_and_an_absolute_quarter_turn() {
        let id = "01234567-89AB-CDEF-0123-456789ABCDEF";
        assert_eq!(
            arguments(id, Some(90)).unwrap(),
            ["set", "-UUID=01234567-89AB-CDEF-0123-456789ABCDEF", "-rotation=90"]
        );
        assert_eq!(arguments(id, None).unwrap()[2], "-rotation");
        for bad in [
            "",
            "1",
            "Display 2",
            "-displayWithMainStatus",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert!(arguments(bad, Some(90)).is_err());
        }
        assert!(arguments(id, Some(45)).is_err());
    }
}
