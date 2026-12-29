//! A fullscreen viewer can enlarge its Mac display into a paired computer's
//! space. Resolve that collision on the dedicated display before the layout
//! observer gets a chance to translate a whole computer.
use crate::{
    config_module::{AppliedState, ConfigModule, DisplayDock, DockStatus},
    node::{Inner, Node, lock},
};
use oink_display::{
    arrangement::{NativeConfiguration, NativeOrigin, overlaps},
    layout::{Layout, ScreenId},
};
use oink_foundation::{DeviceId, Point, Rect, session::Boot, window_share::WindowRect};
use std::sync::{Arc, Weak};

/// Retain the user's position across automatic corrections. A manual move
/// between mode changes becomes the new preference.
#[derive(Default)]
pub(super) struct Placement {
    adjusted: Option<(Point, Point)>,
}

fn origin(rect: WindowRect) -> Point {
    Point::new(rect.x, rect.y)
}

impl Placement {
    fn desired(&self, before: Option<WindowRect>, current: WindowRect) -> Point {
        if let Some((preferred, applied)) = self.adjusted
            && before.map(origin) == Some(applied)
        {
            return preferred;
        }
        origin(before.unwrap_or(current))
    }

    /// Called under the platform observation gate, on the blocking worker.
    /// No valid plan (including a mirrored or stale display) means no OS edit.
    pub(super) fn arrange(
        &mut self,
        node: &Node,
        key: &str,
        desktop: Option<&NativeConfiguration>,
        before: Option<WindowRect>,
        current: WindowRect,
    ) {
        let desired = if before.is_none() {
            node.saved_extension_origin(key).unwrap_or_else(|| origin(current))
        } else {
            self.desired(before, current)
        };
        self.adjusted = None;
        let Some(backend) = node.inner.display_backend.as_ref() else {
            return;
        };
        let Ok(native) = backend.native_configuration() else {
            return;
        };
        let Some(target) = native.sources().find(|d| d.key == key) else {
            return;
        };
        if target.bounds != Rect::new(current.x, current.y, current.width, current.height) {
            return;
        }
        let (layout, _, _) = node.layout();
        let Some(origins) = plan(&layout, node.id(), desktop.unwrap_or(&native), &native, key, desired) else {
            return;
        };
        let Some(next) = origins.iter().find(|o| o.key == key).map(|o| o.origin) else {
            return;
        };
        if native
            .sources()
            .zip(&origins)
            .any(|(display, position)| position.origin != Point::new(display.bounds.x, display.bounds.y))
        {
            // The backend revalidates the snapshot and writes in another
            // process. Moving it from its owning Quartz process can deadlock.
            if let Err(error) = backend.apply_native_origins(&native, &origins) {
                tracing::warn!(%error, "could not place the extended display clear of paired screens");
                return;
            }
            tracing::info!("positioned the extended display to preserve cross-screen routes");
        }
        if next != desired {
            self.adjusted = Some((desired, next));
        }
    }
}

fn dock_origins(
    desktop: &NativeConfiguration,
    native: &NativeConfiguration,
    key: &str,
    bounds: Rect,
    viewer: Rect,
    seam: Seam,
) -> Option<(Point, Vec<NativeOrigin>)> {
    if !native.sources().any(|d| d.key == key && d.bounds == bounds) {
        return None;
    }
    let anchors = desktop.displays.iter().filter(|d| d.key != key).map(|d| d.bounds);
    let desired = seam.fit(viewer, bounds, anchors)?;
    let origins = native.extension_origins(desktop, key, desired, &[]).ok()?;
    origins
        .iter()
        .any(|o| o.key == key && o.origin == desired)
        .then_some((desired, origins))
}

/// Contact is measured in the Mac's native coordinate system. A viewer
/// tucked into a corner may touch two displays: use its longest shared edge.
#[derive(Clone, Copy, Debug)]
struct Seam {
    vertical: bool,
    leading: bool,
    line: f64,
    start: f64,
    end: f64,
}

impl Seam {
    fn find(viewer: Rect, anchors: impl Iterator<Item = Rect>) -> Option<Self> {
        let mut longest = 0.;
        let mut best = None;
        for anchor in anchors {
            if viewer.right().min(anchor.right()) - viewer.x.max(anchor.x) > 0.5
                && viewer.bottom().min(anchor.bottom()) - viewer.y.max(anchor.y) > 0.5
            {
                return None;
            }
            for (vertical, leading, line, edge, start, end) in [
                (
                    true,
                    true,
                    anchor.x,
                    viewer.right(),
                    anchor.y.max(viewer.y),
                    anchor.bottom().min(viewer.bottom()),
                ),
                (
                    true,
                    false,
                    anchor.right(),
                    viewer.x,
                    anchor.y.max(viewer.y),
                    anchor.bottom().min(viewer.bottom()),
                ),
                (
                    false,
                    true,
                    anchor.y,
                    viewer.bottom(),
                    anchor.x.max(viewer.x),
                    anchor.right().min(viewer.right()),
                ),
                (
                    false,
                    false,
                    anchor.bottom(),
                    viewer.y,
                    anchor.x.max(viewer.x),
                    anchor.right().min(viewer.right()),
                ),
            ] {
                // Allow only sub-point rounding, never close an intentional gap.
                let span = end - start;
                if (line - edge).abs() > 0.5 || span < 1. || span < longest {
                    continue;
                }
                if span == longest {
                    best = None;
                } else {
                    longest = span;
                    best = Some(Self {
                        vertical,
                        leading,
                        line,
                        start,
                        end,
                    });
                }
            }
        }
        best
    }

    fn touches(self, rect: Rect) -> bool {
        let (edge, start, end) = if self.vertical {
            (if self.leading { rect.right() } else { rect.x }, rect.y, rect.bottom())
        } else {
            (if self.leading { rect.bottom() } else { rect.y }, rect.x, rect.right())
        };
        edge == self.line && end.min(self.end) - start.max(self.start) >= 1.
    }

    fn fit(self, viewer: Rect, size: Rect, anchors: impl Iterator<Item = Rect> + Clone) -> Option<Point> {
        let (preferred, length) = if self.vertical {
            (viewer.y.round(), size.h)
        } else {
            (viewer.x.round(), size.w)
        };
        let aligned = self.line
            - if self.leading {
                if self.vertical { size.w } else { size.h }
            } else {
                0.
            };
        // Feasible intervals along the original seam end at obstacle edges.
        // Slide only along this seam; another edge is an independent display.
        let breaks = anchors.clone().flat_map(|r| {
            if self.vertical {
                [r.y - length, r.bottom()]
            } else {
                [r.x - length, r.right()]
            }
        });
        [preferred, self.start.round(), self.end.round() - length]
            .into_iter()
            .chain(breaks)
            .filter_map(|along| {
                let (x, y) = if self.vertical {
                    (aligned, along)
                } else {
                    (along, aligned)
                };
                let rect = Rect::new(x, y, size.w, size.h);
                (self.touches(rect) && !anchors.clone().any(|r| overlaps(rect, r)))
                    .then_some(((along - preferred).abs(), Point::new(x, y)))
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, p)| p)
    }
}

fn viewer_rect(layout: &Layout, local: DeviceId, target: &ScreenId) -> Option<Rect> {
    let (offset, scale) = layout.device_transform(local)?;
    let mut screens = layout.screens.iter().filter(|s| s.id.device == target.device);
    let viewer = screens.next()?;
    if !scale.is_finite()
        || scale <= 0.
        || viewer.id != *target
        || !viewer.primary
        || !viewer.participates_in_geometry()
        || screens.next().is_some()
    {
        return None;
    }
    let r = viewer.rect;
    Some(Rect::new(
        (r.x - offset.x) / scale,
        (r.y - offset.y) / scale,
        r.w / scale,
        r.h / scale,
    ))
}

impl ConfigModule {
    fn dock_candidate(&self, state: &AppliedState, local: DeviceId, boot: Boot, key: &str) -> Option<DisplayDock> {
        let peer = boot.device_id;
        if state.paused
            || state.emergency
            || state.members.len() != 2
            || !state.members.contains(&local)
            || !state.members.contains(&peer)
            || peer == local
            || !self.display_members_current()
        {
            return None;
        }
        let members = self.members();
        let member = members
            .members
            .iter()
            .find(|m| m.device == peer && m.online && !m.is_self)?;
        let facts = member.facts.as_ref()?;
        if facts.os().ok()?.0 != "windows"
            || oink_network::wire_identity::read_boot(&facts.boot().ok()?).ok()? != boot
            || facts.group().ok()?.0 != state.group.0
            || facts.pause().ok()?.is_some_and(|p| p.paused() != Ok(false))
        {
            return None;
        }
        let target = ScreenId::new(peer, facts.single_native_display().ok()??.0);
        let displays = facts.displays().ok()?.0;
        let [fact] = displays.as_slice() else { return None };
        let display = crate::agent_api::display_fact(fact)?;
        let layout = &state.layout;
        let panel = layout.screen(&target)?;
        let source = ScreenId::new(local, key);
        let owner = state.live_owners.get(&local)?;
        let viewer_owner = state.live_owners.get(&peer)?;
        if display.key.is_empty()
            || display.key != target.display
            || !display.is_primary
            || display.is_virtual
            || display.bounds != panel.local
            || !viewer_owner.screen_shared
            || !viewer_owner.screen(panel).enabled
            || !owner.screen_shared
            || layout.screen(&source).is_some_and(|s| !owner.screen(s).enabled)
            || (layout.screen(&source).is_none() && owner.screens.get(key).is_some_and(|s| !s.enabled))
        {
            return None;
        }
        let viewer = viewer_rect(layout, local, &target)?;
        Some(DisplayDock {
            source,
            target,
            boot,
            viewer,
            roster_digest: state.roster_digest,
            viewer_token: facts.native_arrangement_token().ok()??.0,
            desktop: state.layout.clone(),
        })
    }

    /// Called on the source, not the viewer. A resize can leave the previous
    /// published extent for one observer turn. Either extent is valid as long
    /// as it still occupies the original seam on the same two live devices.
    pub(crate) fn display_dock_current(&self, peer: DeviceId, key: &str, target: &str) -> bool {
        self.display_dock_status(peer, key, target) == DockStatus::Current
    }

    pub(crate) fn display_dock_status(&self, peer: DeviceId, key: &str, target: &str) -> DockStatus {
        let Some(dock) = self.display_dock() else {
            return DockStatus::Revoked;
        };
        // Read the publication after its C0 proof. Otherwise the first
        // Current can be paired with an offline snapshot missing the viewer
        // owner, turning a harmless handoff into a terminal disagreement.
        let proof = self.display_workspace_link(dock.boot);
        let state = self.applied();
        if dock.source.display != key
            || dock.target.device != peer
            || dock.target.display != target
            || state.paused
            || state.emergency
            || state.roster_digest != dock.roster_digest
            || !self.display_members_current()
            || !dock.same_desktop(&state.layout, &self.local_displays().displays)
            || !state.live_owners.get(&dock.source.device).is_some_and(|owner| {
                owner.screen_shared
                    && state.layout.screen(&dock.source).is_some_and(|source| {
                        owner.screen(source).enabled && dock.seam(&state).is_some_and(|seam| seam.touches(source.local))
                    })
            })
        {
            return DockStatus::Revoked;
        }
        // Retain the receipt while C0 catches up. Only a new authenticated
        // single-panel observation can change Waiting to Current.
        let link = match proof {
            Ok(link) => link,
            Err(status) => return status,
        };
        let current = self.dock_candidate(&state, dock.source.device, dock.boot, key);
        if !self.display_dock().is_some_and(|d| Arc::ptr_eq(&d, &dock)) {
            return DockStatus::Revoked;
        }
        match self.display_workspace_link(dock.boot) {
            Err(status) => status,
            Ok(now) if now != link => DockStatus::Waiting,
            Ok(_)
                if current.is_some_and(|candidate| {
                    candidate.boot == dock.boot
                        && candidate.target == dock.target
                        && candidate.viewer == dock.viewer
                        && candidate.viewer_token == dock.viewer_token
                }) =>
            {
                DockStatus::Current
            }
            // A positive disagreement on the same live link (including
            // withdrawn CCD proof) is terminal.
            Ok(_) => DockStatus::Revoked,
        }
    }
}

impl DisplayDock {
    fn same_desktop(&self, layout: &Layout, local: &[oink_display::DisplayInfo]) -> bool {
        let anchors = self.desktop.screens.iter().filter(|s| s.id != self.source);
        let physical = anchors.clone().filter(|s| s.id.device == self.source.device);
        layout.screens.len() == anchors.clone().count() + 1
            && local.len() == physical.clone().count() + 1
            && local
                .iter()
                .any(|d| d.key == self.source.display && d.is_virtual && !d.is_primary)
            && anchors.clone().all(|s| {
                layout.screen(&s.id).is_some_and(|now| {
                    now.local == s.local
                        && now.rect == s.rect
                        && now.primary == s.primary
                        && now.device_hidden == s.device_hidden
                        && now.screen_hidden == s.screen_hidden
                })
            })
            && physical.clone().all(|s| {
                local
                    .iter()
                    .any(|d| d.key == s.id.display && !d.is_virtual && d.is_primary == s.primary && d.bounds == s.local)
            })
    }

    pub(super) fn candidate(node: &Node, peer: DeviceId, key: &str) -> Option<Self> {
        let group = node.link_config().ok()?;
        if group.display_dock().is_some()
            || group
                .local_displays()
                .displays
                .iter()
                .any(|d| d.is_virtual && d.key != key)
            || group.extension_hidden(key.to_owned()).ok()?
        {
            return None;
        }
        let boot = group.display_workspace_boot(peer)?;
        group.dock_candidate(&group.applied(), node.id(), boot, key)
    }

    fn seam(&self, state: &AppliedState) -> Option<Seam> {
        let owner = state.live_owners.get(&self.source.device)?;
        Seam::find(
            self.viewer,
            state
                .layout
                .screens
                .iter()
                .filter(|s| s.id.device == self.source.device && s.id != self.source && owner.screen(s).enabled)
                .map(|s| s.local),
        )
    }

    pub(super) fn position(
        &self,
        node: &Node,
        desktop: &NativeConfiguration,
        current: WindowRect,
    ) -> Result<Option<Point>, String> {
        let Some(backend) = node.inner.display_backend.as_ref() else {
            return Ok(None);
        };
        let Ok(native) = backend.native_configuration() else {
            return Ok(None);
        };
        let state = node.link_config().map_err(|_| super::screen::IDENTITY_LOST)?.applied();
        let Some(seam) = self.seam(&state) else { return Ok(None) };
        let key = &self.source.display;
        let anchors = desktop.displays.iter().filter(|d| d.key != *key);
        let mut published = state
            .layout
            .screens
            .iter()
            .filter(|s| s.id.device == self.source.device && s.id != self.source);
        if anchors.clone().count() != published.clone().count()
            || !published.all(|s| anchors.clone().any(|d| d.key == s.id.display && d.bounds == s.local))
        {
            return Ok(None);
        }
        let bounds = Rect::new(current.x, current.y, current.width, current.height);
        // A manual slide along the same edge is still a valid dock. Preserve
        // its offset through the next mode change instead of snapping it back.
        let preferred = if let Some(previous) = desktop.sources().find(|d| d.key == *key) {
            if !seam.touches(previous.bounds) {
                return Ok(None);
            }
            previous.bounds
        } else {
            self.viewer
        };
        let Some((desired, origins)) = dock_origins(desktop, &native, key, bounds, preferred, seam) else {
            return Ok(None);
        };
        let matches = |actual: &NativeConfiguration| {
            actual.displays.len() == origins.len()
                && actual
                    .sources()
                    .zip(&origins)
                    .all(|(d, o)| d.key == o.key && Point::new(d.bounds.x, d.bounds.y) == o.origin)
        };
        if !matches(&native) {
            let observed = backend.apply_native_origins(&native, &origins).map_err(|error| {
                tracing::warn!(%error, "could not align the extended display with its viewer");
                super::screen::NOT_DEDICATED
            })?;
            if !matches(&observed) {
                return Err(super::screen::NOT_DEDICATED.into());
            }
        }
        Ok(Some(desired))
    }
}

/// Declared after VirtualDisplay so the registration covers native removal.
/// A closing screen cannot revoke a newer session that reused its UUID.
pub(super) struct Dock {
    node: Weak<Inner>,
    pub receipt: Arc<DisplayDock>,
}

impl Dock {
    pub(super) fn register(node: &Node, receipt: DisplayDock) -> Result<Self, String> {
        let config = node.link_config().map_err(|_| super::screen::IDENTITY_LOST)?;
        let link = config
            .display_workspace_link(receipt.boot)
            .map_err(|_| super::screen::IDENTITY_LOST)?;
        let current = config.dock_candidate(&config.applied(), node.id(), receipt.boot, &receipt.source.display);
        let receipt = Arc::new(receipt);
        if current.as_ref() != Some(receipt.as_ref())
            || config.display_workspace_link(receipt.boot) != Ok(link)
            || !config.bind_display_dock(&receipt)
        {
            return Err(super::screen::IDENTITY_LOST.into());
        }
        Ok(Self {
            node: Arc::downgrade(&node.inner),
            receipt,
        })
    }
}

impl Drop for Dock {
    fn drop(&mut self) {
        if let Some(node) = self.node.upgrade()
            && let Some(config) = node.group.get()
        {
            let _gate = lock(&node.profiles.native.observation_gate);
            config.release_display_dock(&self.receipt);
        }
    }
}

fn plan(
    layout: &Layout,
    local: DeviceId,
    before: &NativeConfiguration,
    native: &NativeConfiguration,
    key: &str,
    desired: Point,
) -> Option<Vec<NativeOrigin>> {
    let (offset, scale) = layout.device_transform(local)?;
    if !scale.is_finite() || scale <= 0. {
        return None;
    }
    let occupied: Vec<_> = layout
        .screens
        .iter()
        .filter(|s| s.id.device != local)
        .map(|s| {
            let r = s.rect;
            Rect::new(
                (r.x - offset.x) / scale,
                (r.y - offset.y) / scale,
                r.w / scale,
                r.h / scale,
            )
        })
        .collect();
    native.extension_origins(before, key, desired, &occupied).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use oink_display::{
        arrangement::NativeDisplay,
        layout::{ScreenId, ScreenPos},
    };
    use oink_foundation::display::DisplayInfo;

    const MAC: DeviceId = DeviceId([1; 32]);
    const WIN: DeviceId = DeviceId([2; 32]);
    const MAIN: Rect = Rect::new(0., 0., 1470., 956.);
    const EXTERNAL: Rect = Rect::new(-450., -1080., 1920., 1080.);
    const VIEWER: Rect = Rect::new(0., 0., 2560., 1440.);
    const WINDOWED: Rect = Rect::new(1470., -965., 1600., 900.);

    fn display(key: &str, bounds: Rect) -> DisplayInfo {
        DisplayInfo {
            key: key.into(),
            name: key.into(),
            bounds,
            pixel_width: bounds.w as u32,
            pixel_height: bounds.h as u32,
            reference_extent: None,
            rotation_deg: 0,
            is_primary: matches!(key, "main" | "viewer"),
            is_builtin: key == "main",
            is_virtual: key == "extension",
        }
    }

    fn mac(rect: Rect) -> Vec<DisplayInfo> {
        vec![
            display("main", MAIN),
            display("upper", EXTERNAL),
            display("extension", rect),
        ]
    }

    fn native(rect: Rect) -> NativeConfiguration {
        NativeConfiguration {
            displays: mac(rect)
                .into_iter()
                .map(|d| NativeDisplay {
                    key: d.key,
                    bounds: d.bounds,
                    primary: d.is_primary,
                    mirror_of: None,
                    mode: String::new(),
                })
                .collect(),
        }
    }

    fn desktop() -> Layout {
        // Windows aligned with the Mac's right edge, approximately 65 Mac points
        // above the main screen. The windowed extension just clears the viewer.
        let mut layout = Layout::auto(&[(MAC, mac(WINDOWED)), (WIN, vec![display("viewer", VIEWER)])]);
        let scale = 0.7045705743146736 / 1470.;
        layout.place_device(MAC, Point::default(), scale, true);
        layout.place_device(
            WIN,
            Point::new(1470. * scale, -65. * scale),
            0.8702623906705538 / 2560.,
            true,
        );
        layout
    }

    fn proposed(layout: &Layout, rect: Rect, desired: Point) -> Rect {
        let native = native(rect);
        let Some(origins) = plan(layout, MAC, &native, &native, "extension", desired) else {
            return rect;
        };
        let next = native.with_origins(&origins).unwrap();
        for d in native.sources().filter(|d| d.key != "extension") {
            assert!(next.displays.contains(d), "the real displays must stay fixed");
        }
        next.sources().find(|d| d.key == "extension").unwrap().bounds
    }

    fn left_edge(layout: &Layout) -> Vec<Option<ScreenId>> {
        let topology = layout.topology(&Default::default());
        (0..1440)
            .map(|y| {
                let pos = ScreenPos {
                    screen: ScreenId::new(WIN, "viewer"),
                    local: Point::new(0., f64::from(y)),
                };
                topology.exit_through_edge(&pos, (-8., 0.)).map(|p| p.screen)
            })
            .collect()
    }

    #[test]
    fn fractional_windows_card_uses_the_main_left_seam_for_every_logical_size() {
        let physical = [
            display("main", Rect::new(0., 0., 1728., 1117.)),
            display("top", Rect::new(-192., -1080., 1920., 1080.)),
            display("portrait", Rect::new(1728., -803., 1080., 1920.)),
        ];
        let mut layout = Layout::auto(&[
            (MAC, physical.to_vec()),
            (WIN, vec![display("viewer", Rect::new(0., 0., 2880., 1800.))]),
        ]);
        let k = 0.5018144325252422 / 1728.;
        let offset = Point::new(0.19628255740738265, -1.1102230246251565e-16);
        layout.place_device(MAC, offset, k, true);
        layout.place_device(
            WIN,
            Point::new(offset.x - 1667.83 * k, offset.y),
            1667.83 * k / 2880.,
            true,
        );
        let target = ScreenId::new(WIN, "viewer");
        let viewer = viewer_rect(&layout, MAC, &target).unwrap();
        assert!((viewer.w - 1667.83).abs() < 1e-9);
        let seam = Seam::find(viewer, physical.iter().map(|d| d.bounds)).unwrap();
        let mut before = NativeConfiguration {
            displays: physical
                .iter()
                .map(|d| NativeDisplay {
                    key: d.key.clone(),
                    bounds: d.bounds,
                    primary: d.is_primary,
                    mirror_of: None,
                    mode: "physical".into(),
                })
                .collect(),
        };
        for (w, h) in [
            (1920., 1200.),
            (1280., 800.),
            (1440., 900.),
            (2560., 1600.),
            (1600., 1000.),
        ] {
            let mut native = before.clone();
            native.displays.retain(|d| d.key != "extension");
            // Simulate Quartz inserting the new mode between the main and
            // portrait screens. Neither that insertion nor a resize may stick.
            native
                .displays
                .iter_mut()
                .find(|d| d.key == "portrait")
                .unwrap()
                .bounds
                .x += w;
            let bounds = Rect::new(1728., 0., w, h);
            native.displays.push(NativeDisplay {
                key: "extension".into(),
                bounds,
                primary: false,
                mirror_of: None,
                mode: "mode".into(),
            });
            let (origin, positions) = dock_origins(&before, &native, "extension", bounds, viewer, seam).unwrap();
            assert_eq!(origin, Point::new(-w, 0.));
            before = native.with_origins(&positions).unwrap();
            for d in &physical {
                assert!(before.sources().any(|p| p.key == d.key && p.bounds == d.bounds));
            }
            assert!(seam.touches(Rect::new(-w, 0., w, h)));
        }

        let mut hidden = layout.clone();
        hidden
            .screens
            .iter_mut()
            .find(|s| s.id == target)
            .unwrap()
            .screen_hidden = true;
        assert!(viewer_rect(&hidden, MAC, &target).is_none());
        assert!(viewer_rect(&layout, MAC, &ScreenId::new(WIN, "replacement")).is_none());
        layout.sync_device(
            WIN,
            &[
                display("viewer", VIEWER),
                display("second", Rect::new(2560., 0., 640., 480.)),
            ],
        );
        assert!(viewer_rect(&layout, MAC, &target).is_none());
    }

    #[test]
    fn every_side_anchors_the_contact_edge_and_preserves_the_tangential_offset() {
        let rect = Rect::new(0., 0., 1280., 800.);
        for (viewer, point) in [
            (Rect::new(-1667.88, 18.25, 1667.88, 1042.), Point::new(-1280., 18.)),
            (Rect::new(MAIN.w, -19.74, 1667.88, 1042.), Point::new(MAIN.w, -20.)),
            (Rect::new(-11.1, -1042.3, 1667.88, 1042.3), Point::new(-11., -800.)),
            (Rect::new(57.75, MAIN.h, 1667.88, 1042.), Point::new(58., MAIN.h)),
        ] {
            let seam = Seam::find(viewer, [MAIN].into_iter()).unwrap();
            assert_eq!(seam.fit(viewer, rect, [MAIN].into_iter()), Some(point));
        }
        assert!(Seam::find(Rect::new(-1001., 0., 1000., 600.), [MAIN].into_iter()).is_none());
        let viewer = Rect::new(-640., 0., 640., 400.);
        let seam = Seam::find(viewer, [MAIN].into_iter()).unwrap();
        let slide = Rect::new(-1600., 55., 1600., 900.);
        assert!(seam.touches(slide));
        assert_eq!(seam.fit(slide, rect, [MAIN].into_iter()), Some(Point::new(-1280., 55.)));
        let wall = Rect::new(-1600., 400., 1600., 400.);
        assert_eq!(
            seam.fit(viewer, rect, [MAIN, wall].into_iter()),
            Some(Point::new(-1280., -400.))
        );
        let roof = Rect::new(-1600., -400., 1600., 400.);
        assert!(seam.fit(viewer, rect, [MAIN, wall, roof].into_iter()).is_none());
        assert!(Seam::find(viewer, [MAIN, roof].into_iter()).is_some());
        let ambiguous = Rect::new(-400., 0., 400., 400.);
        assert!(Seam::find(ambiguous, [MAIN, roof].into_iter()).is_none());
    }

    #[test]
    fn stale_native_snapshot_or_mirror_never_grants_a_dock() {
        let viewer = Rect::new(-1600., 0., 1600., 1000.);
        let seam = Seam::find(viewer, [MAIN].into_iter()).unwrap();
        let original = native(WINDOWED);
        let mut live = original.clone();
        live.displays[0].mode = "another-mode".into();
        let plan = |live: &NativeConfiguration| dock_origins(&original, live, "extension", WINDOWED, viewer, seam);
        assert!(plan(&live).is_none());
        live = original.clone();
        live.displays[1].mirror_of = Some("main".into());
        assert!(plan(&live).is_none());
        live = original.clone();
        live.displays[2].key = "other".into();
        assert!(plan(&live).is_none());
    }

    #[test]
    fn fullscreen_preserves_the_windows_left_edge_including_the_lower_return_path() {
        let mut layout = desktop();
        let before = left_edge(&layout);
        assert_eq!(before[1062], Some(ScreenId::new(MAC, "main")));
        let enlarged = Rect::new(WINDOWED.x, WINDOWED.y, VIEWER.w, VIEWER.h);
        let mut unadjusted = layout.clone();
        unadjusted.sync_device(MAC, &mac(enlarged));
        assert_eq!(left_edge(&unadjusted)[1062], None);

        let desired = Point::new(WINDOWED.x, WINDOWED.y);
        let full = proposed(&layout, enlarged, desired);
        layout.sync_device(MAC, &mac(full));
        let after = left_edge(&layout);
        assert_eq!(after[1062], before[1062]);
        assert!(after == before, "at least one return route changed");
        let restored = proposed(&layout, Rect::new(full.x, full.y, WINDOWED.w, WINDOWED.h), desired);
        assert_eq!(restored, WINDOWED);
    }

    #[test]
    fn first_open_and_repeated_mode_changes_keep_other_computers_stationary() {
        let mut layout = desktop();
        layout.sync_device(MAC, &mac(WINDOWED)[..2]);
        let third = DeviceId([3; 32]);
        layout.sync_device(third, &[display("viewer", VIEWER)]);
        let (win, scale) = layout.device_transform(WIN).unwrap();
        layout.place_device(third, Point::new(win.x + VIEWER.w * scale, win.y), scale, true);
        let before = left_edge(&layout);
        let transforms = |l: &Layout| [MAC, WIN, third].map(|id| l.device_transform(id));
        let initial = transforms(&layout);
        let desired = Point::new(1470., 0.);
        let mut x = desired.x;
        let mut y = desired.y;
        for (w, h) in [
            (1600., 900.),
            (2560., 1440.),
            (1920., 1080.),
            (3840., 2160.),
            (1600., 900.),
        ] {
            let placed = proposed(&layout, Rect::new(x, y, w, h), desired);
            layout.sync_device(MAC, &mac(placed));
            assert_eq!(transforms(&layout), initial);
            assert!(left_edge(&layout) == before);
            x = placed.x;
            y = placed.y;
        }
        layout.sync_device(MAC, &mac(WINDOWED)[..2]);
        assert_eq!(transforms(&layout), initial);
    }

    #[test]
    fn manual_drag_replaces_automatic_position_and_an_existing_legal_origin_is_preserved() {
        let preferred = Point::new(1470., -965.);
        let applied = Point::new(1470., -1505.);
        let placement = Placement {
            adjusted: Some((preferred, applied)),
        };
        let window = |p: Point| WindowRect {
            x: p.x,
            y: p.y,
            width: 1600.,
            height: 900.,
        };
        assert_eq!(placement.desired(Some(window(applied)), window(applied)), preferred);
        let dragged = Point::new(-2050., -900.);
        assert_eq!(placement.desired(Some(window(dragged)), window(dragged)), dragged);
        let rect = Rect::new(dragged.x, dragged.y, 1600., 900.);
        assert_eq!(proposed(&desktop(), rect, dragged), rect);
    }

    #[test]
    fn missing_identity_primary_or_mirroring_never_authorize_an_automatic_move() {
        let layout = desktop();
        let mut config = native(WINDOWED);
        for key in ["absent", "main"] {
            assert!(plan(&layout, MAC, &config, &config, key, Point::default()).is_none());
        }
        config.displays[1].mirror_of = Some("main".into());
        assert!(plan(&layout, MAC, &config, &config, "extension", Point::default()).is_none());
    }
}
