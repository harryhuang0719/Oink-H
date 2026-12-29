//! Open directly in the last confirmed mode; never replay a desktop origin,
//! permission, pending command or client rectangle from another pairing.
use super::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StartupMode {
    resolution: DisplayResolution,
    size: ViewerSize,
}

impl Default for StartupMode {
    fn default() -> Self {
        let resolution = DisplayResolution::Fixed1200p;
        Self {
            resolution,
            size: resolution.fixed_size().expect("fixed desktop"),
        }
    }
}

impl StartupMode {
    /// Fixed presets have canonical dimensions, but the clock belongs to the
    /// viewer. Follow remembers only its last settled, usable picture area.
    fn checked(mut self, enhanced: bool) -> Option<Self> {
        if !self.size.valid() {
            return None;
        }
        if let Some(fixed) = self.resolution.fixed_request(self.size.refresh_hz, enhanced) {
            if self.size.display_mode(true) != fixed.display_mode(true) || self.size.scale != fixed.scale {
                return None;
            }
            self.size = fixed;
        } else {
            if self.size.width < 320 || self.size.height < 200 {
                return None;
            }
            self.size.refresh_hz = self.size.refresh_hz.min(60);
        }
        Some(self)
    }

    pub(super) fn load(node: &Node, scope: Option<&str>, workspace: Option<&mut DisplayWorkspace>) -> Self {
        let (Some(scope), Some(workspace)) = (scope, workspace) else {
            return Self::default();
        };
        let saved = lock(&node.inner.config)
            .settings
            .display_startup_modes
            .get(scope)
            .copied();
        let initial = saved
            .and_then(|mode| mode.checked(workspace.enhanced))
            .unwrap_or_default();
        workspace.resolution = initial.resolution;
        initial
    }

    pub(super) fn request(self, flexible: bool) -> (DisplayMode, u32) {
        let mode = self.size.display_mode(flexible);
        (mode, mode.video_fps(self.size.refresh_hz))
    }

    pub(super) fn confirmed(session: &Session) -> Option<Self> {
        let view = &session.view;
        let workspace = view.workspace.as_ref()?;
        if view.direction != WindowDirection::Source
            || view.state != WindowState::Ready
            || session.resizing
            || !session.viewer_reported
            || view.geometry.rtp_timestamp.is_none()
        {
            return None;
        }
        let mode = Self {
            resolution: workspace.resolution,
            size: session.viewer?,
        }
        .checked(workspace.enhanced)?;
        let expected = mode.size.display_mode(true);
        let g = view.geometry;
        (expected.pixels == (g.width, g.height)
            && g.rect.width == f64::from(expected.points.0)
            && g.rect.height == f64::from(expected.points.1))
        .then_some(mode)
    }

    /// Called on the teardown worker, never on the input path. Closing the
    /// session is a natural write boundary for continuous Follow resizing.
    pub(super) fn remember(self, node: &Node, peer: DeviceId, scope: String) {
        let _gate = node.owner_gate();
        if node.display_session_scope(peer).as_ref() != Some(&scope) {
            return;
        }
        let mut config = lock(&node.inner.config);
        if config.settings.display_startup_modes.get(&scope) == Some(&self) {
            return;
        }
        if let Err(error) = config.update(|settings| {
            settings.display_startup_modes.insert(scope, self);
        }) {
            tracing::warn!(%error, "could not save the extended display mode");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentConfig;

    #[test]
    fn startup_restores_native_density_without_changing_an_old_viewer_clock() {
        let mut size = DisplayResolution::Fixed1800p.fixed_size().unwrap();
        size.refresh_hz = 60;
        let saved = StartupMode {
            resolution: DisplayResolution::Fixed1800p,
            size,
        };
        let (mode, rate) = saved.checked(true).unwrap().request(true);
        assert_eq!(
            (mode.points, mode.pixels, mode.density, rate),
            ((1440, 900), (2880, 1800), 2, 60)
        );
        assert_eq!(saved.checked(false).unwrap().request(true), (mode, 30));
        size.refresh_hz = 120;
        assert_eq!(StartupMode { size, ..saved }.checked(true).unwrap().request(true).1, 60);
        size.width = 1920;
        assert!(StartupMode { size, ..saved }.checked(true).is_none());
    }

    #[test]
    fn startup_restores_1600p_hidpi_and_obeys_the_confirmed_viewer_clock() {
        let resolution = DisplayResolution::Fixed1600p;
        for (reported, expected) in [(0, 60), (30, 30), (48, 48), (60, 60), (144, 60)] {
            let size = ViewerSize {
                refresh_hz: reported,
                ..resolution.fixed_size().unwrap()
            };
            let saved = StartupMode { resolution, size };
            let (mode, fps) = saved.checked(true).unwrap().request(true);
            assert_eq!(
                (mode.points, mode.pixels, mode.density, fps),
                ((1280, 800), (2560, 1600), 2, expected)
            );
            assert_eq!(saved.checked(false).unwrap().request(true), (mode, 30));
        }
    }

    #[test]
    fn follow_uses_the_last_settled_picture_not_a_minimized_window_or_a_late_resize() {
        let size = ViewerSize {
            width: 2784,
            height: 1666,
            scale: 2.0,
            refresh_hz: 60,
        };
        let mode = StartupMode {
            resolution: DisplayResolution::Follow,
            size,
        };
        let mut session = Session::new(
            placeholder(DeviceId([11; 32]), "8".repeat(32), "Mac", WindowDirection::Source),
            false,
        );
        session.viewer = Some(size);
        session.view.workspace = Some(DisplayWorkspace {
            resolution: mode.resolution,
            enhanced: true,
            ..Default::default()
        });
        session.view.state = WindowState::Ready;
        session.view.geometry = WindowGeometry {
            revision: 2,
            width: 2784,
            height: 1666,
            rtp_timestamp: Some(4700),
            rect: WindowRect {
                x: -1392.,
                y: 0.,
                width: 1392.,
                height: 833.,
            },
        };
        assert!(
            StartupMode::confirmed(&session).is_none(),
            "the source placeholder is not an acknowledgement"
        );
        session.viewer_reported = true;
        assert_eq!(StartupMode::confirmed(&session), Some(mode));
        session.resizing = true;
        assert!(StartupMode::confirmed(&session).is_none());
        session.resizing = false;
        session.view.geometry.rtp_timestamp = None;
        assert!(StartupMode::confirmed(&session).is_none());
        session.view.geometry.rtp_timestamp = Some(4700);
        session.viewer = Some(ViewerSize { width: 1600, ..size });
        assert!(StartupMode::confirmed(&session).is_none());
        assert!(
            StartupMode {
                size: ViewerSize {
                    width: 1,
                    height: 1,
                    ..size
                },
                ..mode
            }
            .checked(true)
            .is_none()
        );
    }

    #[test]
    fn saved_modes_survive_reload_but_never_follow_a_repaired_membership_or_grant_access() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = AgentConfig::load_from(dir.path()).unwrap();
        let scope = |stamp: u8| {
            crate::config::display_request_scope(
                oink_foundation::GroupId([1; 16]),
                (DeviceId([2; 32]), &[3; 32]),
                (DeviceId([4; 32]), &[stamp; 32]),
            )
        };
        let mode = StartupMode {
            resolution: DisplayResolution::Fixed1600p,
            size: DisplayResolution::Fixed1600p.fixed_size().unwrap(),
        };
        config
            .update(|s| {
                s.display_startup_modes.insert(scope(5), mode);
            })
            .unwrap();
        let config = AgentConfig::load_from(dir.path()).unwrap();
        assert_eq!(config.settings.display_startup_modes.get(&scope(5)), Some(&mode));
        assert!(!config.settings.display_startup_modes.contains_key(&scope(6)));
        assert!(config.settings.display_request_scopes.is_empty());
    }
}
