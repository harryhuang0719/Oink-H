//! Puts the viewing peer back where it was in the shared layout after the
//! extended display, which Oink publishes like any new Mac screen, pushed it aside.
use crate::{
    config_module::{ConfigModule, DockStatus},
    layout_sync::Source,
    node::{Node, lock},
};
use oink_display::{
    arrangement::NativeConfiguration,
    layout::{Layout, ScreenId},
};
use oink_foundation::{DeviceId, Point, session::Boot, window_share::CONTINUITY_CAPABILITY};
use std::{collections::BTreeSet, sync::Arc, time::Duration};

type Transform = (Point, f64);

/// Layout sync after a display change is debounced (about 300 ms) and then committed.
const SETTLE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(100);

/// Dropping the guard (on any path: close, failure, cancellation) restores the
/// peer's position once the extended display has left the layout.
pub(crate) struct LayoutGuard {
    node: Node,
    state: Option<Snapshot>,
    inventory: Option<Arc<Inventory>>,
}

/// Captured once, not reconstructed from a reconnecting or cached peer.
/// The extension itself can have moved or changed mode before interruption.
struct Inventory {
    source: ScreenId,
    viewer: Boot,
    viewer_token: String,
    roster: [u8; 32],
    desktop: NativeConfiguration,
}

fn same_physical_displays(original: &NativeConfiguration, current: &NativeConfiguration, key: &str) -> bool {
    let dedicated = |native: &NativeConfiguration| {
        native.displays.iter().all(|d| d.mirror_of.is_none())
            && native.displays.iter().any(|d| d.primary && d.key != key)
            && native.displays.iter().any(|d| !d.primary && d.key == key)
    };
    dedicated(original)
        && dedicated(current)
        && current.displays.len() == original.displays.len()
        && original
            .displays
            .iter()
            .all(|d| d.key == key || current.displays.contains(d))
}

impl Inventory {
    fn viewer_token(group: &ConfigModule, viewer: Boot) -> Option<String> {
        if group.display_workspace_status(viewer) != DockStatus::Current {
            return None;
        }
        let state = group.applied();
        let members = group.members();
        let facts = members
            .members
            .iter()
            .find(|m| m.device == viewer.device_id && m.online && !m.is_self)?
            .facts
            .as_ref()?;
        if facts.group().ok()?.0 != state.group.0
            || facts.os().ok()?.0 != "windows"
            || oink_network::wire_identity::read_boot(&facts.boot().ok()?).ok()? != viewer
            || facts.pause().ok()?.is_some_and(|p| p.paused() != Ok(false))
        {
            return None;
        }
        let displays = facts.displays().ok()?.0;
        // Independent viewers can legitimately span several monitors. Check
        // the complete live inventory, not a primary key or monitor count.
        if displays.is_empty()
            || displays.len()
                != state
                    .layout
                    .screens
                    .iter()
                    .filter(|s| s.id.device == viewer.device_id)
                    .count()
            || !displays.iter().all(|fact| {
                crate::agent_api::display_fact(fact).is_some_and(|d| {
                    state
                        .layout
                        .screen(&ScreenId::new(viewer.device_id, d.key))
                        .is_some_and(|s| s.primary == d.is_primary && s.local == d.bounds)
                })
            })
        {
            return None;
        }
        facts
            .native_arrangement_token()
            .ok()?
            .map(|token| token.0)
            .filter(|t| !t.is_empty())
    }

    fn capture(node: &Node, peer: DeviceId, source: ScreenId) -> Option<Self> {
        let group = node.link_config().ok()?;
        let viewer = group.display_workspace_boot(peer)?;
        let viewer_token = Self::viewer_token(&group, viewer)?;
        let roster = group.applied().roster_digest;
        let _gate = lock(&node.inner.profiles.native.observation_gate);
        let desktop = node.inner.display_backend.as_ref()?.native_configuration().ok()?;
        Some(Self {
            source,
            viewer,
            viewer_token,
            roster,
            desktop,
        })
    }

    fn current(&self, node: &Node) -> bool {
        let Ok(group) = node.link_config() else { return false };
        let _gate = lock(&node.inner.profiles.native.observation_gate);
        let Some(native) = node
            .inner
            .display_backend
            .as_ref()
            .and_then(|b| b.native_configuration().ok())
        else {
            return false;
        };
        let state = group.applied();
        !state.paused
            && !state.emergency
            && group.display_members_current()
            && state.roster_digest == self.roster
            && state.live_owners.get(&self.source.device).is_some_and(|owner| {
                owner.screen_shared
                    && state
                        .layout
                        .screen(&self.source)
                        .is_some_and(|s| !s.primary && owner.screen(s).enabled)
            })
            && group
                .local_displays()
                .displays
                .iter()
                .any(|d| d.key == self.source.display && d.is_virtual && !d.is_primary)
            && same_physical_displays(&self.desktop, &native, &self.source.display)
            && Self::viewer_token(&group, self.viewer).as_deref() == Some(self.viewer_token.as_str())
    }
}

#[derive(Debug)]
struct Snapshot {
    session_id: String,
    local: DeviceId,
    peer: DeviceId,
    /// Local screens before the extended display existed.
    before_keys: BTreeSet<String>,
    peer_keys: BTreeSet<String>,
    roster: Option<[u8; 32]>,
    display: Option<ScreenId>,
    before: Option<Transform>,
    /// Where the peer was once the extended display entered the layout.
    shifted: Option<Transform>,
}

impl std::fmt::Debug for LayoutGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LayoutGuard")
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

fn local_keys(layout: &Layout, local: DeviceId) -> BTreeSet<String> {
    layout
        .screens
        .iter()
        .filter(|s| s.id.device == local)
        .map(|s| s.id.display.clone())
        .collect()
}

fn same_origin(a: Transform, b: Transform) -> bool {
    // Origins are in layout units. Half a native pixel is a fraction of
    // the peer's scale, while half a layout unit can span a whole screen.
    let tolerance = 0.5 * a.1.min(b.1);
    (a.0.x - b.0.x).abs() < tolerance && (a.0.y - b.0.y).abs() < tolerance
}

/// The transform to restore: only when the extended display moved the peer and
/// nobody has moved it since. A manual arrangement during the share wins.
fn restore_target(
    before: Option<Transform>,
    shifted: Option<Transform>,
    current: Option<Transform>,
) -> Option<Transform> {
    let (before, shifted, current) = (before?, shifted?, current?);
    // Collision repair only translates the peer. A resize, even during
    // display registration, cannot be attributed to this session.
    let same_scale = |scale: f64| (scale - before.1).abs() <= before.1 * 1e-10;
    (same_scale(shifted.1) && same_scale(current.1) && !same_origin(before, shifted) && same_origin(shifted, current))
        .then_some(before)
}

async fn wait_for_display(node: &Node, display: &ScreenId, present: bool) -> Option<Layout> {
    let deadline = tokio::time::Instant::now() + SETTLE;
    loop {
        let (layout, _, _) = node.layout();
        if layout.screen(display).is_some() == present {
            return Some(layout);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(POLL).await;
    }
}

impl LayoutGuard {
    pub(crate) fn capture(node: &Node, peer: DeviceId, session_id: &str) -> Self {
        let local = node.id();
        let (layout, _, _) = node.layout();
        Self {
            node: node.clone(),
            inventory: None,
            state: Some(Snapshot {
                local,
                peer,
                before_keys: local_keys(&layout, local),
                peer_keys: local_keys(&layout, peer),
                roster: node.link_config().ok().map(|group| group.applied().roster_digest),
                session_id: session_id.into(),
                display: None,
                before: layout.device_transform(peer),
                shifted: None,
            }),
        }
    }

    /// Call once the extended display exists; records where the peer ended up.
    pub(crate) async fn opened(&mut self, key: &str) {
        let Some(state) = self.state.as_mut() else {
            return;
        };
        let display = ScreenId::new(state.local, key);
        if self
            .node
            .link_config()
            .is_ok_and(|group| group.peer_supports(state.peer, CONTINUITY_CAPABILITY))
        {
            let node = self.node.clone();
            let peer = state.peer;
            let source = display.clone();
            self.inventory = tokio::task::spawn_blocking(move || Inventory::capture(&node, peer, source))
                .await
                .ok()
                .flatten()
                .map(Arc::new);
        }
        if state.before_keys.contains(key) {
            return;
        }
        // A registered overlay never pushes its viewer. Any move during
        // registration belongs to the user, not to the legacy collision repair.
        let docked = self
            .node
            .link_config()
            .ok()
            .and_then(|c| c.display_dock())
            .is_some_and(|d| d.source == display && d.target.device == state.peer);
        if let Some(layout) = wait_for_display(&self.node, &display, true).await
            && !docked
            && state.inventory_matches(&layout, Some(key))
        {
            state.display = Some(display);
            state.shifted = layout.device_transform(state.peer);
        }
    }

    /// Run off the owner thread before a re-offer and again at the answer.
    /// The worker has read access only and cannot drop the restoration guard.
    pub(super) fn recovery_inventory_check(&self) -> impl FnOnce() -> bool + Send + 'static {
        let inventory = self.inventory.clone();
        let node = self.node.clone();
        move || inventory.is_some_and(|baseline| baseline.current(&node))
    }
}

impl Snapshot {
    fn inventory_matches(&self, layout: &Layout, added: Option<&str>) -> bool {
        let mut keys = local_keys(layout, self.local);
        added.is_none_or(|key| keys.remove(key))
            && keys == self.before_keys
            && local_keys(layout, self.peer) == self.peer_keys
    }

    fn current(&self, node: &Node) -> bool {
        node.inner.window_share.get().is_some_and(|handle| {
            handle.sessions().iter().any(|s| {
                s.id == self.session_id && s.peer == self.peer && s.direction == super::WindowDirection::Source
            })
        })
    }

    async fn restore(self, node: Node) {
        let Some(display) = self.display.as_ref() else {
            return;
        };
        if !self.current(&node) || wait_for_display(&node, display, false).await.is_none() {
            return;
        }
        let Ok(group) = node.link_config() else {
            return;
        };
        let expected = group.applied();
        // Closing after a revoked hold must not move a replacement member
        // even if it reused the same device key and canvas coordinates.
        if Some(expected.roster_digest) != self.roster
            || !group.display_members_current()
            || !self.inventory_matches(&expected.layout, None)
            || !expected.members.contains(&self.peer)
        {
            return;
        }
        let edit = Box::new(move |layout: &mut Layout| {
            if self.current(&node)
                && self.inventory_matches(layout, None)
                && let Some((origin, scale)) =
                    restore_target(self.before, self.shifted, layout.device_transform(self.peer))
            {
                layout.place_device(self.peer, origin, scale, false);
            }
        });
        if let Err(error) =
            tokio::task::spawn_blocking(move || group.edit_layout_if_current(expected, edit, Source::Default.into()))
                .await
                .map_err(|e| e.to_string())
                .and_then(|result| result.map_err(|e| e.to_string()))
        {
            tracing::info!(%error, "could not restore the peer's layout position after the extended display");
        }
    }
}

impl Drop for LayoutGuard {
    fn drop(&mut self) {
        if let Some(state) = self.state.take()
            && state.shifted.is_some()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn(state.restore(self.node.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn recovery_inventory_accepts_extension_changes_but_rejects_clone_replacement_and_hotplug() {
        use oink_display::arrangement::NativeDisplay;
        use oink_foundation::Rect;
        let screen = |key: &str, x| NativeDisplay {
            key: key.into(),
            bounds: Rect::new(x, 0., 1440., 900.),
            primary: key == "main",
            mirror_of: None,
            mode: "native".into(),
        };
        let original = NativeConfiguration {
            displays: vec![screen("main", 0.), screen("portrait", 1440.), screen("virtual", -1440.)],
        };
        let unchanged = |current: &NativeConfiguration| same_physical_displays(&original, current, "virtual");
        let mut resized = original.clone();
        resized.displays.swap(0, 1);
        resized.displays[2].bounds = Rect::new(-1920., -180., 1920., 1200.);
        resized.displays[2].mode = "larger".into();
        assert!(unchanged(&resized));
        for change in [
            |d: &mut Vec<NativeDisplay>| d[0].key = "replacement".into(),
            |d: &mut Vec<NativeDisplay>| d[1].bounds.y += 1.,
            |d: &mut Vec<NativeDisplay>| d[0].mode = "rotated".into(),
            |d: &mut Vec<NativeDisplay>| d[0].mirror_of = Some("main".into()),
            |d: &mut Vec<NativeDisplay>| d[2].mirror_of = Some("portrait".into()),
            |d: &mut Vec<NativeDisplay>| d[2].key = "a different virtual display".into(),
            |d: &mut Vec<NativeDisplay>| {
                d.remove(0);
            },
        ] {
            let mut changed = resized.clone();
            change(&mut changed.displays);
            assert!(!unchanged(&changed));
        }
        resized.displays.push(screen("new", 2880.));
        assert!(!unchanged(&resized));
    }

    #[test]
    fn equal_counts_do_not_identify_an_extension_or_authorize_restoring_a_replaced_monitor() {
        use oink_display::layout::{ScreenPlacement, SizeSource};
        use oink_foundation::Rect;
        let local = DeviceId([1; 32]);
        let peer = DeviceId([2; 32]);
        let mut snapshot = Snapshot {
            local,
            peer,
            session_id: "a".repeat(32),
            display: None,
            before_keys: ["built-in".to_owned()].into(),
            peer_keys: ["extension".to_owned()].into(),
            roster: None,
            before: None,
            shifted: None,
        };
        let placement = |device, key: &str| ScreenPlacement {
            id: ScreenId::new(device, key),
            name: "Same name".into(),
            local: Rect::new(0., 0., 640., 480.),
            rect: Rect::new(0., 0., 640., 480.),
            size_source: SizeSource::Manual,
            primary: false,
            builtin: false,
            device_hidden: false,
            screen_hidden: false,
            device_visibility_known: false,
            screen_visibility_known: false,
        };
        let mut layout = Layout {
            screens: vec![placement(local, "built-in"), placement(peer, "extension")],
            ..Layout::default()
        };
        assert!(snapshot.inventory_matches(&layout, None));
        assert!(!snapshot.inventory_matches(&layout, Some("extension")));
        layout.screens[1].id.display = "new-panel".into();
        assert!(!snapshot.inventory_matches(&layout, None));
        layout.screens[1].id.display = "extension".into();
        layout.screens.push(placement(local, "external"));
        assert!(!snapshot.inventory_matches(&layout, Some("extension")));
        layout.screens[2] = placement(local, "extension");
        assert!(snapshot.inventory_matches(&layout, Some("extension")));
        // The previous session may not have left the layout yet. A reused
        // native UUID cannot authorize restoring its predecessor's displacement.
        snapshot.before_keys.insert("extension".into());
        assert!(!snapshot.inventory_matches(&layout, Some("extension")));
        snapshot.before_keys.remove("extension");
        layout.screens.remove(0);
        assert!(!snapshot.inventory_matches(&layout, None));
    }

    #[test]
    fn restores_normalized_peer_displacement_but_keeps_manual_edits() {
        let mac_scale = 0.70457 / 1470.0;
        let win_scale = 0.87026 / 2560.0;
        let before = Some((Point::new(0.44938, -0.06398), win_scale));
        let displaced = Point::new(0.44938, -0.06398 + 900.0 * mac_scale);
        let shifted = Some((displaced, win_scale));
        assert_eq!(restore_target(before, shifted, shifted), before);

        // A single Windows pixel of movement after the automatic shift wins.
        let moved = Some((Point::new(displaced.x + win_scale, displaced.y), win_scale));
        assert_eq!(restore_target(before, shifted, moved), None);
        let resized = Some((displaced, win_scale * 1.001));
        assert_eq!(restore_target(before, shifted, resized), None);
        assert_eq!(restore_target(before, resized, resized), None);

        let noise = Some((Point::new(displaced.x, displaced.y - 0.25 * win_scale), win_scale));
        assert_eq!(restore_target(before, shifted, noise), before);
    }

    fn t(x: f64, y: f64) -> Transform {
        (Point::new(x, y), 0.5)
    }
    #[test]
    fn restores_only_a_peer_that_the_extended_display_moved_and_nobody_moved_since() {
        let before = Some(t(1470., 0.));
        let shifted = Some(t(3070., 0.));
        assert_eq!(restore_target(before, shifted, shifted), before);
        // Not pushed aside: nothing to undo.
        assert_eq!(restore_target(before, before, before), None);
        // Rearranged by hand during the share: keep the person's choice.
        assert_eq!(restore_target(before, shifted, Some(t(-1600., 0.))), None);
        // Unknown states never move anything.
        assert_eq!(restore_target(None, shifted, shifted), None);
        assert_eq!(restore_target(before, None, shifted), None);
        assert_eq!(restore_target(before, shifted, None), None);
        // Sub-pixel noise from the layout transform still counts as unchanged.
        assert_eq!(restore_target(before, shifted, Some(t(3070.2, 0.1))), before);
    }
}
