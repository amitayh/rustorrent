//! What the swarm may do and has to do for the peers that ask us for blocks, and about
//! the connections on which nothing moves.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::iter;
use std::time::Duration;

use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::{Budget, Case, ROUNDING, list};
use crate::geometry::{ByteRange, PieceSet};
use crate::swarm::config::{ConnectConfig, UploadConfig};
use crate::swarm::event::{Event, FromPeer, SessionId, ToPeer};
use crate::swarm::peer::{Link, Service};

/// What the disk has at `range`
pub fn contents(range: ByteRange) -> Bytes {
    let number = usize::from(range.piece()) + range.offset() as usize + range.length();
    vec![number as u8; range.length()].into()
}

/// The sessions that have not ended, as the swarm has to see them.
pub struct Customers {
    connecting: ConnectConfig,
    uploading: UploadConfig,
    /// How many messages may wait in a session
    max_unsent: usize,
    customers: BTreeMap<SessionId, Customer>,
    /// For all of them together
    budget: Budget,
    reads: u64,
    uploaded: u64,
    last_tick: Instant,
    /// Those for whom a limit holds a block back
    held_back: BTreeSet<SessionId>,
    /// What came up so far
    pub cases: Vec<Case>,
}

struct Customer {
    link: Link,
    service: Service,
    /// What it asked for and the session doesn't have yet, in that order
    wanted: Vec<Wanted>,
    /// How many reads go on for blocks that it no longer wants
    unwanted_reads: usize,
    budget: Budget,
    /// The number of its latest read
    last_read: u64,
    /// The messages that the session has not sent. A block is its range.
    unsent: VecDeque<Option<ByteRange>>,
    /// When it last sent one, or got one while it had none, or started
    moved_at: Instant,
    heard_at: Instant,
    /// What this tick has to do about it
    due: Option<Due>,
}

struct Wanted {
    range: ByteRange,
    progress: Progress,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Waiting,
    Reading,
    Read,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Due {
    KeepAlive,
    HangUp(Case),
}

impl Customers {
    pub fn new(
        connecting: ConnectConfig,
        uploading: UploadConfig,
        total_pieces: usize,
        now: Instant,
    ) -> Self {
        let max_unsent = connecting.max_unsent_messages.get();
        Self {
            max_unsent: max_unsent.saturating_add(total_pieces),
            customers: BTreeMap::new(),
            budget: Budget::new(uploading.rates.total),
            reads: 0,
            uploaded: 0,
            last_tick: now,
            held_back: BTreeSet::new(),
            cases: Vec::new(),
            connecting,
            uploading,
        }
    }

    pub fn grow_budgets(&mut self, elapsed: Duration) {
        self.budget.grow(elapsed);
        for customer in self.customers.values_mut() {
            customer.budget.grow(elapsed);
        }
    }

    /// The swarm is about to be told of `event`. `have` are the pieces on disk.
    pub fn observe(&mut self, now: Instant, event: &Event, have: &PieceSet) {
        match event {
            Event::Connected(id) => {
                let budget = Budget::new(self.uploading.rates.per_peer);
                self.customers.insert(*id, Customer::new(now, budget));
            }
            Event::Disconnected(id) => {
                self.customers.remove(id);
            }
            Event::Received(from, message) => {
                let customer = self.customers.get_mut(from).unwrap();
                customer.heard_at = now;
                match message {
                    FromPeer::Request(range) => {
                        let max_requests = self.uploading.max_requests.get();
                        if have.contains(range.piece()) {
                            customer.ask(*range, max_requests);
                        }
                    }
                    FromPeer::Cancel(range) => {
                        let cases = customer.drop_wanted(|wanted| wanted.range == *range);
                        self.cases.extend(cases);
                    }
                    FromPeer::Choke
                    | FromPeer::Unchoke
                    | FromPeer::Interested
                    | FromPeer::NotInterested
                    | FromPeer::Have(_)
                    | FromPeer::Bitfield(_)
                    | FromPeer::Block { .. }
                    | FromPeer::KeepAlive => {}
                }
            }
            Event::Sent(id, messages) => {
                let customer = self.customers.get_mut(id).unwrap();
                customer.moved_at = now;
                let blocks = customer.unsent.drain(..messages).flatten();
                self.uploaded += blocks.map(|range| range.length() as u64).sum::<u64>();
            }
            Event::BlockRead { to, range, data: _ } => {
                // The session may have ended
                if let Some(customer) = self.customers.get_mut(to) {
                    self.cases.extend(customer.was_read(*range));
                }
            }
            Event::ReadFailed { to, range, .. } => {
                if let Some(customer) = self.customers.get_mut(to) {
                    self.cases.extend(customer.read_failed(*range));
                }
            }
            Event::Started
            | Event::Announced { .. }
            | Event::AnnounceFailed(_)
            | Event::SearchEnded
            | Event::PeerFound(_)
            | Event::Incoming(_)
            | Event::ConnectFailed(_)
            | Event::PieceStored(_)
            | Event::PieceCorrupt(_)
            | Event::StoreFailed(_)
            | Event::WakeUp
            | Event::Stop => {}
        }
    }

    pub fn tick(&mut self, now: Instant) {
        for customer in self.customers.values_mut() {
            customer.due = customer.due_at_tick(now, self.last_tick, &self.connecting);
        }
        self.last_tick = now;
    }

    /// Bytes of the blocks that the sessions have sent
    pub fn uploaded(&self) -> u64 {
        self.uploaded
    }

    /// Whether the swarm has to hang up on `id` at this tick
    pub fn is_overdue(&self, id: SessionId) -> bool {
        matches!(self.customers[&id].due, Some(Due::HangUp(_)))
    }

    pub fn check_read(&mut self, id: SessionId, range: ByteRange) {
        let read = format!("read {} for {id:?}", name(range));
        let reads_ahead = self.uploading.reads_ahead.get();
        let last_read = self.customers[&id].last_read;
        for (other, customer) in &self.customers {
            let could_go = customer.waits_for_read(reads_ahead)
                && self.budget.bytes.min(customer.budget.bytes) > ROUNDING;
            assert!(
                !could_go || customer.last_read >= last_read,
                "{read}: it is the turn of {other:?}"
            );
        }

        let customer = self.customers.get_mut(&id).unwrap();
        assert_eq!(customer.link, Link::Open, "{read}: we hung up");
        assert_eq!(customer.service, Service::WeServe, "{read}: we choke it");
        assert!(customer.ahead() < reads_ahead, "{read}: too many reads");
        let mut wanted = customer.wanted.iter_mut();
        let next = wanted.find(|wanted| wanted.progress == Progress::Waiting);
        let next = next.unwrap_or_else(|| panic!("{read}: it doesn't want any"));
        assert_eq!(next.range, range, "{read}: not in the order asked");
        next.progress = Progress::Reading;
        self.reads += 1;
        customer.last_read = self.reads;
        for (budget, whose) in [
            (&mut self.budget, "of all peers"),
            (&mut customer.budget, "of this one"),
        ] {
            assert!(budget.bytes > -ROUNDING, "{read}: above the limit {whose}");
            budget.take(range.length());
        }
    }

    pub fn check_message(&mut self, now: Instant, to: SessionId, message: &ToPeer) {
        let customer = self.customers.get_mut(&to).unwrap();
        assert_eq!(customer.link, Link::Open, "{message:?} after a hang-up");
        let mut block = None;
        match message {
            ToPeer::Choke => {
                assert_eq!(customer.service, Service::WeServe, "choked {to:?} twice");
                customer.service = Service::WeChoke;
                self.cases.extend(customer.drop_wanted(|_| true));
            }
            ToPeer::Unchoke => {
                assert_eq!(customer.service, Service::WeChoke, "unchoked {to:?} twice");
                customer.service = Service::WeServe;
            }
            ToPeer::Block { range, data } => {
                let sent = format!("sent {} to {to:?}", name(*range));
                assert!(!customer.wanted.is_empty(), "{sent}: it wants nothing");
                let next = customer.wanted.remove(0);
                assert_eq!(next.range, *range, "{sent}: not in the order asked");
                assert_eq!(next.progress, Progress::Read, "{sent}: it is not read");
                assert_eq!(*data, contents(*range), "{sent}: other data");
                block = Some(*range);
            }
            ToPeer::KeepAlive => {
                assert_eq!(customer.due, Some(Due::KeepAlive), "kept {to:?} alive");
                customer.due = None;
            }
            ToPeer::Interested
            | ToPeer::NotInterested
            | ToPeer::Have(_)
            | ToPeer::Bitfield(_)
            | ToPeer::Request(_)
            | ToPeer::Cancel(_) => {}
        }
        if customer.unsent.is_empty() {
            customer.moved_at = now;
        }
        customer.unsent.push_back(block);
    }

    /// The swarm hangs up, for whatever reason.
    pub fn was_hung_up(&mut self, id: SessionId) {
        let customer = self.customers.get_mut(&id).unwrap();
        assert_eq!(customer.link, Link::Open, "hung up on {id:?} twice");
        customer.link = Link::HungUp;
        customer.service = Service::WeChoke;
        self.cases.extend(customer.drop_wanted(|_| true));
    }

    /// Returns why the swarm had to hang up. `None` if it didn't, as far as it is up to the
    /// connection.
    pub fn check_hang_up(&mut self, id: SessionId) -> Option<Case> {
        self.was_hung_up(id);
        let customer = self.customers.get_mut(&id).unwrap();
        match customer.due.take() {
            Some(Due::HangUp(case)) => Some(case),
            Some(Due::KeepAlive) | None => {
                (customer.unsent.len() > self.max_unsent).then_some(Case::TooMuchUnsent)
            }
        }
    }

    /// The swarm has done everything it wants to do about an event, and says that it
    /// `uploaded` so many bytes.
    pub fn check_nothing_is_forgotten(&mut self, uploaded: u64) {
        assert_eq!(uploaded, self.uploaded, "wrong number of bytes uploaded");
        let mut held_back = BTreeSet::new();
        for (id, customer) in &self.customers {
            match customer.link {
                Link::Open => {}
                Link::HungUp => continue,
            }
            assert_eq!(customer.due, None, "nothing was done about {id:?}");
            let unsent = customer.unsent.len();
            assert!(unsent <= self.max_unsent, "{unsent} messages for {id:?}");
            if let Some(next) = customer.wanted.first() {
                let block = name(next.range);
                assert_ne!(next.progress, Progress::Read, "{block} could go to {id:?}");
            }
            if customer.waits_for_read(self.uploading.reads_ahead.get()) {
                let room = self.budget.bytes.min(customer.budget.bytes);
                assert!(room <= ROUNDING, "a block for {id:?} could be read");
                held_back.insert(*id);
            }
        }
        let newly = held_back.difference(&self.held_back).count();
        self.cases.extend(iter::repeat_n(Case::UploadLimit, newly));
        self.held_back = held_back;
    }

    pub fn print(&self) {
        eprintln!("{:?}", self.connecting);
        eprintln!("room to upload {:.0} bytes", self.budget.bytes);
        for (id, customer) in &self.customers {
            let wanted = customer.wanted.iter();
            eprintln!(
                "{id:?}: {:?}, {:?}, room to upload {:.0} bytes, {} unsent, {} unwanted reads, wants {}",
                customer.link,
                customer.service,
                customer.budget.bytes,
                customer.unsent.len(),
                customer.unwanted_reads,
                list(wanted.map(|wanted| format!(
                    "{} ({:?})",
                    name(wanted.range),
                    wanted.progress
                ))),
            );
        }
    }
}

impl Customer {
    fn new(now: Instant, budget: Budget) -> Self {
        Self {
            link: Link::Open,
            service: Service::WeChoke,
            wanted: Vec::new(),
            unwanted_reads: 0,
            budget,
            last_read: 0,
            unsent: VecDeque::new(),
            moved_at: now,
            heard_at: now,
            due: None,
        }
    }

    fn ask(&mut self, range: ByteRange, max_requests: usize) {
        let mut on_the_way = self.wanted.iter().map(|wanted| wanted.range);
        let repeated = on_the_way.any(|other| other == range) || self.unsent.contains(&Some(range));
        let waiting = self.count(Progress::Waiting);
        if self.service == Service::WeServe && !repeated && waiting < max_requests {
            self.wanted.push(Wanted {
                range,
                progress: Progress::Waiting,
            });
        }
    }

    /// The peer no longer wants some of the blocks. The disk goes on with those that it
    /// reads.
    fn drop_wanted(&mut self, dropped: impl Fn(&Wanted) -> bool) -> Vec<Case> {
        let mut cases = Vec::new();
        for wanted in self.wanted.extract_if(.., |wanted| dropped(wanted)) {
            if wanted.progress == Progress::Reading {
                self.unwanted_reads += 1;
                cases.push(Case::CancelledRead);
            }
        }
        cases
    }

    /// Where the block is that the disk reads, if the peer still wants it
    fn reading(&self, range: ByteRange) -> Option<usize> {
        let mut wanted = self.wanted.iter();
        wanted.position(|wanted| wanted.range == range && wanted.progress == Progress::Reading)
    }

    fn was_read(&mut self, range: ByteRange) -> Option<Case> {
        let Some(index) = self.reading(range) else {
            self.unwanted_reads -= 1;
            return None;
        };
        self.wanted[index].progress = Progress::Read;
        (index > 0).then_some(Case::ReadsOutOfOrder)
    }

    fn read_failed(&mut self, range: ByteRange) -> Option<Case> {
        let Some(index) = self.reading(range) else {
            self.unwanted_reads -= 1;
            return None;
        };
        self.wanted.remove(index);
        Some(Case::FailedRead)
    }

    fn count(&self, progress: Progress) -> usize {
        let wanted = self.wanted.iter();
        wanted.filter(|wanted| wanted.progress == progress).count()
    }

    /// How many blocks are between the start of their read and the end of their upload
    fn ahead(&self) -> usize {
        let wanted = self.count(Progress::Reading) + self.count(Progress::Read);
        wanted + self.unwanted_reads + self.unsent.iter().flatten().count()
    }

    /// Whether only a limit can hold its next block back
    fn waits_for_read(&self, reads_ahead: usize) -> bool {
        self.count(Progress::Waiting) > 0 && self.ahead() < reads_ahead
    }

    /// The timeouts go by the tick before this one: if the whole process was paused, no
    /// session had a chance to run since then.
    fn due_at_tick(
        &self,
        now: Instant,
        last_tick: Instant,
        connecting: &ConnectConfig,
    ) -> Option<Due> {
        match self.link {
            Link::Open => {}
            Link::HungUp => return None,
        }
        let is_over = |since: Instant| last_tick - since >= connecting.idle_timeout;
        if is_over(self.heard_at) {
            Some(Due::HangUp(Case::Silent))
        } else if !self.unsent.is_empty() {
            is_over(self.moved_at).then_some(Due::HangUp(Case::NotReading))
        } else {
            let quiet = now - self.moved_at;
            (quiet >= connecting.keep_alive_interval).then_some(Due::KeepAlive)
        }
    }
}

/// Such as `3.0+100` for the first 100 bytes of piece 3.
fn name(range: ByteRange) -> String {
    format!("{}.{}+{}", range.piece(), range.offset(), range.length())
}
