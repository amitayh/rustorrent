use super::*;

/// A simulated peer. What it sends reaches the swarm later and in the same order, so
/// each of the two can act on something that has changed on the other side.
pub struct Peer {
    pub addr: SocketAddr,
    role: Role,
    dialer: Dialer,
    chokes_us_again: ChokesUsAgain,
    pieces: PieceSet,
    pub activity: Activity,
    /// `None` while it is away
    pub session: Option<Session>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Has every piece and sends only valid data. It may choke us or pause, but it
    /// always comes back. It leaves only if it is up to the swarm to get it back.
    HonestSeeder,
    /// May also leave, connect again, and send bad data
    Unreliable,
    /// Like `Unreliable`, but some time after it unchoked us it stops for good, and
    /// stays connected
    Doomed,
}

/// Who starts the sessions of a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialer {
    Peer,
    /// It hears of the address only once, and has to remember it
    Swarm,
    /// As with `Swarm`, but it also dials us from the same address
    Both,
}

/// Whether a peer that has unchoked us ever chokes us again.
#[derive(Debug, Clone, Copy)]
pub enum ChokesUsAgain {
    /// Then only a delivery can end a stall. Otherwise the next unchoke does too, and
    /// hides it if the swarm no longer asks a peer that has stalled.
    Never,
    Sometimes,
}

/// A peer that is not awake stays connected, but nothing arrives from it, not even
/// what it has sent before.
#[derive(Debug, Clone, Copy)]
pub enum Activity {
    Awake,
    /// As the time since the start
    PausedUntil(Duration),
    StoppedForGood,
}

/// Whether a peer takes what we send it.
#[derive(Debug, Clone, Copy)]
pub enum Appetite {
    Reads,
    /// It stays connected, and may go on sending
    StoppedReading,
}

/// One connection, as the peer sees it.
pub struct Session {
    pub id: SessionId,
    pub appetite: Appetite,
    /// What our side was told to send and has not sent yet, the oldest first
    pub unsent: VecDeque<ToPeer>,
    /// The blocks it asked us for, also those that it got
    wanted: Vec<ByteRange>,
    /// What we last told it
    our_interest: Interest,
    requests: Requests,
    /// What it sent us and has not arrived yet, the oldest first
    sent: VecDeque<FromPeer>,
}

/// What a peer does with our requests.
pub enum Requests {
    /// It drops them, because it chokes us
    Dropped,
    /// It answers them. These are the ones it still has to.
    Kept(Vec<BlockId>),
}

/// The peers in the order in which they come. Exactly one is an honest seeder, and if
/// any are doomed, at least one of them goes before it.
pub fn random_roles(rng: &mut StdRng) -> Vec<Role> {
    // Often nobody but the seeder is left to finish the download
    let doomed = *[0.2, 1.0].choose(rng).unwrap();
    let mut roles: Vec<_> = (0..rng.random_range(0..MAX_PEERS))
        .map(|_| {
            if rng.random_bool(doomed) {
                Role::Doomed
            } else {
                Role::Unreliable
            }
        })
        .collect();
    let first_doomed = roles.iter().position(|role| *role == Role::Doomed);
    let earliest = first_doomed.map_or(0, |index| index + 1);
    let seeder = rng.random_range(earliest..=roles.len());
    roles.insert(seeder, Role::HonestSeeder);
    roles
}

pub fn random_dialer(role: Role, rng: &mut StdRng) -> Dialer {
    let dialers: &[Dialer] = match role {
        Role::HonestSeeder => &[Dialer::Peer, Dialer::Swarm],
        Role::Unreliable => &[Dialer::Peer, Dialer::Swarm, Dialer::Swarm, Dialer::Both],
        // It could keep the place that the seeder needs
        Role::Doomed => &[Dialer::Peer],
    };
    *dialers.choose(rng).unwrap()
}

impl Peer {
    pub fn new(
        role: Role,
        dialer: Dialer,
        addr: SocketAddr,
        geometry: &Geometry,
        rng: &mut StdRng,
    ) -> Self {
        let share = match role {
            Role::HonestSeeder => 1.0,
            Role::Unreliable | Role::Doomed => *[0.5, 1.0].choose(rng).unwrap(),
        };
        let mut pieces = geometry.no_pieces();
        for piece in geometry.pieces().filter(|_| rng.random_bool(share)) {
            pieces.insert(piece);
        }
        let chokes_us_again = [
            ChokesUsAgain::Never,
            ChokesUsAgain::Never,
            ChokesUsAgain::Sometimes,
        ];
        Self {
            addr,
            role,
            dialer,
            chokes_us_again: *chokes_us_again.choose(rng).unwrap(),
            pieces,
            activity: Activity::Awake,
            session: None,
        }
    }

    /// Whether it is one that dials us, and doesn't wait for our answer already.
    pub fn can_dial_us(&self, places: &Places) -> bool {
        match self.dialer {
            Dialer::Swarm => false,
            Dialer::Peer | Dialer::Both => !places.is_connecting(self.addr, Origin::Accepted),
        }
    }

    /// Starts a session, in which it first tells us what it has.
    pub fn connect(&mut self, id: SessionId, rng: &mut StdRng) {
        let sent = if rng.random_ratio(3, 4) {
            VecDeque::from([FromPeer::Bitfield(self.pieces.clone())])
        } else {
            self.pieces.iter().map(FromPeer::Have).collect()
        };
        self.session = Some(Session {
            id,
            appetite: Appetite::Reads,
            unsent: VecDeque::new(),
            wanted: Vec::new(),
            our_interest: Interest::NotInterested,
            requests: Requests::Dropped,
            sent,
        });
    }

    /// Does one random thing. Returns what the swarm notices at once, if anything.
    pub fn act(&mut self, now: Duration, geometry: &Geometry, rng: &mut StdRng) -> Option<Event> {
        self.activity = Activity::Awake;
        let Some(session) = &mut self.session else {
            let returns = rng.random_ratio(1, 10);
            return returns.then_some(Event::Incoming(self.addr));
        };
        match rng.random_range(0..24) {
            0..14 => {
                let message = session.sent.pop_front()?;
                return Some(Event::Received(session.id, message));
            }
            14..18 => {
                session.want(self.role, geometry, rng);
                return None;
            }
            _ => {}
        }
        match rng.random_range(0..100) {
            0..2 => return self.leave(),
            2..8 => {
                let time = rng.random_range(STALL_TIMEOUT / 2..STALL_TIMEOUT * 3);
                self.activity = Activity::PausedUntil(now + time);
            }
            8..16 => self.stop_for_good(),
            16..20 => match self.chokes_us_again {
                ChokesUsAgain::Never => {}
                ChokesUsAgain::Sometimes => session.choke_us(),
            },
            20..25 => session.repeat(&self.pieces, rng),
            25..28 => {
                let missing = geometry
                    .pieces()
                    .filter(|piece| !self.pieces.contains(*piece));
                if let Some(piece) = missing.choose(rng) {
                    self.pieces.insert(piece);
                    session.sent.push_back(FromPeer::Have(piece));
                }
            }
            _ => session.serve(self.role, geometry, rng),
        }
        None
    }

    /// What it sent and has not arrived yet is lost.
    fn leave(&mut self) -> Option<Event> {
        match (self.role, self.dialer) {
            (Role::HonestSeeder, Dialer::Peer) => None,
            (Role::HonestSeeder, Dialer::Swarm | Dialer::Both)
            | (Role::Unreliable | Role::Doomed, _) => {
                let session = self.session.take()?;
                Some(Event::Disconnected(session.id))
            }
        }
    }

    fn stop_for_good(&mut self) {
        let Some(session) = &self.session else {
            return;
        };
        match self.role {
            Role::HonestSeeder | Role::Unreliable => {}
            Role::Doomed => match session.requests {
                Requests::Dropped => {}
                Requests::Kept(_) => self.activity = Activity::StoppedForGood,
            },
        }
    }

    pub fn print(&self) {
        let ip = self.addr.ip();
        eprint!(
            "{ip}: {:?}, dialed by {:?}, {:?}, ",
            self.role, self.dialer, self.activity
        );
        let Some(session) = &self.session else {
            eprintln!("away");
            return;
        };
        let (sent, unsent) = (session.sent.len(), session.unsent.len());
        eprint!("{:?}, {:?}, ", session.id, session.appetite);
        eprint!("{sent} messages on the way to us, {unsent} from us, ");
        match &session.requests {
            Requests::Dropped => eprintln!("chokes us"),
            Requests::Kept(blocks) => {
                eprintln!("has to send {}", list(blocks.iter().copied().map(name)));
            }
        }
    }
}

impl Session {
    /// A message from us arrives.
    pub fn receive(&mut self, message: ToPeer) {
        match message {
            ToPeer::Interested => self.our_interest = Interest::Interested,
            ToPeer::NotInterested => self.our_interest = Interest::NotInterested,
            ToPeer::Request(block) => match &mut self.requests {
                Requests::Dropped => {}
                Requests::Kept(blocks) => blocks.push(block),
            },
            ToPeer::Cancel(block) => match &mut self.requests {
                Requests::Dropped => {}
                Requests::Kept(blocks) => blocks.retain(|other| *other != block),
            },
            // It asks for blocks at any time, and [`Customers`] knows what we may do
            ToPeer::Choke
            | ToPeer::Unchoke
            | ToPeer::Have(_)
            | ToPeer::Bitfield(_)
            | ToPeer::Block { .. }
            | ToPeer::KeepAlive => {}
        }
    }

    /// Does one random thing about what it wants from us, or stops reading.
    fn want(&mut self, role: Role, geometry: &Geometry, rng: &mut StdRng) {
        match rng.random_range(0..20) {
            0..5 => self.sent.push_back(FromPeer::Interested),
            5 => self.sent.push_back(FromPeer::NotInterested),
            6..8 => self.sent.push_back(FromPeer::KeepAlive),
            8..11 => {
                if let Some(index) = (0..self.wanted.len()).choose(rng) {
                    let range = self.wanted.swap_remove(index);
                    self.sent.push_back(FromPeer::Cancel(range));
                }
            }
            11..14 => match role {
                Role::HonestSeeder => {}
                Role::Unreliable | Role::Doomed => self.appetite = Appetite::StoppedReading,
            },
            _ => {
                for _ in 0..rng.random_range(1..=4) {
                    let range = random_range(geometry, rng);
                    self.wanted.push(range);
                    self.sent.push_back(FromPeer::Request(range));
                }
            }
        }
    }

    /// Unchokes us if we are interested, or sends one of the blocks we asked for.
    fn serve(&mut self, role: Role, geometry: &Geometry, rng: &mut StdRng) {
        match &mut self.requests {
            Requests::Dropped => match self.our_interest {
                Interest::NotInterested => {}
                Interest::Interested => {
                    self.requests = Requests::Kept(Vec::new());
                    self.sent.push_back(FromPeer::Unchoke);
                }
            },
            Requests::Kept(blocks) => {
                let Some(index) = (0..blocks.len()).choose(rng) else {
                    return;
                };
                let block = blocks.swap_remove(index);
                let bad = match role {
                    Role::HonestSeeder => 0.0,
                    Role::Unreliable | Role::Doomed => 0.1,
                };
                let data = if rng.random_bool(bad) {
                    bad_data(geometry, block)
                } else {
                    valid_data(geometry, block)
                };
                self.sent.push_back(FromPeer::Block { block, data });
            }
        }
    }

    fn choke_us(&mut self) {
        match self.requests {
            Requests::Dropped => {}
            Requests::Kept(_) => {
                self.requests = Requests::Dropped;
                self.sent.push_back(FromPeer::Choke);
            }
        }
    }

    /// Tells us once more that it has a piece, or whether it chokes us.
    fn repeat(&mut self, pieces: &PieceSet, rng: &mut StdRng) {
        let choking = match self.requests {
            Requests::Dropped => FromPeer::Choke,
            Requests::Kept(_) => FromPeer::Unchoke,
        };
        let have = pieces.iter().choose(rng).map(FromPeer::Have);
        let message = [Some(choking), have].into_iter().flatten().choose(rng);
        self.sent.extend(message);
    }
}
