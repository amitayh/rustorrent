use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::net::SocketAddr;
use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use tokio::time::Instant;

/// Where peers may be, and when to dial them.
///
/// It remembers only addresses that were found. One that fails is dialed again later
/// and later, and forgotten in the end.
pub struct Addresses {
    known: HashMap<SocketAddr, Address>,
    first_redial: Duration,
    max_failed_dials: NonZeroU32,
    max_addresses: NonZeroUsize,
}

struct Address {
    state: State,
    /// Since the last connection that lasted
    failures: u32,
}

enum State {
    Waiting {
        /// From then on it may be dialed
        due: Instant,
    },
    /// The dial has neither connected nor failed yet
    Dialing,
    /// Whoever dialed
    Connected { since: Instant },
}

impl Addresses {
    pub fn new(
        first_redial: Duration,
        max_failed_dials: NonZeroU32,
        max_addresses: NonZeroUsize,
    ) -> Self {
        Self {
            known: HashMap::new(),
            first_redial,
            max_failed_dials,
            max_addresses,
        }
    }

    /// A peer may be at `addr`, and has no session. Returns whether the address is new
    /// here. If it is not, or if the list is full, nothing changes.
    pub fn insert(&mut self, now: Instant, addr: SocketAddr) -> bool {
        if self.known.len() >= self.max_addresses.get() {
            return false;
        }
        match self.known.entry(addr) {
            Entry::Occupied(_) => false,
            Entry::Vacant(entry) => {
                entry.insert(Address {
                    state: State::Waiting { due: now },
                    failures: 0,
                });
                true
            }
        }
    }

    /// A session with `addr` started.
    pub fn connected(&mut self, now: Instant, addr: SocketAddr) {
        if let Some(address) = self.known.get_mut(&addr) {
            address.state = State::Connected { since: now };
        }
    }

    /// The dial to `addr` failed or its session ended, and it has no other session.
    pub fn lost(&mut self, now: Instant, addr: SocketAddr) {
        let Entry::Occupied(mut entry) = self.known.entry(addr) else {
            return;
        };
        let address = entry.get_mut();
        address.failures = match address.state {
            // The peer dialed us while we dialed it, and has left before our dial failed
            State::Waiting { due: _ } => return,
            State::Connected { since } if now - since >= self.first_redial => 0,
            State::Dialing | State::Connected { since: _ } => address.failures + 1,
        };
        let doublings = address.failures.saturating_sub(1);
        let factor = 2_u32.saturating_pow(doublings);
        // `None` is too far away for an `Instant`, which is as good as never
        match now.checked_add(self.first_redial.saturating_mul(factor)) {
            Some(due) if address.failures < self.max_failed_dials.get() => {
                address.state = State::Waiting { due };
            }
            Some(_) | None => {
                entry.remove();
            }
        }
    }

    /// Nobody is dialed at `addr` any more, unless it is found again.
    pub fn forget(&mut self, addr: SocketAddr) {
        self.known.remove(&addr);
    }

    /// Returns the addresses to dial now: those that have been due for the longest, but
    /// only so many that at most `max_dials` are in progress together. This goes over
    /// all addresses, so it is not for every event.
    pub fn dial(&mut self, now: Instant, max_dials: usize) -> Vec<SocketAddr> {
        let mut in_progress = 0;
        let mut waiting = Vec::new();
        for (addr, address) in &mut self.known {
            match address.state {
                State::Waiting { due } if due <= now => waiting.push((due, *addr, address)),
                State::Waiting { due: _ } | State::Connected { since: _ } => {}
                State::Dialing => in_progress += 1,
            }
        }
        waiting.sort_unstable_by_key(|(due, addr, _)| (*due, *addr));
        waiting.truncate(max_dials.saturating_sub(in_progress));
        let mut to_dial = Vec::with_capacity(waiting.len());
        for (_, addr, address) in waiting {
            address.state = State::Dialing;
            to_dial.push(addr);
        }
        to_dial
    }

    /// Forgets all addresses, so that nobody is dialed any more.
    pub fn clear(&mut self) {
        self.known.clear();
    }
}
