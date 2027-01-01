//! A protection restore never enters visibility.rs's hide/reconnect policy.
//! Reuse its checked mode packets, but bind them only to today's active CCD
//! paths and submit all changes in one validated, non-persistent operation.
use super::{arrangement, edid, enumerate, visibility::Packet};
use crate::{
    DisplayError, DisplayInfo,
    arrangement::{ArrangementError, NativeConfiguration},
    physical::{Desktop, Screen, Step, Strategy},
};

fn fingerprint(info: &DisplayInfo) -> Result<String, DisplayError> {
    // GDI numbers are reassigned. Require the actual device interface path
    // plus EDID for a replaceable external panel (including its serial block).
    if !info.key.starts_with(r"\\?\") {
        return Err(DisplayError::Unsupported);
    }
    let Some(bytes) = enumerate::read_edid(&info.key) else {
        return if info.is_builtin {
            Ok("win:internal".into())
        } else {
            Err(DisplayError::Unsupported)
        };
    };
    let data = edid::parse(&bytes).ok_or(DisplayError::Unsupported)?;
    let (descriptors, _) = bytes[54..126].as_chunks::<18>();
    let serial = descriptors
        .iter()
        .find(|row| row[..4] == [0, 0, 0, 0xff])
        .map_or(&[][..], |s| &s[5..]);
    Ok(format!(
        "win:{}:{}:{}:{}:{serial:x?}",
        info.is_builtin, data.manufacturer, data.product, data.serial
    ))
}

fn read() -> Result<(Desktop, arrangement::Snapshot), DisplayError> {
    let mut snapshot = arrangement::read()?;
    let native = NativeConfiguration {
        displays: std::mem::take(&mut snapshot.configuration.displays),
    };
    let current = Desktop::capture(native, &snapshot.visible, |info| {
        let i = snapshot
            .keys
            .iter()
            .position(|k| k == &info.key)
            .ok_or(ArrangementError::Changed)?;
        let path = &snapshot.paths[i];
        if !path.targetInfo.targetAvailable.as_bool() {
            return Err(ArrangementError::Changed.into());
        }
        let packet = Packet::capture(snapshot.format, path, &snapshot.modes)?;
        let mode = serde_json::to_string(&packet).map_err(|_| DisplayError::Unsupported)?;
        Ok((fingerprint(info)?, mode, packet.refresh_millihz()))
    })?;
    Ok((current, snapshot))
}

pub(super) fn desktop() -> Result<Desktop, DisplayError> {
    read().map(|(current, _)| current)
}

fn decode(screen: &Screen) -> Result<Packet, DisplayError> {
    let packet: Packet = serde_json::from_str(&screen.mode).map_err(|_| DisplayError::Unsupported)?;
    if !packet.matches_screen(screen) {
        return Err(DisplayError::Unsupported);
    }
    Ok(packet)
}

pub(super) fn strategy(current: &Desktop, target: &[Screen]) -> Result<Strategy, DisplayError> {
    for screen in target.iter().chain(&current.screens) {
        decode(screen)?;
    }
    Ok(Strategy::Atomic)
}

fn stage(snapshot: &mut arrangement::Snapshot, current: &Desktop, target: &[Screen]) -> Result<(), DisplayError> {
    current.validate_target(target)?;
    let mut modes = Vec::with_capacity(snapshot.modes.len());
    for (key, path) in snapshot.keys.iter().zip(&mut snapshot.paths) {
        let packet = match current.screens.iter().position(|s| &s.key == key) {
            Some(i) if !current.screens[i].same_mode(&target[i]) => decode(&target[i])?,
            Some(i) => {
                let mut live = Packet::capture(snapshot.format, path, &snapshot.modes)?;
                live.move_to(&target[i]);
                live
            }
            // An unmodified virtual path must stay in the complete submission.
            None => Packet::capture(snapshot.format, path, &snapshot.modes)?,
        };
        let (rebuilt, index) = packet.append(snapshot.format, *path, &mut modes)?;
        *path = rebuilt;
        *snapshot.sources.get_mut(key).ok_or(ArrangementError::Changed)? = index;
    }
    snapshot.modes = modes;
    Ok(())
}

pub(super) fn apply(expected: &Desktop, step: Step<'_>, authorized: &dyn Fn() -> bool) -> Result<(), DisplayError> {
    let Step::Configure(target) = step else {
        return Err(DisplayError::Unsupported);
    };
    let (current, mut snapshot) = read()?;
    if current != *expected || !authorized() {
        return Err(ArrangementError::Changed.into());
    }
    stage(&mut snapshot, &current, target)?;
    snapshot.submit(&snapshot.keys, || {
        // Between SDC_VALIDATE and SDC_APPLY, re-read all mode/identity data
        // as well as the per-path target check performed by submit itself.
        if desktop()? != current || !authorized() {
            return Err(ArrangementError::Changed.into());
        }
        Ok(())
    })
}
