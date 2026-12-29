//! A dock is a choice between two desktops on one physical panel, not an
//! arrangement edit. Only the input owner sees this projection. The Windows
//! owner always moves on its native desktop: the content underneath its mouse
//! already has a terminal W0 route, not another I0 destination.
use super::*;
use oink_foundation::window_share::{DisplayDock, valid_session_id, valid_source_display_key};

#[derive(Default)]
pub(super) struct State {
    binding: Option<DisplayDock>,
    peer_boot: Option<oink_foundation::session::Boot>,
    // Keep the exact, previously verified extension out of the way between
    // Close and the OS/layout independently observing its removal. A new offer
    // can reuse the UUID, including for a completely separate arrangement.
    retired: bool,
    verified: bool,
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
            self.dock.retired = false;
            self.dock.verified = false;
            self.dock.home = None;
            self.refresh_display_dock();
        }
    }

    /// Only the authenticated session owner sends these ordered transitions.
    /// Surface release (blur, controls, resize) is deliberately not a close.
    pub fn set_window_share_dock(&mut self, dock: Option<DisplayDock>) -> bool {
        if self.dock.retired || self.dock.binding == dock {
            return false;
        }
        let restoring = self.dock.binding.as_ref().is_some_and(|old| !old.visible);
        let binding = if let Some(next) = dock {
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
                || !self.admitted_boots.contains_key(&peer)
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
            self.dock.peer_boot = self.admitted_boots.get(&peer).copied();
            next
        } else {
            self.dock.retired = true;
            self.dock.binding.take().unwrap()
        };
        let wake_viewer = restoring && !self.dock.retired && binding.viewer == self.me();
        if self.dock.retired || !binding.visible {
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
        if peer != self.me()
            && self
                .dock
                .binding
                .as_ref()
                .is_some_and(|b| b.viewer == peer || b.source == peer)
        {
            self.set_window_share_dock(None);
        }
    }

    pub(super) fn dock_accepts_surface(&self, peer: DeviceId, session: &str) -> bool {
        self.dock
            .binding
            .as_ref()
            .is_none_or(|b| !self.dock.retired && b.viewer == self.me() && b.source == peer && b.session_id == session)
    }

    pub(super) fn dock_accepts_source(&self, peer: DeviceId, session: &str) -> bool {
        self.dock.binding.as_ref().is_none_or(|b| {
            !self.dock.retired && b.visible && b.source == self.me() && b.viewer == peer && b.session_id == session
        })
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
        self.refresh_display_dock();
    }

    /// Native facts, layout publication and the W0 report have independent
    /// clocks. Re-evaluate against the *unprojected* snapshot at each barrier.
    pub(super) fn refresh_display_dock(&mut self) {
        let excluded = self.dock_exclusion();
        if self.dock.excluded != excluded {
            if let Some(base) = self.dock.base.take() {
                self.layout = base;
            }
            if let Some(id) = &excluded
                && let Some(projected) = self.layout.without_screen(id)
            {
                self.dock.base = Some(std::mem::replace(&mut self.layout, projected));
            }
            self.dock.excluded = excluded;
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
        if mac && b.visible && !self.dock.retired && extension.is_some() {
            return eligible.then(|| ScreenId::new(b.viewer, &b.viewer_display));
        }
        // Native Windows never sees the virtual screen as an I0 target. The
        // same holds for a minimized viewer or a retiring display on the Mac.
        (self.dock.verified && (extension.is_some() || virtual_screen.is_some()))
            .then(|| ScreenId::new(b.source, &b.source_display))
    }

    pub(super) fn dock_excludes(&self, device: DeviceId, display: &str) -> bool {
        self.dock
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
