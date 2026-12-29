//! Local consent for viewer-initiated, source-owned extended desktops.
//! Display names, addresses and reconnecting transport links are never credentials.
use super::{invalid, parse_os, unavailable};
use crate::{
    api::{ApiResult, DeviceKey, DisplayAccess, Os},
    config_module::{MemberInfo, MemberTable},
    node::{Node, lock},
};
use oink_foundation::{DeviceId, GroupId};

fn scope(group: GroupId, source: &MemberInfo, viewer: &MemberInfo) -> String {
    crate::config::display_request_scope(
        group,
        (source.device, &source.membership),
        (viewer.device, &viewer.membership),
    )
}

fn rows(group: GroupId, local: DeviceId, table: &MemberTable, saved: &[String]) -> Vec<DisplayAccess> {
    let Some(source) = table.members.iter().find(|m| m.is_self && m.device == local) else {
        return vec![];
    };
    table
        .members
        .iter()
        .filter(|m| !m.is_self && m.device != local && parse_os(&m.os) == Os::Windows)
        .map(|viewer| {
            let scope = scope(group, source, viewer);
            DisplayAccess {
                peer: viewer.device.into(),
                allowed: saved.contains(&scope),
                scope,
            }
        })
        .collect()
}

fn edit(entries: &mut [DisplayAccess], peer: DeviceKey, expected: &str, allowed: bool) -> ApiResult<Vec<String>> {
    let entry = entries
        .iter_mut()
        .find(|entry| entry.peer == peer && entry.scope == expected)
        .ok_or_else(|| invalid("display_peer_changed"))?;
    entry.allowed = allowed;
    // Keep only grants belonging to current memberships, including offline members.
    Ok(entries
        .iter()
        .filter(|entry| entry.allowed)
        .map(|entry| entry.scope.clone())
        .collect())
}

impl Node {
    /// An opaque local storage key, not an authorization. Do not use a device
    /// name or a reused computer ID to resurrect a previous pairing's desktop.
    pub(crate) fn display_session_scope(&self, peer: DeviceId) -> Option<String> {
        let config = self.link_config().ok()?;
        if !config.display_member_current(peer) || self.id() == peer {
            return None;
        }
        let table = config.members();
        let source = table.members.iter().find(|m| m.is_self && m.device == self.id())?;
        let viewer = table
            .members
            .iter()
            .find(|m| !m.is_self && m.device == peer && parse_os(&m.os) == Os::Windows)?;
        Some(scope(config.applied().group, source, viewer))
    }

    pub(super) fn display_access(&self) -> ApiResult<Vec<DisplayAccess>> {
        if !cfg!(target_os = "macos") {
            return Ok(vec![]);
        }
        let config = self.link_config()?;
        let settings = lock(&self.inner.config);
        if !config.display_members_current() {
            return Err(unavailable("display_peer_changed"));
        }
        let table = config.members();
        let state = config.applied();
        Ok(rows(
            state.group,
            self.id(),
            &table,
            &settings.settings.display_request_scopes,
        ))
    }

    pub(super) fn change_display_access(
        &self,
        peer: DeviceKey,
        expected: &str,
        allowed: bool,
    ) -> ApiResult<Vec<DisplayAccess>> {
        let _gate = self.owner_gate();
        if !cfg!(target_os = "macos") {
            return Err(invalid("display_peer_changed"));
        }
        let config = self.link_config()?;
        let mut settings = lock(&self.inner.config);
        if !config.display_members_current() {
            return Err(invalid("display_peer_changed"));
        }
        let mut entries = rows(
            config.applied().group,
            self.id(),
            &config.members(),
            &settings.settings.display_request_scopes,
        );
        let scopes = edit(&mut entries, peer, expected, allowed)?;
        settings
            .update(|prefs| prefs.display_request_scopes = scopes)
            .map_err(|err| unavailable(err.to_string()))?;
        drop(settings);
        if !allowed && let Some(handle) = self.inner.window_share.get() {
            handle.revoke_display_request(peer.0);
            self.refresh_display_hotkey();
        }
        Ok(entries)
    }

    /// The stream owner also requires a live authenticated direct connection
    /// and the negotiated source/viewer capability before and during capture.
    pub(crate) fn allows_display_request(&self, peer: DeviceId) -> bool {
        if !cfg!(target_os = "macos") || peer == self.id() {
            return false;
        }
        let Ok(config) = self.link_config() else { return false };
        let state = config.applied();
        if !config.display_member_current(peer) || state.paused || state.emergency {
            return false;
        }
        let table = config.members();
        let Some(source) = table.members.iter().find(|m| m.is_self && m.device == self.id()) else {
            return false;
        };
        let Some(viewer) = table
            .members
            .iter()
            .find(|m| m.device == peer && !m.is_self && m.online && parse_os(&m.os) == Os::Windows)
        else {
            return false;
        };
        let key = scope(state.group, source, viewer);
        let stored = lock(&self.inner.config);
        stored.settings.screen_shared && stored.settings.display_request_scopes.contains(&key)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn member(id: u8, local: bool) -> MemberInfo {
        MemberInfo {
            device: DeviceId([id; 32]),
            is_self: local,
            name: "Studio".into(),
            os: if local { "macos" } else { "windows" }.into(),
            online: true,
            facts: None,
            added_by: None,
            added_at_ms: 1,
            membership: [id; 32],
            last_connected_ms: None,
            address_stale: false,
            protocol_incompatible: false,
        }
    }
    #[test]
    fn approval_is_local_to_one_source_and_viewer_membership() {
        let mut table = MemberTable {
            members: vec![member(1, true), member(2, false), member(3, false)],
        };
        let local = table.members[0].device;
        let group = GroupId([8; 16]);
        let mut entries = rows(group, local, &table, &[]);
        assert_eq!(entries.len(), 2);
        let target = entries[0].clone();
        let other = entries[1].peer;
        assert!(edit(&mut entries, other, &target.scope, true).is_err());
        let scopes = edit(&mut entries, target.peer, &target.scope, true).unwrap();
        assert!(entries[0].allowed && !entries[1].allowed);
        table.members[1].name = "Renamed".into();
        table.members[1].online = false;
        assert!(rows(group, local, &table, &scopes)[0].allowed);
        assert!(!rows(GroupId([9; 16]), local, &table, &scopes)[0].allowed);
        for index in [0, 1] {
            let mut changed = table.clone();
            changed.members[index].membership = [9; 32];
            let mut now = rows(group, local, &changed, &scopes);
            assert!(!now[0].allowed);
            assert!(edit(&mut now, target.peer, &target.scope, true).is_err());
        }
        assert!(
            edit(&mut entries, target.peer, &target.scope, false)
                .unwrap()
                .is_empty()
        );
    }
    #[test]
    fn grants_default_off_persist_locally_and_can_be_revoked() {
        use crate::config::AgentConfig;
        let temp = tempfile::tempdir().unwrap();
        let load = || AgentConfig::load_from(temp.path()).unwrap();
        let mut config = load();
        let preferences = config.owner().preferences();
        assert!(config.settings.display_request_scopes.is_empty());
        config
            .update(|s| s.display_request_scopes = vec!["a".repeat(64)])
            .unwrap();
        let mut fresh = load();
        assert_eq!(fresh.settings.display_request_scopes, vec!["a".repeat(64)]);
        assert_eq!(fresh.owner().preferences(), preferences);
        fresh.update(|s| s.display_request_scopes.clear()).unwrap();
        assert!(load().settings.display_request_scopes.is_empty());
    }
}
