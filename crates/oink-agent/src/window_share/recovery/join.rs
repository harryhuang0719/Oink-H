//! W0 `post` means queued locally. The writer can still be rejected before
//! the remote reader is installed. Only the viewer can acknowledge a source
//! challenge. While waiting we repeat tiny control records, never input or SDP.
use super::{Deadline, Duration, LinkId, WindowDirection};

// The first writer often beats the other owner's LinkReady by one turn.
// Repair that race quickly, then bound traffic if the peer stays unavailable.
const FIRST_RETRY: Duration = Duration::from_millis(80);
const MAX_RETRY: Duration = Duration::from_millis(640);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Signal {
    Rejoin,
    Ack,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Legacy,
    Source,
    Viewer,
}

pub(super) struct Join {
    role: Role,
    link: Option<LinkId>,
    sent: bool,
    received: bool,
    peer_opened: bool,
    delay: Duration,
    pub(super) retry_at: Option<Deadline>,
}

impl Join {
    pub(super) fn new(direction: WindowDirection, explicit_ack: bool) -> Self {
        let role = match (explicit_ack, direction) {
            (false, _) => Role::Legacy,
            (true, WindowDirection::Source) => Role::Source,
            (true, WindowDirection::Viewer) => Role::Viewer,
        };
        Self {
            role,
            link: None,
            sent: false,
            received: false,
            peer_opened: false,
            delay: FIRST_RETRY,
            retry_at: None,
        }
    }

    pub(super) fn reset_lane(&mut self) {
        // Forget both proofs. Keep the backoff on this link: a peer rejecting
        // early streams must not create a busy reopen/reject loop.
        self.sent = false;
        self.received = false;
    }

    fn select(&mut self, link: LinkId) {
        if self.link != Some(link) {
            self.reset_lane();
            self.link = Some(link);
            self.peer_opened = false;
            self.delay = FIRST_RETRY;
            self.retry_at = None;
        }
    }

    /// A notice from the viewer can initiate a hold, but is not evidence
    /// that it received the challenge, nor can an unsolicited Ack open one.
    pub(super) fn receive(&mut self, link: LinkId, signal: Signal) {
        match (self.role, signal) {
            (Role::Source, Signal::Ack) if self.link == Some(link) && self.sent => {
                self.received = true;
            }
            (_, Signal::Rejoin) => {
                self.select(link);
                // A viewer can answer its first challenge immediately. A late
                // viewer notice also wakes a backed-off source, but is NOT a
                // receipt. Duplicates or a lane reset cannot defeat pacing.
                if !self.peer_opened {
                    self.peer_opened = true;
                    if self.role != Role::Source || self.delay > FIRST_RETRY * 2 {
                        self.delay = FIRST_RETRY;
                        self.retry_at = None;
                    }
                }
                if self.role != Role::Source {
                    self.received = true;
                }
            }
            _ => {}
        }
    }

    /// The caller must check the selected W0 link, current facts, user
    /// authorization and absolute hold deadline on *each* attempt.
    pub(super) fn next(&mut self, link: LinkId, now: Deadline) -> Option<Signal> {
        self.select(link);
        if self.retry_at.is_some_and(|at| at > now) {
            return None;
        }
        self.retry_at = Some(now + self.delay);
        self.delay = (self.delay * 2).min(MAX_RETRY);
        Some(if self.role == Role::Viewer && self.received {
            Signal::Ack
        } else {
            Signal::Rejoin
        })
    }

    pub(super) fn posted(&mut self, signal: Signal) {
        if self.role != Role::Viewer || signal == Signal::Ack {
            self.sent = true;
        }
    }

    pub(super) fn agreed(&self, link: LinkId) -> bool {
        self.link == Some(link) && self.exchanged()
    }

    pub(super) fn exchanged(&self) -> bool {
        self.sent && self.received
    }
}
