//! A dock is a choice between two desktops on one physical panel, not an
//! arrangement edit. Only the input owner sees this projection. The Windows
//! owner always moves on its native desktop: the content underneath its mouse
//! already has a terminal W0 route, not another I0 destination.
use super::*;
use oink_foundation::session::Boot;
use oink_foundation::window_share::{DisplayDock, valid_session_id, valid_source_display_key};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Held,
    // Opening precedes the restored Dock. Do not expose the UUID between them.
    AwaitingDock,
    Live,
}

// A hold is a negative permission. It can withdraw an undocked screen too;
// it never creates a dock, authorizes input, or changes shared geometry.
struct Recovery {
    session: String,
    source: ScreenId,
    viewer: DeviceId,
    revision: u64,
    phase: Phase,
}

#[derive(Default)]
pub(super) struct State {
    binding: Option<DisplayDock>,
    peer_boot: Option<Boot>,
    recovery: Option<Recovery>,
    disconnected: bool,
    blocked_peer: Option<DeviceId>,
    // Keep the exact, previously verified extension out of the way between
    // Close and the OS/layout independently observing its removal. A new offer
    // can reuse the UUID, including for a completely separate arrangement.
    retired: bool,
    verified: bool,
    // Unlike `verified` (detach guard), input needs *current* facts.
    eligible: bool,
    excluded: Option<ScreenId>,
    base: Option<Arc<dyn LayoutQuery>>,
    // The last real Mac position displaced by the terminal cursor. The
    // peer's native device cursor and the hidden source's exit stay separate.
    home: Option<(ScreenPos, Point)>,
    deferred: bool,
}

impl Router {
    pub fn window_share_opening(&mut self) {
        if self.dock.retired {
            self.dock.binding = None;
            self.dock.peer_boot = None;
            self.dock.recovery = None;
            self.dock.disconnected = false;
            self.dock.retired = false;
            self.dock.verified = false;
            self.dock.home = None;
            self.refresh_display_dock();
        } else if let Some(recovery) = &mut self.dock.recovery
            && recovery.phase == Phase::Held
        {
            self.dock.disconnected = false;
            recovery.phase = if self.dock.binding.is_some() {
                Phase::AwaitingDock
            } else {
                Phase::Live
            };
            self.refresh_display_dock();
        }
    }

    /// Ordered after Release. C0/I0 may already have retired the peer; the
    /// session owner supplies the *original* Boot, not a lookup by device ID.
    pub fn hold_window_share(
        &mut self,
        session_id: String,
        source: DeviceId,
        source_display: String,
        viewer: DeviceId,
        revision: u64,
        peer_boot: Boot,
    ) -> bool {
        let mac = self.me() == source && self.cfg.os == Os::MacOS;
        if self.dock.retired
            || !(mac || self.me() == viewer && self.cfg.os == Os::Windows)
            || source == viewer
            || peer_boot.device_id != if mac { viewer } else { source }
            || !valid_session_id(&session_id)
            || !valid_source_display_key(&source_display)
            || revision == 0
            || self.dock.peer_boot.is_some_and(|boot| boot != peer_boot)
            || self.dock.binding.as_ref().is_some_and(|b| {
                b.session_id != session_id
                    || b.source != source
                    || b.source_display != source_display
                    || b.viewer != viewer
            })
            || self.dock.recovery.as_ref().is_some_and(|r| {
                r.session != session_id
                    || r.source.display != source_display
                    || revision < r.revision
                    || (revision == r.revision && r.phase != Phase::AwaitingDock)
            })
        {
            return false;
        }
        self.release_window_share(&session_id);
        self.dock.peer_boot = Some(peer_boot);
        self.dock.recovery = Some(Recovery {
            session: session_id,
            source: ScreenId::new(source, source_display),
            viewer,
            revision,
            phase: Phase::Held,
        });
        self.refresh_display_dock();
        true
    }

    fn withdrawn(&self) -> bool {
        self.dock.disconnected
            || self.dock.recovery.as_ref().is_some_and(|r| {
                r.phase != Phase::Live
                    || !self.dock.peer_boot.is_some_and(|boot| {
                        self.admitted_boots.get(&boot.device_id) == Some(&boot)
                            && self.peers.get(&boot.device_id).is_some_and(|p| p.connected)
                    })
            })
    }

    pub(super) fn current_window_epoch(&self, session: &str, revision: u64) -> bool {
        !self.dock.retired
            && !self.withdrawn()
            && self
                .dock
                .recovery
                .as_ref()
                .is_none_or(|r| r.session == session && revision > r.revision)
    }

    /// Only the authenticated session owner sends these ordered transitions.
    /// Surface release (blur, controls, resize) is deliberately not a close.
    pub fn set_window_share_dock(&mut self, dock: Option<DisplayDock>) -> bool {
        if self.dock.retired {
            return false;
        }
        let Some(next) = dock else {
            if self.dock.binding.is_none() && self.dock.recovery.is_none() {
                return false;
            }
            self.dock.retired = true;
            self.clear_window_input();
            self.refresh_display_dock();
            return true;
        };
        let rebinding = self
            .dock
            .recovery
            .as_ref()
            .is_some_and(|r| r.phase == Phase::AwaitingDock);
        if !rebinding && (self.dock.binding.as_ref() == Some(&next) || self.dock.disconnected)
            || self.dock.recovery.as_ref().is_some_and(|r| {
                r.phase == Phase::Held
                    || r.session != next.session_id
                    || r.source.device != next.source
                    || r.source.display != next.source_display
                    || r.viewer != next.viewer
            })
        {
            return false;
        }
        let restoring = self.dock.binding.as_ref().is_some_and(|old| !old.visible);
        let binding = {
            let peer = if next.source == self.me() && self.cfg.os == Os::MacOS {
                next.viewer
            } else if next.viewer == self.me() && self.cfg.os == Os::Windows {
                next.source
            } else {
                return false;
            };
            if self.paused
                || self.fully_paused
                || self.keyboard.session_locked
                || peer == self.me()
                || (self.dock.recovery.is_none() && !self.admitted_boots.contains_key(&peer))
                || self
                    .dock
                    .peer_boot
                    .is_some_and(|boot| self.admitted_boots.get(&peer).is_some_and(|live| *live != boot))
                || !valid_session_id(&next.session_id)
                || !valid_source_display_key(&next.source_display)
                || next.viewer_display.is_empty()
                || self.dock.binding.as_ref().is_some_and(|old| {
                    old.session_id != next.session_id
                        || old.source != next.source
                        || old.viewer != next.viewer
                        || old.source_display != next.source_display
                        || old.viewer_display != next.viewer_display
                })
            {
                return false;
            }
            if self.dock.peer_boot.is_none() {
                self.dock.peer_boot = self.admitted_boots.get(&peer).copied();
            }
            if let Some(recovery) = &mut self.dock.recovery {
                recovery.phase = Phase::Live;
            }
            next
        };
        let wake_viewer = restoring && binding.viewer == self.me();
        if !binding.visible {
            // Balance terminal DOWNs before moving a now-invisible pointer.
            self.release_window_share(&binding.session_id);
        }
        self.dock.binding = Some(binding);
        if wake_viewer {
            // A fresh surface can race ahead of the native restore report.
            self.window_pointer(self.last_pointer_source.unwrap_or(self.me()));
        }
        self.refresh_display_dock();
        true
    }

    pub(super) fn retire_peer_dock(&mut self, peer: DeviceId) {
        if self.dock.peer_boot.is_some_and(|boot| boot.device_id == peer) && !self.dock.retired {
            // Unlike Close, I0 loss can race *either* side of the W0 hold.
            // Never discard the original boot or re-enable on attach alone.
            self.dock.disconnected = true;
            self.clear_window_input();
            self.refresh_display_dock();
        }
    }

    pub(super) fn dock_accepts_surface(&self, peer: DeviceId, session: &str) -> bool {
        self.dock
            .recovery
            .as_ref()
            .is_none_or(|r| r.viewer == self.me() && r.source.device == peer)
            && self.dock.binding.as_ref().is_none_or(|b| {
                !self.dock.retired && b.viewer == self.me() && b.source == peer && b.session_id == session
            })
    }

    pub(super) fn dock_accepts_source(&self, peer: DeviceId, session: &str) -> bool {
        self.dock
            .recovery
            .as_ref()
            .is_none_or(|r| r.source.device == self.me() && r.viewer == peer)
            && self.dock.binding.as_ref().is_none_or(|b| {
                !self.dock.retired && b.visible && b.source == self.me() && b.viewer == peer && b.session_id == session
            })
    }

    pub(super) fn dock_input_available(&self) -> bool {
        self.dock.binding.is_none() || self.dock.eligible
    }

    pub(super) fn dock_viewer_visible(&self) -> bool {
        self.dock
            .binding
            .as_ref()
            .is_none_or(|b| !self.dock.retired && b.visible)
    }

    pub(super) fn replace_dock_layout(&mut self) {
        self.dock.base = None;
        self.dock.excluded = None;
        self.dock.blocked_peer = None;
        self.refresh_display_dock();
    }

    /// Native facts, layout publication and the W0 report have independent
    /// clocks. Re-evaluate against the *unprojected* snapshot at each barrier.
    pub(super) fn refresh_display_dock(&mut self) {
        let blocked_peer = self
            .dock
            .peer_boot
            .filter(|_| !self.dock.retired && self.cfg.os == Os::MacOS && self.withdrawn())
            .map(|boot| boot.device_id);
        let was_eligible = std::mem::take(&mut self.dock.eligible);
        let excluded = self.dock_exclusion();
        if was_eligible && !self.dock.eligible {
            // Native facts can disappear before the C0/I0 loss callback.
            // Balance presses before projecting away the terminal pointer.
            self.clear_window_input();
        } else if !was_eligible && self.dock.eligible && self.cfg.os == Os::Windows {
            self.window_pointer(self.last_pointer_source.unwrap_or(self.me()));
        }
        if self.dock.excluded != excluded || self.dock.blocked_peer != blocked_peer {
            if let Some(base) = self.dock.base.take() {
                self.layout = base;
            }
            let mut projected = excluded.as_ref().and_then(|id| self.layout.without_screen(id));
            // A reconnecting viewer is not a minimized viewer. Even an I0
            // which has already reattached cannot use the overlapping portal.
            if let Some(viewer) = blocked_peer
                && let Some(topology) = self.layout.gap_topology()
            {
                for screen in topology.screens().iter().filter(|s| s.id.device == viewer) {
                    let id = ScreenId::new(viewer, &screen.id.display);
                    if let Some(next) = projected.as_ref().unwrap_or(&self.layout).without_screen(&id) {
                        projected = Some(next);
                    }
                }
            }
            if let Some(projected) = projected {
                self.dock.base = Some(std::mem::replace(&mut self.layout, projected));
            }
            self.dock.excluded = excluded;
            self.dock.blocked_peer = blocked_peer;
            self.cancel_system_clip_motion();
            self.forget_edge_pressure();
            self.rehome_dock_cursor();
            self.gap_cancel();
        } else {
            // The OS can remap a saved position during a display mode change.
            self.rehome_dock_cursor();
        }
    }

    fn dock_exclusion(&mut self) -> Option<ScreenId> {
        let withdrawn = self.withdrawn();
        if let Some(recovery) = &self.dock.recovery
            && (withdrawn || self.dock.retired)
        {
            let source = &recovery.source;
            let displays = if source.device == self.me() {
                self.displays.as_slice()
            } else {
                self.peers
                    .get(&source.device)
                    .map_or(&[][..], |p| p.displays.as_slice())
            };
            // A missing fact is not a reason to re-expose a hidden screen.
            // A positive observation of a real or primary panel is never masked.
            let native = displays.iter().find(|d| d.key == source.display);
            let published = self
                .dock
                .base
                .as_ref()
                .unwrap_or(&self.layout)
                .gap_topology()
                .and_then(|t| {
                    t.screens()
                        .iter()
                        .find(|s| s.id.device == source.device && s.id.display == source.display)
                });
            return (native.is_none_or(|d| d.is_virtual && !d.is_primary)
                && published.is_none_or(|s| !s.primary)
                && (native.is_some() || published.is_some()))
            .then(|| source.clone());
        }
        let b = self.dock.binding.as_ref()?;
        let mac = b.source == self.cfg.device;
        let peer = self.peers.get(if mac { &b.viewer } else { &b.source });
        let remote = peer.map_or(&[][..], |p| p.displays.as_slice());
        let (source, viewer) = if mac {
            (self.displays.as_slice(), remote)
        } else {
            (remote, self.displays.as_slice())
        };
        let extension = source.iter().find(|s| s.key == b.source_display);
        if extension.is_some_and(|d| !d.is_virtual || d.is_primary) {
            return None;
        }
        let base = self.dock.base.as_ref().unwrap_or(&self.layout).gap_topology()?;
        let screens = base.screens();
        let virtual_screen = screens
            .iter()
            .find(|s| s.id.device == b.source && s.id.display == b.source_display);
        if virtual_screen.is_some_and(|s| s.primary) {
            return None;
        }
        // Native facts may arrive even after Close. Only this incarnation's
        // observations can finish verifying a pending detach guard.
        let eligible = self
            .dock
            .peer_boot
            .is_some_and(|boot| self.admitted_boots.get(&boot.device_id) == Some(&boot))
            && peer.is_some_and(|p| p.connected && p.os == if mac { Os::Windows } else { Os::MacOS })
            && self.admitted_boots.len() == 2
            && extension.is_some()
            && matches!(viewer, [d] if d.key == b.viewer_display && d.is_primary && !d.is_virtual)
            && screens
                .iter()
                .all(|s| s.id.device == b.source || (s.id.device == b.viewer && s.id.display == b.viewer_display))
            && screens
                .iter()
                .any(|s| s.id.device == b.source && s.id.display != b.source_display)
            && screens
                .iter()
                .any(|s| s.id.device == b.viewer && s.primary && s.enabled)
            && virtual_screen.is_none_or(|s| s.enabled);
        self.dock.verified |= eligible;
        self.dock.eligible = eligible && !self.dock.retired && !withdrawn;
        if mac && b.visible && !self.dock.retired && !withdrawn && eligible {
            return Some(ScreenId::new(b.viewer, &b.viewer_display));
        }
        // Native Windows never sees the virtual screen as an I0 target. The
        // same holds for a minimized viewer or a retiring display on the Mac.
        (extension.is_some() || self.dock.verified && virtual_screen.is_some())
            .then(|| ScreenId::new(b.source, &b.source_display))
    }

    pub(super) fn dock_excludes(&self, device: DeviceId, display: &str) -> bool {
        self.dock.blocked_peer == Some(device)
            || self
                .dock
                .excluded
                .as_ref()
                .is_some_and(|s| s.device == device && s.display == display)
    }

    fn excluded_local_display(&self) -> Option<&DisplayInfo> {
        let id = self.dock.excluded.as_ref().filter(|s| s.device == self.me())?;
        self.displays.iter().find(|d| d.key == id.display)
    }

    pub(super) fn dock_excludes_entry(&self, display: &str, at: Point) -> bool {
        self.dock_excludes(self.me(), display) || self.retired_dock_point(at)
    }

    pub(super) fn retired_dock_point(&self, at: Point) -> bool {
        self.excluded_local_display().is_some_and(|d| d.bounds.contains(at))
    }

    /// W0 is terminal. A receipt can move the native hidden pointer, never
    /// the I0 holder or its saved exit. After native verification, stale W0
    /// geometry cannot place a move/press on a different desktop.
    pub(super) fn record_dock_pointer(
        &mut self,
        at: Point,
        geometry: oink_foundation::window_share::WindowRect,
    ) -> bool {
        let Some(b) = self.dock.binding.as_ref().filter(|b| b.source == self.me()) else {
            return true;
        };
        let Some(d) = self.displays.iter().find(|d| d.key == b.source_display) else {
            return false;
        };
        if !d.is_virtual
            || d.is_primary
            || !d.bounds.contains(at)
            || d.bounds != Rect::new(geometry.x, geometry.y, geometry.width, geometry.height)
        {
            return false;
        }
        if self.has_pointer_focus() {
            if let Some(pointer) = &self.pointer {
                if pointer.screen.display != b.source_display {
                    self.dock.home = Some((pointer.clone(), at));
                } else if let Some((_, last)) = &mut self.dock.home {
                    *last = at;
                }
            }
            self.pointer = Some(ScreenPos::new(ScreenId::new(b.source, &b.source_display), at));
            self.local_cursor = self.pointer.clone();
        }
        true
    }

    pub(super) fn resume_dock_return(&mut self) {
        if self.dock.deferred && !self.pointer_buttons_held() && !self.dnd_pointer_active() {
            self.rehome_dock_cursor();
        }
    }

    fn rehome_dock_cursor(&mut self) {
        self.dock.deferred = false;
        let Some(id) = self.dock.excluded.as_ref().filter(|s| s.device == self.me()) else {
            return;
        };
        let affected = |pos: &Option<ScreenPos>| pos.as_ref().is_some_and(|p| p.screen == *id);
        let pointer = affected(&self.pointer);
        let saved = affected(&self.local_cursor);
        let exit = affected(&self.exit_point);
        let parked = self.ref_display.as_ref() == Some(&id.display);
        if !pointer && !saved && !exit && !parked {
            return;
        }
        let active = self.gap.is_none()
            && if self.holder == self.me() || self.fresh_join {
                pointer
            } else {
                saved && self.mouse_local() && !self.local_mouse_hidden
            };
        // Never turn an outstanding native DOWN into an unsolicited drag.
        // Retry only this ownership decision after the final release, using
        // the then-current pointer, visibility and display facts.
        if active && (self.pointer_buttons_held() || self.dnd_pointer_active()) {
            self.dock.deferred = true;
            return;
        }
        let remembered = self.dock.home.take().filter(|(p, last)| {
            self.pointer.as_ref().is_some_and(|current| current.local == *last)
                && self
                    .displays
                    .iter()
                    .any(|d| d.key == p.screen.display && !d.is_virtual && d.bounds.contains(p.local))
        });
        let at = if let Some((p, _)) = remembered {
            p
        } else {
            // No W0 takeover: project a native seam crossing back to its
            // nearest actual screen, preserving the along-edge coordinate.
            let old = [&self.pointer, &self.local_cursor, &self.exit_point]
                .into_iter()
                .find(|p| affected(p))
                .and_then(|p| p.as_ref())
                .map(|p| p.local);
            let Some(home) = self.displays.iter().filter(|d| d.key != id.display).min_by(|a, b| {
                let distance = |d: &DisplayInfo| {
                    old.map_or(0., |p| {
                        let c = d.bounds.clamp(p);
                        (p.x - c.x).hypot(p.y - c.y)
                    })
                };
                a.is_virtual
                    .cmp(&b.is_virtual)
                    .then_with(|| distance(a).total_cmp(&distance(b)))
                    .then_with(|| b.is_primary.cmp(&a.is_primary))
            }) else {
                return;
            };
            let pos = old.map_or_else(|| home.bounds.center(), |p| native_point(home.bounds, p));
            ScreenPos::new(ScreenId::new(self.me(), &home.key), pos)
        };
        if pointer {
            self.pointer = Some(at.clone());
        }
        if saved {
            self.local_cursor = Some(at.clone());
        }
        if exit {
            self.exit_point = Some(at.clone());
        }
        if parked {
            self.ref_display = Some(at.screen.display);
        }
        // gap_cancel restores the corrected pointer atomically. A remote
        // holder keeps its cursor; only our saved return points changed.
        if active {
            self.out.push(Output::Inject(InjectEvent::MoveTo { pos: at.local }));
        }
    }

    /// macOS has already moved before the tap sees a motion. Project back to
    /// the real edge first, then let normal portals, resistance, gaps and drag
    /// policy decide. A wall must warp back, not merely swallow the event.
    pub(super) fn dock_wall(&mut self, at: Point) -> Option<Point> {
        let hidden = self.excluded_local_display()?;
        if !hidden.bounds.contains(at) || self.gap.is_some() {
            return None;
        }
        if self.pointer_buttons_held() || self.dnd_pointer_active() {
            self.dock.deferred = true;
            return None;
        }
        let cursor = if self.holder == self.me() || self.fresh_join {
            &self.pointer
        } else if self.mouse_local() && !self.local_mouse_hidden {
            &self.local_cursor
        } else {
            return None;
        };
        let d = self
            .displays
            .iter()
            .filter(|d| d.key != hidden.key)
            .max_by_key(|d| (cursor.as_ref().is_some_and(|p| p.screen.display == d.key), d.is_primary))?;
        Some(native_point(d.bounds, at))
    }
}

// Stay inside half-open native bounds even after platform rounding.
fn native_point(bounds: Rect, at: Point) -> Point {
    Point::new(
        at.x.clamp(bounds.x, (bounds.right() - 1.).max(bounds.x)),
        at.y.clamp(bounds.y, (bounds.bottom() - 1.).max(bounds.y)),
    )
}
