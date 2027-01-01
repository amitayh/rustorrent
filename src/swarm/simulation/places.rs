//! What the swarm may do and has to do about connections: whom to dial and when, and whom
//! to let in.

use std::collections::{BTreeMap, BTreeSet};
use std::net::SocketAddr;

use tokio::time::Instant;

use super::{Case, FIRST_REDIAL, Limits};
use crate::swarm::event::{Event, SessionId};

/// A connection that is not ready yet, as the simulation keeps track of it
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Connecting {
    pub addr: SocketAddr,
    pub origin: Origin,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// We dialed the peer
    Dialed,
    /// The peer dialed us
    Accepted,
}

/// The connections and the addresses, as the swarm has to see them.
pub struct Places {
    limits: Limits,
    /// When the latest event happened
    now: Instant,
    /// Those that were found, without the ones that the swarm has to forget
    addresses: BTreeMap<SocketAddr, Address>,
    /// A peer has just dialed us, and the swarm has to let it in or refuse it
    incoming: Option<SocketAddr>,
    /// Of all connections so far
    ids: BTreeSet<SessionId>,
    /// The connections that are not ready yet
    connecting: BTreeMap<SessionId, Connecting>,
    /// The sessions that have not ended
    peers: BTreeMap<SessionId, SocketAddr>,
    /// What came up so far
    pub cases: Vec<Case>,
}

struct Address {
    dials: u32,
    /// Since the last session that lasted
    failures: u32,
    next_dial: NextDial,
    /// By the only limit that forbids the dial, while it is due
    held_back: Option<Case>,
}

#[derive(Debug, Clone, Copy)]
enum NextDial {
    /// It has to come as soon as there is a place
    Due,
    /// It may come from then on. The swarm has to notice that when it looks for addresses.
    From(Instant),
    /// Not before this dial has failed
    AfterDial,
    /// Not before this session has ended
    AfterSession { since: Instant },
}

impl Places {
    pub fn new(limits: Limits, now: Instant) -> Self {
        Self {
            limits,
            now,
            addresses: BTreeMap::new(),
            incoming: None,
            ids: BTreeSet::new(),
            connecting: BTreeMap::new(),
            peers: BTreeMap::new(),
            cases: Vec::new(),
        }
    }

    pub fn connecting(&self) -> impl Iterator<Item = (SessionId, Connecting)> {
        self.connecting
            .iter()
            .map(|(id, connecting)| (*id, *connecting))
    }

    /// Whether a connection of this `origin` to `addr` is not ready yet
    pub fn is_connecting(&self, addr: SocketAddr, origin: Origin) -> bool {
        let connecting = Connecting { addr, origin };
        self.connecting.values().any(|other| *other == connecting)
    }

    /// The swarm is about to be told of `event`.
    pub fn observe(&mut self, now: Instant, event: &Event) {
        self.now = now;
        match event {
            Event::PeerFound(addr) => self.found(*addr),
            Event::Announced { peers, .. } => {
                let known = self.addresses.len();
                for addr in peers {
                    self.found(*addr);
                }
                if self.addresses.len() > known {
                    self.cases.push(Case::AnnouncedPeers);
                }
            }
            Event::Incoming(addr) => {
                self.incoming = Some(*addr);
                self.look_for_due();
            }
            Event::Connected(id) => {
                let Connecting { addr, origin: _ } = self.connecting.remove(id).unwrap();
                if let Some(address) = self.addresses.get_mut(&addr) {
                    address.next_dial = NextDial::AfterSession { since: now };
                }
                self.peers.insert(*id, addr);
            }
            Event::ConnectFailed(id) => {
                let Connecting { addr, origin } = self.connecting.remove(id).unwrap();
                match origin {
                    Origin::Dialed => self.lost(addr),
                    Origin::Accepted => self.cases.push(Case::FailedAccept),
                }
                self.look_for_due();
            }
            Event::Disconnected(id) => {
                let addr = self.peers.remove(id).unwrap();
                self.lost(addr);
                self.look_for_due();
            }
            Event::Started
            | Event::AnnounceFailed(_)
            | Event::SearchEnded
            | Event::Received(_, _)
            | Event::Sent(_, _)
            | Event::BlockRead { .. }
            | Event::ReadFailed { .. }
            | Event::PieceStored(_)
            | Event::PieceCorrupt(_)
            | Event::StoreFailed(_)
            | Event::WakeUp
            | Event::Stop => {}
        }
    }

    pub fn tick(&mut self) {
        self.look_for_due();
    }

    /// A peer may be at `addr`. If it has a session, it has dialed us, and the swarm
    /// doesn't take note.
    fn found(&mut self, addr: SocketAddr) {
        if self.peers.values().any(|other| *other == addr) {
            return;
        }
        let address = Address {
            dials: 0,
            failures: 0,
            next_dial: NextDial::Due,
            held_back: None,
        };
        self.addresses.insert(addr, address);
    }

    /// A dial to `addr` failed, or a session with it ended.
    fn lost(&mut self, addr: SocketAddr) {
        if self.peers.values().any(|other| *other == addr) {
            return;
        }
        let Some(address) = self.addresses.get_mut(&addr) else {
            return;
        };
        let lasted = match address.next_dial {
            NextDial::AfterDial => false,
            NextDial::AfterSession { since } => self.now - since >= FIRST_REDIAL.get(),
            // It is waiting already: the peer dialed us while we dialed it, and left
            // before our dial failed
            NextDial::Due | NextDial::From(_) => return,
        };
        address.failures = if lasted { 0 } else { address.failures + 1 };
        let wait = FIRST_REDIAL.get() * 2_u32.pow(address.failures.saturating_sub(1));
        address.next_dial = NextDial::From(self.now + wait);
    }

    /// The swarm has to notice at this event which addresses have waited for long enough.
    fn look_for_due(&mut self) {
        for address in self.addresses.values_mut() {
            match address.next_dial {
                NextDial::From(time) if time <= self.now => address.next_dial = NextDial::Due,
                NextDial::From(_)
                | NextDial::Due
                | NextDial::AfterDial
                | NextDial::AfterSession { .. } => {}
            }
        }
    }

    /// The peer of this session is a seeder and so are we, so nobody dials it again.
    pub fn forget(&mut self, id: SessionId) {
        self.addresses.remove(&self.peers[&id]);
    }

    /// From here on, no connection may start.
    pub fn close(&mut self) {
        self.limits.connections = 0;
    }

    /// How many more connections there may be
    fn free_places(&self) -> usize {
        let taken = self.peers.len() + self.connecting.len();
        self.limits.connections.saturating_sub(taken)
    }

    /// How many more peers there may be before nobody is dialed
    fn missing_peers(&self) -> usize {
        let connecting = self.connecting.values();
        let dialing = connecting.filter(|connecting| connecting.origin == Origin::Dialed);
        let peers = self.peers.len() + dialing.count();
        self.limits.peers.saturating_sub(peers)
    }

    /// An address that has to be dialed as soon as there is a place
    fn due(&self) -> Option<SocketAddr> {
        let mut addresses = self.addresses.iter();
        let due = addresses.find(|(_, address)| address.is_due());
        due.map(|(addr, _)| *addr)
    }

    pub fn check_dial(&mut self, id: SessionId, addr: SocketAddr) {
        assert!(self.missing_peers() > 0, "dialed {addr}: too many peers");
        let address = self.addresses.get_mut(&addr);
        let address = address.unwrap_or_else(|| panic!("dialed {addr}: it is not known"));
        match address.next_dial {
            NextDial::Due => {}
            NextDial::From(time) if time <= self.now => {}
            NextDial::From(time) => panic!("dialed {addr}: {:?} early", time - self.now),
            NextDial::AfterDial => panic!("dialed {addr}: twice"),
            NextDial::AfterSession { .. } => panic!("dialed {addr}: it is connected"),
        }
        address.next_dial = NextDial::AfterDial;
        if address.dials > 0 {
            self.cases.push(Case::Redial);
        }
        address.dials += 1;
        self.cases.extend(address.held_back.take());
        self.begin(id, addr, Origin::Dialed);
    }

    pub fn check_accept(&mut self, id: SessionId, addr: SocketAddr) {
        assert_eq!(self.incoming.take(), Some(addr), "nobody dialed us");
        if let Some(due) = self.due() {
            let missing = self.missing_peers();
            assert_eq!(missing, 0, "{due} is due, but {addr} got the place");
        }
        self.begin(id, addr, Origin::Accepted);
    }

    pub fn check_refuse(&mut self, addr: SocketAddr) {
        assert_eq!(self.incoming.take(), Some(addr), "nobody dialed us");
        assert_eq!(self.free_places(), 0, "refused {addr}: there is a place");
        self.cases.push(Case::Refused);
    }

    /// A connection starts.
    fn begin(&mut self, id: SessionId, addr: SocketAddr, origin: Origin) {
        assert!(self.free_places() > 0, "{addr}: too many connections");
        assert!(self.ids.insert(id), "{addr}: {id:?} is not new");
        self.connecting.insert(id, Connecting { addr, origin });
    }

    /// The swarm has done everything it wants to do about an event.
    pub fn check_nothing_is_forgotten(&mut self) {
        if let Some(addr) = self.incoming {
            panic!("{addr} is neither let in nor refused");
        }
        let Some(due) = self.due() else {
            return;
        };
        let held_back = match (self.missing_peers(), self.free_places()) {
            (0, 0) => None,
            (0, _) => Some(Case::PeerLimit),
            (_, 0) => Some(Case::DialWaitedForPlace),
            (_, _) => panic!("there is a place for {due}, but it is not dialed"),
        };
        let addresses = self.addresses.values_mut();
        for address in addresses.filter(|address| address.is_due()) {
            address.held_back = held_back;
        }
    }

    pub fn print(&self) {
        for (id, connecting) in &self.connecting {
            eprintln!("{id:?}: {connecting:?}");
        }
        for (addr, address) in &self.addresses {
            let (dials, failures) = (address.dials, address.failures);
            eprint!("{addr}: {dials} dials, {failures} failures, ");
            match address.next_dial {
                NextDial::Due => eprintln!("has to be dialed"),
                NextDial::From(time) => eprintln!("may be dialed in {:?}", time - self.now),
                NextDial::AfterDial => eprintln!("is being dialed"),
                NextDial::AfterSession { .. } => eprintln!("is connected"),
            }
        }
    }
}

impl Address {
    fn is_due(&self) -> bool {
        match self.next_dial {
            NextDial::Due => true,
            NextDial::From(_) | NextDial::AfterDial | NextDial::AfterSession { .. } => false,
        }
    }
}
