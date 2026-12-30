//! macOS Bonjour can report our own service while the backend's UDP sends are
//! still blocked. Keep paired unicast evidence separate from discovery.
use crate::config_module::ConfigModule;
use oink_foundation::input::PermissionState;
use oink_network::LocalNetworkAccess;
use std::{
    net::IpAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

const IDLE: u8 = 0;
const ALLOWED: u8 = 1;
const BLOCKED: u8 = 2;
const UNCONFIRMED: u8 = 3;

#[derive(Default)]
struct PathEvidence {
    path: AtomicU8,
    retry: AtomicBool,
}

impl PathEvidence {
    fn observe(&self, next: u8) {
        let previous = self.path.swap(next, Ordering::AcqRel);
        if previous != next && next != IDLE {
            let result = match next {
                ALLOWED => "available",
                BLOCKED => "policy_denied",
                _ => "unconfirmed",
            };
            tracing::info!(result, "paired local network path changed");
        }
        if next == ALLOWED && matches!(previous, BLOCKED | UNCONFIRMED) {
            self.retry.store(true, Ordering::Release);
        } else if next != ALLOWED {
            self.retry.store(false, Ordering::Release);
        }
    }

    fn permission(&self, discovery: LocalNetworkAccess) -> PermissionState {
        match (self.path.load(Ordering::Acquire), discovery) {
            (BLOCKED, _) | (_, LocalNetworkAccess::Denied) => PermissionState::Denied,
            (UNCONFIRMED, _) => PermissionState::NotGranted,
            (_, LocalNetworkAccess::Granted) => PermissionState::Granted,
            _ => PermissionState::NotDetermined,
        }
    }
}

static PATH: PathEvidence = PathEvidence {
    path: AtomicU8::new(IDLE),
    retry: AtomicBool::new(false),
};

pub(crate) fn permission() -> PermissionState {
    PATH.permission(oink_network::local_network_access())
}

// Called only on the serial permission queue. Never dial or wait on a worker here.
#[unsafe(no_mangle)]
extern "C" fn oink_observe_local_path(state: u8) {
    if state == ALLOWED {
        oink_network::observe_local_network_access(LocalNetworkAccess::Granted);
    }
    PATH.observe(state);
}

unsafe extern "C" {
    fn oink_probe_local_peer(addresses: *const u32, count: usize);
}

pub(crate) fn probe(addresses: &[u32]) {
    // SAFETY: the native side selects one on-link address synchronously, copies
    // that integer and never retains the slice. An empty slice cancels the probe.
    unsafe { oink_probe_local_peer(addresses.as_ptr(), addresses.len()) }
}

#[derive(Default)]
pub(crate) struct Monitor {
    next: Option<Instant>,
    addresses: Option<Arc<Vec<IpAddr>>>,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Check,
    Cancel,
    Retry,
    None,
}

impl Monitor {
    fn next_action(&mut self, now: Instant, missing: bool, recovered: bool) -> Action {
        if !missing {
            return if self.next.take().is_some() {
                Action::Cancel
            } else {
                Action::None
            };
        }
        if recovered {
            self.next = Some(now + Duration::from_secs(60));
            return Action::Retry;
        }
        if self.next.is_none_or(|deadline| now >= deadline) {
            // A previous lookup may have run before Wi-Fi acquired a lease.
            // Use the existing observation clock, never a new background timer.
            let delay = if self.next.is_none() { 6 } else { 60 };
            self.next = Some(now + Duration::from_secs(delay));
            return Action::Check;
        }
        Action::None
    }

    fn interfaces(&mut self, addresses: Arc<Vec<IpAddr>>) {
        if self.addresses.as_deref() != Some(addresses.as_ref()) {
            self.addresses = Some(addresses);
            self.next = None;
        }
    }

    pub(crate) fn sample(&mut self, group: &ConfigModule, now: Instant, awake: bool) {
        let missing = awake
            && group
                .members()
                .members
                .iter()
                .any(|m| !m.is_self && !m.online && !m.protocol_incompatible);
        if missing {
            self.interfaces(group.local_addresses());
        } else {
            self.addresses = None;
        }
        match self.next_action(now, missing, PATH.retry.swap(false, Ordering::AcqRel)) {
            Action::Check => group.check_local_access(false),
            Action::Retry => group.local_access_restored(),
            Action::Cancel => group.cancel_local_check(),
            Action::None => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_bonjour_result_cannot_mask_a_waiting_or_blocked_udp_route() {
        let evidence = PathEvidence::default();
        let dns = LocalNetworkAccess::Granted;
        evidence.observe(UNCONFIRMED);
        assert_eq!(evidence.permission(dns), PermissionState::NotGranted);
        evidence.observe(BLOCKED);
        assert_eq!(evidence.permission(dns), PermissionState::Denied);
        evidence.observe(ALLOWED);
        assert_eq!(evidence.permission(dns), PermissionState::Granted);
        assert!(evidence.retry.swap(false, Ordering::AcqRel));
        evidence.observe(ALLOWED);
        assert!(!evidence.retry.load(Ordering::Acquire));
        assert_eq!(evidence.permission(LocalNetworkAccess::Denied), PermissionState::Denied);
        evidence.observe(BLOCKED);
        evidence.observe(IDLE);
        assert_eq!(
            evidence.permission(LocalNetworkAccess::NotDetermined),
            PermissionState::NotDetermined
        );
    }

    #[test]
    fn a_late_dhcp_lease_interrupts_cooldown_but_unchanged_interfaces_do_not() {
        let mut monitor = Monitor::default();
        let start = Instant::now();
        monitor.interfaces(Arc::default());
        assert_eq!(monitor.next_action(start, true, false), Action::Check);
        assert_eq!(
            monitor.next_action(start + Duration::from_secs(7), true, false),
            Action::Check
        );
        let address = IpAddr::from([192, 168, 10, 23]);
        monitor.interfaces(Arc::new(vec![address]));
        assert_eq!(
            monitor.next_action(start + Duration::from_secs(10), true, false),
            Action::Check
        );
        monitor.interfaces(Arc::new(vec![address]));
        assert_eq!(
            monitor.next_action(start + Duration::from_secs(11), true, false),
            Action::None
        );
    }

    #[test]
    fn cold_login_delayed_wifi_recovery_and_sleep_do_not_loop_or_redial_healthy_peers() {
        let mut monitor = Monitor::default();
        let start = Instant::now();
        let at = |n| start + Duration::from_secs(n);
        assert_eq!(monitor.next_action(at(0), false, false), Action::None);
        assert_eq!(monitor.next_action(at(2), true, false), Action::Check);
        assert_eq!(monitor.next_action(at(4), true, false), Action::None);
        assert_eq!(monitor.next_action(at(8), true, false), Action::Check);
        assert_eq!(monitor.next_action(at(10), true, true), Action::Retry);
        assert_eq!(monitor.next_action(at(12), true, false), Action::None);
        assert_eq!(monitor.next_action(at(14), false, true), Action::Cancel);
        assert_eq!(monitor.next_action(at(16), false, false), Action::None);
        assert_eq!(monitor.next_action(at(18), true, false), Action::Check);
    }
}
