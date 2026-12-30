//! Admission stays on the network thread; the pooled TCP work stays ordinary.
use super::super::tcp::{
    self,
    port::{Delivery, Endpoint},
};
use super::*;
use crate::link::control::{LowBinding, LowMsg, NextHopBinding};

pub(super) struct Probe {
    next: Instant,
    pending: Option<(u64, Instant)>,
}
impl Probe {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            next: now,
            pending: None,
        }
    }

    pub(super) fn deadline(&self) -> Instant {
        self.pending
            .map_or(self.next, |(_, sent)| sent + crate::pace::PROBE_TIMEOUT)
    }

    fn issue(&mut self, now: Instant, sequence: &mut u64) -> Option<(u64, bool)> {
        if now < self.deadline() {
            return None;
        }
        // A short file write may finish, drop its probe, and start another
        // on the very same connection before the old response arrives.
        *sequence += 1;
        let expired = self.pending.replace((*sequence, now)).is_some();
        self.next = now + crate::pace::PERIOD;
        Some((*sequence, expired))
    }

    fn answer(&mut self, nonce: u64, now: Instant) -> Option<Duration> {
        let (expected, sent) = self.pending?;
        if nonce != expected || now >= self.deadline() {
            return None;
        }
        self.pending = None;
        Some(now.saturating_duration_since(sent))
    }
}
impl Network {
    pub(super) fn ensure_n1(&mut self, connection: ConnectionId) {
        if self.n1.contains_key(&connection) || self.n1_retry.contains_key(&connection) {
            return;
        }
        let Some(&uid) = self.connections.get(&connection) else {
            return;
        };
        let Some(boot) = self.core.connection_boot(connection) else {
            return;
        };
        let (hop, receiver) = tcp::N1::new(connection, boot, self.physical[&uid].connection.remote_address());
        let header = StreamHeader {
            route_tag: 0,
            priority: Priority::Normal,
            tag: StreamTag {
                kind: StreamKind::LowControl,
                ordinal: 1,
            },
            datagram_flow: 0,
        };
        let source = Source::Pool(wire::PoolSource {
            receiver,
            advert: hop.advert.clone(),
            port: self.low_port.clone(),
            prefer_info: true,
        });
        self.writers
            .push_back(Box::new(Writer::new(uid, header, None, source, None)));
        self.n1.insert(connection, hop);
    }
    pub(super) fn close_n1(&mut self, uid: usize) {
        let Some(connection) = self.physical.get(&uid).and_then(|p| p.id) else {
            return;
        };
        self.n1.remove(&connection);
        self.writers.retain_mut(|writer| {
            if writer.uid == uid && writer.header.tag.kind == StreamKind::LowControl {
                writer.abort(StreamCode::None);
                false
            } else {
                true
            }
        });
        self.readers.retain_mut(|reader| {
            if reader.uid == uid && reader.header.is_some_and(|h| h.tag.kind == StreamKind::LowControl) {
                reader.stop(StreamCode::None);
                false
            } else {
                true
            }
        });
        self.n1_retry
            .insert(connection, Instant::now() + Duration::from_secs(1));
        self.publish();
    }
    pub(super) fn retry_n1(&mut self, now: Instant) {
        let retries: Vec<_> = self
            .n1_retry
            .iter()
            .filter_map(|(connection, deadline)| (*deadline <= now).then_some(*connection))
            .collect();
        for connection in retries {
            if !self.connections.contains_key(&connection) {
                self.n1_retry.remove(&connection);
                continue;
            }
            // Ordinary pool cleanup must finish before this same physical hop
            // can admit new operations. This snapshot read never waits on it.
            if self.shared.hub.status.load().iter().any(|s| s.connection == connection) {
                continue;
            }
            self.n1_retry.remove(&connection);
            self.ensure_n1(connection);
            self.publish_low();
        }
    }
    pub(super) fn publish_low(&self) {
        let mut routes: Vec<_> = self
            .core
            .links
            .values()
            .filter(|l| l.installed && !l.frozen() && !self.old_lanes.contains(&l.id))
            .map(|l| tcp::Route {
                agreement: self.logical.get(&l.id).cloned().or_else(|| {
                    (l.path() == LinkPath::Direct)
                        .then(|| {
                            self.connections
                                .get(&l.hop.connection_id)
                                .and_then(|uid| self.physical.get(uid))
                                .and_then(|p| p.bootstrap.selected())
                                .map(|s| s.agreement.clone())
                        })
                        .flatten()
                }),
                endpoint: Some(Endpoint {
                    link: l.id,
                    peer: l.peer,
                }),
                wire: l.wire,
                source: self.core.boot,
                target: l.peer,
                hops: vec![l.hop.connection_id],
                ready: l.state == LinkState::Ready,
            })
            .collect();
        for (wire, source, target, reservation) in self.core.transit_paths() {
            routes.push(tcp::Route {
                agreement: None,
                endpoint: None,
                wire,
                source,
                target,
                hops: vec![reservation.source_connection, reservation.target_connection],
                ready: true,
            });
        }
        let hops: Vec<_> = self
            .n1
            .iter()
            .filter(|(id, _)| self.connections.contains_key(id))
            .map(|(_, h)| h.clone())
            .collect();
        let current = self.shared.hub.view.load();
        if current.routes == routes
            && current.hops.len() == hops.len()
            && current
                .hops
                .iter()
                .all(|old| hops.iter().any(|new| Arc::ptr_eq(old, new)))
        {
            return;
        }
        self.shared.hub.view.store(Arc::new(tcp::View { routes, hops }));
        self.shared.hub.changed.notify_waiters();
    }
    pub(super) fn low_message(&mut self, uid: usize, bytes: Vec<u8>) -> Option<Delivery> {
        let Ok(LinkMsg::Low { binding, message }) = super::super::control_wire::decode(&bytes) else {
            return None;
        };
        let connection = self.physical.get(&uid)?.id?;
        if binding.hop.connection_id != connection || !message.is_hop_control() {
            return None;
        }
        let grant = self.low_port.grant(binding)?;
        let forward = if grant.endpoint.is_none() {
            let (other, _) = self.core.relay_route(connection, binding.hop.route_tag)?;
            let peer = self.core.connection_boot(other)?.device_id;
            Some(self.low_port.grant(LowBinding {
                hop: NextHopBinding {
                    peer,
                    connection_id: other,
                    route_tag: binding.hop.route_tag,
                },
                ..binding
            })?)
        } else {
            None
        };
        let delivery = Delivery {
            grant,
            forward,
            message: *message,
            refusal: None,
        };
        self.deliver_low(delivery)
    }
    pub(super) fn deliver_low(&mut self, mut delivery: Delivery) -> Option<Delivery> {
        if !self.low_port.low_current(delivery.grant) {
            return None;
        }
        if let LowMsg::Open(request) = &delivery.message
            && request.purpose == crate::LowTcpPurpose::Transfer
            && let Some(endpoint) = delivery.grant.endpoint
        {
            if request.binding != delivery.grant.binding {
                return None;
            }
            // N1 may overtake C0 Done. Retain this one decoded message in the
            // reader until the exact link is admitted; never promote it here.
            if self
                .core
                .links
                .get(&endpoint.link)
                .is_some_and(|link| link.state == LinkState::HalfOpen)
            {
                return Some(delivery);
            }
            if self.core.inbound(endpoint.link).is_err() {
                delivery.refusal = Some("unavailable: link is not ready".into());
            } else if u8::try_from(request.kind)
                .ok()
                .and_then(StreamKind::from_wire)
                .is_none_or(|kind| !self.modules.contains_key(&kind) || !self.low_port.admit_kind(delivery.grant, kind))
            {
                delivery.refusal = Some("unavailable: unsupported module".into());
            }
        }
        let hop = self.n1.get(&delivery.grant.binding.hop.connection_id)?;
        match hop.input.try_send(delivery) {
            Ok(()) => None,
            Err(mpsc::error::TrySendError::Full(delivery)) => Some(delivery),
            Err(mpsc::error::TrySendError::Closed(_)) => None,
        }
    }
    pub(super) fn probe_tick(&mut self, now: Instant) {
        self.probes.retain(|&connection, probe| {
            if !self.connections.contains_key(&connection) {
                return false;
            }
            if let Some((nonce, expired)) = probe.issue(now, &mut self.probe_nonce) {
                if expired {
                    self.shared.hub.observed.rcu(|old| {
                        let mut next = (**old).clone();
                        next.insert(connection, None);
                        next
                    });
                    self.shared.hub.changed.notify_waiters();
                }
                self.core.send(connection, 0, LinkMsg::HopProbe { nonce });
            }
            true
        });
    }
    pub(super) fn probe_pong(&mut self, connection: ConnectionId, nonce: u64) {
        let now = Instant::now();
        let Some(rtt) = self
            .probes
            .get_mut(&connection)
            .and_then(|probe| probe.answer(nonce, now))
        else {
            return;
        };
        self.shared.hub.observed.rcu(|old| {
            let mut next = (**old).clone();
            next.insert(connection, Some((rtt, now)));
            next
        });
        self.shared.hub.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pace::{PERIOD, PROBE_TIMEOUT};

    #[test]
    fn late_probe_from_a_previous_file_cannot_prime_a_new_writer() {
        let mut sequence = 0;
        let start = Instant::now();
        let (old, _) = Probe::new(start).issue(start, &mut sequence).unwrap();
        let mut current = Probe::new(start + PERIOD);
        let (nonce, _) = current.issue(start + PERIOD, &mut sequence).unwrap();
        assert_eq!(current.answer(old, start + PERIOD), None);
        assert_eq!(current.answer(nonce, start + PERIOD * 2), Some(PERIOD));
        assert_eq!(current.answer(nonce, start + PERIOD * 2), None);
    }

    #[test]
    fn overdue_probe_cannot_escape_timeout_by_racing_the_next_tick() {
        let mut sequence = 0;
        let start = Instant::now();
        let mut probe = Probe::new(start);
        let (nonce, _) = probe.issue(start, &mut sequence).unwrap();
        assert!(probe.issue(start + PERIOD, &mut sequence).is_none());
        let expiry = start + PROBE_TIMEOUT;
        assert_eq!(probe.answer(nonce, expiry), None);
        let (fresh, expired) = probe.issue(expiry, &mut sequence).unwrap();
        assert!(expired);
        assert_eq!(probe.answer(nonce, expiry), None);
        let delay = Duration::from_millis(7);
        assert_eq!(probe.answer(fresh, expiry + delay), Some(delay));
        assert_eq!(probe.deadline(), expiry + PERIOD);
        assert!(!probe.issue(expiry + PERIOD, &mut sequence).unwrap().1);
    }
}
