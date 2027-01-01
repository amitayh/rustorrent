use super::*;

/// Checks what the swarm does against what it was told until then.
///
/// The simulated peers can't be asked instead: they may have changed their mind, and
/// the message that says so is still on the way.
pub struct Rules {
    pub geometry: Arc<Geometry>,
    pub limits: Limits,
    /// When the latest event happened
    now: Instant,
    /// A wake-up from then on is a tick
    pub next_tick: Instant,
    pub tracker_groups: Vec<TrackerGroup>,
    pub search: Search,
    /// How often the DHT was searched
    searches: u32,
    /// The sessions that have not ended
    pub suppliers: BTreeMap<SessionId, Supplier>,
    /// Those of `suppliers` that were hung up on
    pub hung_up: BTreeSet<SessionId>,
    /// The pieces on disk
    pub have: PieceSet,
    /// The pieces that are not on disk, but some block of them was requested
    started: BTreeSet<PieceIndex>,
    /// The blocks of `started` that arrived
    received: BTreeMap<BlockId, Bytes>,
    /// The requests of the peers that have stalled as of this event, and that have not
    /// been cancelled yet
    overdue: BTreeSet<(SessionId, BlockId)>,
    /// For all peers together
    budget: Budget,
    /// The peers that a limit leaves idle
    held_back: BTreeSet<SessionId>,
    pub customers: Customers,
    /// The bytes of the blocks that arrived and were asked for
    pub downloaded: u64,
    pub places: Places,
    /// Its pieces are in `started` too
    pub disk: Disk,
    pub stopping: Stopping,
    pub publishing: Publishing,
    /// What came up so far
    pub cases: Vec<Case>,
}

/// Whether the swarm has to publish the stats at this event.
#[derive(Debug, Clone, Copy)]
pub enum Publishing {
    Due,
    NotDue,
}

/// As in the config, but `storing` is in pieces. `stores` is how many of them the disk may
/// have.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub peers: usize,
    pub connections: usize,
    pub requests_per_peer: usize,
    pub end_game_requesters: usize,
    pub storing: usize,
    pub stores: usize,
    pub download_rates: Rates,
    pub tick_interval: Duration,
    pub upload_rates: Rates,
}

/// Trackers of which only one is used at a time.
pub struct TrackerGroup {
    trackers: Vec<TrackerId>,
    /// Those that have ever answered, and what each calls us
    pub answered: BTreeMap<TrackerId, Option<TrackerToken>>,
    /// Those that were tried since the last answer or wait, all in vain
    failed: BTreeSet<TrackerId>,
    pub turn: Turn,
}

/// What a [`TrackerGroup`] does next.
#[derive(Debug, Clone, Copy)]
pub enum Turn {
    /// It has to announce at once
    Announce,
    /// It waits for this tracker
    Announcing(TrackerId),
    /// It may announce from `earliest` on, and has to at a tick from `latest` on
    Wait { earliest: Instant, latest: Instant },
    /// Nothing, because the client stops
    Over,
}

/// What the swarm does next on the DHT.
#[derive(Debug, Clone, Copy)]
pub enum Search {
    /// Nothing, because the torrent is private or the client stops
    Never,
    /// It has to search at once
    Due,
    InProgress,
    /// It may search from `earliest` on, and has to at a tick from `latest` on
    Wait {
        earliest: Instant,
        latest: Instant,
    },
}

/// One session, as the swarm has to see it.
pub struct Supplier {
    has: PieceSet,
    pipeline: Pipeline,
    requested: BTreeSet<BlockId>,
    /// While anything is requested: its last delivery, or our first request if that
    /// was later
    waiting_since: Instant,
    budget: Budget,
}

/// How many bytes we may ask for. It grows at some rate, up to a second's worth. The last
/// block can be too much for it, and then it is less than nothing.
pub struct Budget {
    /// Bytes per second
    rate: f64,
    pub bytes: f64,
}

/// How many requests a peer may have at once.
#[derive(Debug, Clone, Copy)]
pub enum Pipeline {
    /// None: it chokes us
    Closed,
    /// One: it stalled, and has neither delivered nor unchoked us since
    Probe,
    /// As many as the config allows
    Full,
}

impl Rules {
    pub fn new(
        geometry: Arc<Geometry>,
        limits: Limits,
        connecting: ConnectConfig,
        uploading: UploadConfig,
        tracker_groups: Vec<Vec<TrackerId>>,
        visibility: Visibility,
        now: Instant,
    ) -> Self {
        let tracker_groups = tracker_groups.into_iter().map(TrackerGroup::new);
        Self {
            limits,
            now,
            next_tick: now + limits.tick_interval,
            tracker_groups: tracker_groups.collect(),
            search: match visibility {
                Visibility::Public => Search::Due,
                Visibility::Private => Search::Never,
            },
            searches: 0,
            suppliers: BTreeMap::new(),
            hung_up: BTreeSet::new(),
            have: geometry.no_pieces(),
            started: BTreeSet::new(),
            received: BTreeMap::new(),
            overdue: BTreeSet::new(),
            budget: Budget::new(limits.download_rates.total),
            held_back: BTreeSet::new(),
            customers: Customers::new(connecting, uploading, geometry.total_pieces(), now),
            downloaded: 0,
            places: Places::new(limits, now),
            disk: Disk::new(limits.stores),
            stopping: Stopping::new(),
            publishing: Publishing::NotDue,
            cases: Vec::new(),
            geometry,
        }
    }

    /// The swarm is about to be told of `event`.
    pub fn observe(&mut self, now: Instant, event: &Event) {
        let elapsed = now - self.now;
        self.now = now;
        self.budget.grow(elapsed);
        for supplier in self.suppliers.values_mut() {
            supplier.budget.grow(elapsed);
        }
        self.customers.grow_budgets(elapsed);
        self.customers.observe(now, event, &self.have);
        self.places.observe(now, event);
        self.publishing = Publishing::NotDue;
        match event {
            Event::Announced {
                tracker,
                interval,
                token,
                peers: _,
            } => {
                if !self.stopping.telling.remove(tracker) {
                    let is_new = self.group_of(*tracker).answered(now, *interval, token);
                    if is_new && !self.stopping.is_running() {
                        self.cases.push(Case::AnsweredAfterStop);
                    }
                }
            }
            Event::AnnounceFailed(tracker) => {
                if !self.stopping.telling.remove(tracker) {
                    self.group_of(*tracker).failed(now);
                }
            }
            Event::SearchEnded => {
                self.search = Search::Wait {
                    earliest: now + SEARCHING.first_retry.get(),
                    latest: now + SEARCHING.interval,
                };
            }
            Event::Connected(id) => {
                let supplier = Supplier {
                    has: self.geometry.no_pieces(),
                    pipeline: Pipeline::Closed,
                    requested: BTreeSet::new(),
                    waiting_since: now,
                    budget: Budget::new(self.limits.download_rates.per_peer),
                };
                self.suppliers.insert(*id, supplier);
                if !self.stopping.is_running() {
                    // While it was not ready
                    self.hung_up.insert(*id);
                    self.customers.was_hung_up(*id);
                }
            }
            Event::Disconnected(id) => {
                let supplier = self.suppliers.remove(id).unwrap();
                for block in supplier.requested {
                    self.budget.give_back(self.geometry.block_size(block));
                }
                self.hung_up.remove(id);
            }
            Event::Received(from, message) => self.observe_message(*from, message),
            Event::PieceStored(piece) => {
                self.end_storing(*piece);
                self.have.insert(*piece);
                if self.have.len() == self.geometry.total_pieces() {
                    self.publishing = Publishing::Due;
                }
            }
            Event::PieceCorrupt(piece) => {
                self.end_storing(*piece);
                self.cases.push(Case::CorruptPiece);
            }
            Event::StoreFailed(error) => self.observe_failed_store(error),
            Event::WakeUp => {
                if now >= self.next_tick && !self.stopping.is_finished() {
                    self.tick(now);
                }
            }
            Event::Started
            | Event::PeerFound(_)
            | Event::Incoming(_)
            | Event::ConnectFailed(_)
            | Event::Sent(_, _)
            | Event::BlockRead { .. }
            | Event::ReadFailed { .. } => {}
            Event::Stop => self.observe_stop(),
        }
        if !self.stopping.is_running() {
            self.end_waits();
        }
    }

    /// Whatever waits for a tick has to happen now.
    fn tick(&mut self, now: Instant) {
        self.next_tick = now + self.limits.tick_interval;
        self.publishing = Publishing::Due;
        self.customers.tick(now);
        self.places.tick();
        self.find_stalled();
        for group in &mut self.tracker_groups {
            group.end_wait(now);
        }
        match self.search {
            Search::Wait { latest, .. } if latest <= now => self.search = Search::Due,
            Search::Wait { .. } | Search::Never | Search::Due | Search::InProgress => {}
        }
    }

    /// Before the end, no tick may be late. Without a limit on a rate, only ticks are due.
    pub fn check_wakeup(&self, wakeup: Instant) {
        if self.stopping.is_finished() {
            return;
        }
        assert!(
            wakeup <= self.next_tick,
            "the next tick is {:?} late",
            wakeup - self.next_tick
        );
        let (down, up) = (self.limits.download_rates, self.limits.upload_rates);
        let rates = [down.total, down.per_peer, up.total, up.per_peer];
        if rates.iter().all(|rate| matches!(rate, MaxRate::Unlimited)) {
            assert_eq!(wakeup, self.next_tick, "woken up for no limit");
        }
    }

    /// Before the end, a wake-up leaves nothing that is due at once.
    pub fn check_woken(&self, wakeup: Instant) {
        assert!(
            self.stopping.is_finished() || wakeup > self.now,
            "it would wake up again at once"
        );
    }

    /// `published` is the last that the swarm published at this event. Its rates can be
    /// anything.
    pub fn check_published(&self, published: Option<Stats>) {
        match self.publishing {
            Publishing::Due => {
                let stats = published.expect("no stats were published");
                let expected = Stats {
                    connected_peers: self.suppliers.len(),
                    download: Traffic {
                        bytes: self.downloaded,
                        ..stats.download
                    },
                    upload: Traffic {
                        bytes: self.customers.uploaded(),
                        ..stats.upload
                    },
                    ..Stats::new(&self.geometry, &self.have)
                };
                assert_eq!(stats, expected);
            }
            Publishing::NotDue => assert_eq!(published, None),
        }
    }

    /// Only a tick makes a peer stall, however long ago its time was up.
    fn find_stalled(&mut self) {
        for (id, supplier) in &mut self.suppliers {
            if self.hung_up.contains(id) || self.customers.is_overdue(*id) {
                continue;
            }
            let waiting = self.now - supplier.waiting_since;
            if supplier.requested.is_empty() || waiting < STALL_TIMEOUT {
                continue;
            }
            supplier.pipeline = Pipeline::Probe;
            let requested = supplier.requested.iter();
            self.overdue.extend(requested.map(|block| (*id, *block)));
            self.cases.push(Case::Stall);
        }
    }

    fn observe_message(&mut self, from: SessionId, message: &FromPeer) {
        let supplier = self.suppliers.get_mut(&from).unwrap();
        match message {
            FromPeer::Choke => {
                supplier.pipeline = Pipeline::Closed;
                for block in mem::take(&mut supplier.requested) {
                    let bytes = self.geometry.block_size(block);
                    self.budget.give_back(bytes);
                    supplier.budget.give_back(bytes);
                }
            }
            FromPeer::Unchoke => match supplier.pipeline {
                Pipeline::Closed => supplier.pipeline = Pipeline::Full,
                Pipeline::Probe | Pipeline::Full => {}
            },
            FromPeer::Have(piece) => {
                supplier.has.insert(*piece);
            }
            FromPeer::Bitfield(pieces) => supplier.has = pieces.clone(),
            FromPeer::Block { block, data } => {
                if supplier.requested.remove(block) {
                    supplier.pipeline = Pipeline::Full;
                    supplier.waiting_since = self.now;
                    self.downloaded += data.len() as u64;
                    self.received.insert(*block, data.clone());
                    self.forget_copies(*block);
                    self.find_complete(block.piece());
                } else {
                    let bytes = self.geometry.block_size(*block);
                    self.budget.take(bytes);
                    supplier.budget.take(bytes);
                    self.cases.push(Case::LateBlock);
                }
            }
            FromPeer::Interested | FromPeer::NotInterested => {}
            FromPeer::Request(_) | FromPeer::Cancel(_) | FromPeer::KeepAlive => {}
        }
    }

    /// Another block of `piece` has arrived.
    fn find_complete(&mut self, piece: PieceIndex) {
        let mut blocks = self.geometry.blocks(piece);
        if !blocks.all(|block| self.received.contains_key(&block)) {
            return;
        }
        self.disk.completed(piece);
        let mut others = self.geometry.pieces();
        let waits =
            others.any(|other| !self.have.contains(other) && !self.started.contains(&other));
        if self.disk.len() == self.limits.storing && waits {
            self.cases.push(Case::StoringLimit);
        }
    }

    /// Nobody tells the peers that were hung up on that we no longer wait for `block`.
    fn forget_copies(&mut self, block: BlockId) {
        let bytes = self.geometry.block_size(block);
        for id in &self.hung_up {
            let supplier = self.suppliers.get_mut(id).unwrap();
            if supplier.requested.remove(&block) {
                self.budget.give_back(bytes);
                supplier.budget.give_back(bytes);
            }
        }
    }

    fn end_storing(&mut self, piece: PieceIndex) {
        self.disk.answered(piece);
        self.started.remove(&piece);
        self.received.retain(|block, _| block.piece() != piece);
    }

    pub fn has_trackers(&self) -> bool {
        !self.tracker_groups.is_empty()
    }

    /// The trackers that have not answered the last announce yet
    pub fn announcing(&self) -> impl Iterator<Item = TrackerId> {
        self.tracker_groups
            .iter()
            .filter_map(|group| match group.turn {
                Turn::Announcing(tracker) => Some(tracker),
                Turn::Announce | Turn::Wait { .. } | Turn::Over => None,
            })
            .chain(self.stopping.telling.iter().copied())
    }

    pub fn group_of(&mut self, tracker: TrackerId) -> &mut TrackerGroup {
        let mut groups = self.tracker_groups.iter_mut();
        let group = groups.find(|group| group.trackers.contains(&tracker));
        group.unwrap_or_else(|| panic!("{tracker:?} is in no group"))
    }

    pub fn check_announce(&mut self, announce: Announce) {
        if !self.stopping.is_running() {
            self.check_last_announce(announce);
            return;
        }
        assert_eq!(announce.timeout, ANNOUNCING.timeout, "{announce:?}");
        let now = self.now;
        let group = self.group_of(announce.tracker);
        let cases = group.check_announce(now, announce);
        self.cases.extend(cases);
    }

    pub fn is_searching(&self) -> bool {
        match self.search {
            Search::InProgress => true,
            Search::Never | Search::Due | Search::Wait { .. } => false,
        }
    }

    pub fn check_search(&mut self) {
        match self.search {
            Search::Never => panic!("searched for a private torrent"),
            Search::Due => {}
            Search::InProgress => panic!("searched twice at once"),
            Search::Wait { earliest, .. } => {
                let now = self.now;
                assert!(earliest <= now, "searched {:?} early", earliest - now);
            }
        }
        if self.searches > 0 {
            self.cases.push(Case::SearchAgain);
        }
        self.searches += 1;
        self.search = Search::InProgress;
    }

    pub fn check_message(&mut self, to: SessionId, message: &ToPeer) {
        assert!(self.suppliers.contains_key(&to), "{to:?} has ended");
        self.customers.check_message(self.now, to, message);
        match message {
            ToPeer::Request(block) => self.check_request(to, *block),
            ToPeer::Cancel(block) => self.check_cancel(to, *block),
            ToPeer::Choke
            | ToPeer::Unchoke
            | ToPeer::Interested
            | ToPeer::NotInterested
            | ToPeer::Have(_)
            | ToPeer::Bitfield(_)
            | ToPeer::Block { .. }
            | ToPeer::KeepAlive => {}
        }
    }

    fn check_request(&mut self, to: SessionId, block: BlockId) {
        let piece = block.piece();
        let request = format!("requested {} from {to:?}", name(block));
        assert!(!self.have.contains(piece), "{request}: it is on disk");
        assert!(!self.received.contains_key(&block), "{request}: we have it");

        let requesters = self.requesters(block).count();
        if requesters > 0 {
            if let Some(other) = self.unrequested(self.geometry.pieces()).next() {
                panic!(
                    "{request}: a copy, but nobody was asked for {}",
                    name(other)
                );
            }
            let max_requesters = self.limits.end_game_requesters;
            assert!(requesters < max_requesters, "{request}: too many copies");
            self.cases.push(Case::Copy);
        }
        if self.started.insert(piece) {
            let storing = self.disk.len();
            assert!(storing < self.limits.storing, "{request}: the disk is busy");
        }

        let supplier = self.suppliers.get_mut(&to).unwrap();
        assert!(
            supplier.has.contains(piece),
            "{request}: it has no such piece"
        );
        if supplier.requested.is_empty() {
            supplier.waiting_since = self.now;
        }
        assert!(supplier.requested.insert(block), "{request}: twice");
        let max_requests = supplier.pipeline.max_requests(self.limits);
        let requests = supplier.requested.len();
        assert!(requests <= max_requests, "{request}: {requests} at once");

        for (budget, whose) in [
            (&mut self.budget, "of all peers"),
            (&mut supplier.budget, "of this one"),
        ] {
            assert!(
                budget.bytes > -ROUNDING,
                "{request}: above the limit {whose}"
            );
            budget.take(self.geometry.block_size(block));
        }
    }

    fn check_cancel(&mut self, to: SessionId, block: BlockId) {
        let supplier = self.suppliers.get_mut(&to).unwrap();
        let cancel = format!("cancelled {} at {to:?}", name(block));
        assert!(supplier.requested.remove(&block), "{cancel}: not asked");
        let bytes = self.geometry.block_size(block);
        self.budget.give_back(bytes);
        supplier.budget.give_back(bytes);
        if self.received.contains_key(&block) {
            self.cases.push(Case::CancelledCopy);
        } else {
            let overdue = self.overdue.remove(&(to, block));
            assert!(overdue, "{cancel}: it has not stalled");
        }
    }

    pub fn check_store(&mut self, piece: PieceIndex, data: &PieceData) {
        let blocks = self.geometry.blocks(piece);
        let received = blocks.map(|block| self.received.get(&block));
        let same = data.blocks().map(Some).eq(received);
        assert!(same, "stored other data for piece {piece} than arrived");
        self.disk.check_store(piece);
    }

    pub fn check_hang_up(&mut self, id: SessionId) {
        if self.check_last_hang_up(id) {
            if self.suppliers.contains_key(&id) {
                self.hung_up.insert(id);
                self.customers.was_hung_up(id);
            }
            return;
        }
        assert!(self.stopping.is_running(), "hung up on {id:?} again");
        self.hung_up.insert(id);
        if let Some(case) = self.customers.check_hang_up(id) {
            self.cases.push(case);
            return;
        }
        let supplier = &self.suppliers[&id];
        assert!(
            self.has_all(&self.have),
            "hung up on {id:?}: we miss a piece"
        );
        assert!(
            self.has_all(&supplier.has),
            "hung up on {id:?}: it misses a piece"
        );
        self.cases.push(Case::HangUp);
    }

    fn has_all(&self, pieces: &PieceSet) -> bool {
        pieces.len() == self.geometry.total_pieces()
    }

    /// The swarm has done everything it wants to do about an event.
    pub fn check_nothing_is_forgotten(&mut self) {
        if self.has_all(&self.have) {
            for (id, supplier) in &self.suppliers {
                if supplier.has == self.have {
                    self.places.forget(*id);
                }
            }
        }
        self.places.check_nothing_is_forgotten();
        self.disk.check_nothing_is_forgotten();
        self.check_stop_goes_on();
        for group in &self.tracker_groups {
            match group.turn {
                Turn::Announce => panic!("no announce to any of {:?}", group.trackers),
                Turn::Announcing(_) | Turn::Wait { .. } | Turn::Over => {}
            }
        }
        match self.search {
            Search::Due => panic!("no search of the DHT"),
            Search::Never | Search::InProgress | Search::Wait { .. } => {}
        }
        if let Some((id, block)) = self.overdue.first() {
            panic!("{id:?} has stalled, but still has to send {}", name(*block));
        }
        let mut held_back = BTreeSet::new();
        for (id, supplier) in &self.suppliers {
            if self.hung_up.contains(id) {
                continue;
            }
            let both_have_all = self.has_all(&self.have) && self.has_all(&supplier.has);
            assert!(!both_have_all, "{id:?} stays, but has all too");
            let mut requested = supplier.requested.iter();
            let received = requested.find(|block| self.received.contains_key(block));
            if let Some(block) = received {
                panic!("{} arrived, but was not cancelled at {id:?}", name(*block));
            }
            // None while it chokes us
            if supplier.requested.len() >= supplier.pipeline.max_requests(self.limits) {
                continue;
            }
            let new = self.new_block_for(supplier).map(|block| ("send", block));
            let copy = || self.copy_for(supplier).map(|block| ("copy", block));
            let Some((what, block)) = new.or_else(copy) else {
                continue;
            };
            let has_room = self.budget.bytes.min(supplier.budget.bytes) > ROUNDING;
            assert!(
                !has_room,
                "{id:?} is idle, but could {what} {}",
                name(block)
            );
            held_back.insert(*id);
        }
        let newly = held_back.difference(&self.held_back).count();
        self.cases.extend(iter::repeat_n(Case::RateLimit, newly));
        self.held_back = held_back;
    }

    /// A block that nobody was asked for and `supplier` can be.
    fn new_block_for(&self, supplier: &Supplier) -> Option<BlockId> {
        let disk_is_busy = self.disk.len() >= self.limits.storing;
        self.unrequested(supplier.has.iter())
            // Then only the pieces that are started can go on
            .find(|block| !disk_is_busy || self.started.contains(&block.piece()))
    }

    /// A block that others were asked for and `supplier` can be too. Only in end game,
    /// which is when there is no block that nobody was asked for.
    fn copy_for(&self, supplier: &Supplier) -> Option<BlockId> {
        if self.unrequested(self.geometry.pieces()).next().is_some() {
            return None;
        }
        let requested = self.suppliers.values().flat_map(|other| &other.requested);
        requested
            .copied()
            .filter(|block| supplier.has.contains(block.piece()))
            .filter(|block| !supplier.requested.contains(block))
            .find(|block| self.requesters(*block).count() < self.limits.end_game_requesters)
    }

    /// The blocks of `pieces` that we need and nobody was asked for.
    fn unrequested(
        &self,
        pieces: impl Iterator<Item = PieceIndex>,
    ) -> impl Iterator<Item = BlockId> {
        pieces
            .filter(|piece| !self.have.contains(*piece))
            .flat_map(|piece| self.geometry.blocks(piece))
            .filter(|block| !self.received.contains_key(block))
            .filter(|block| self.requesters(*block).next().is_none())
    }

    /// Who was asked for `block` and may still send it.
    fn requesters(&self, block: BlockId) -> impl Iterator<Item = SessionId> {
        self.suppliers
            .iter()
            .filter(move |(_, supplier)| supplier.requested.contains(&block))
            .map(|(id, _)| *id)
    }

    pub fn print(&self) {
        eprintln!(
            "{} of {} pieces on disk",
            self.have.len(),
            self.geometry.total_pieces(),
        );
        eprintln!("room for {:.0} bytes", self.budget.bytes);
        for group in &self.tracker_groups {
            group.print(self.now);
        }
        match self.search {
            Search::Never => eprintln!("never searches the DHT"),
            Search::Due => eprintln!("has to search the DHT"),
            Search::InProgress => eprintln!("searches the DHT"),
            Search::Wait { earliest, latest } => {
                let (earliest, latest) = (earliest - self.now, latest - self.now);
                eprintln!("searches the DHT in {earliest:?} to {latest:?}");
            }
        }
        self.disk.print();
        self.stopping.print();
        let unrequested = self.unrequested(self.geometry.pieces());
        eprintln!(
            "received: {}",
            list(self.received.keys().copied().map(name))
        );
        eprintln!("not requested: {}", list(unrequested.map(name)));
        for (id, supplier) in &self.suppliers {
            eprint!("{id:?}: pipeline {:?}, ", supplier.pipeline);
            eprint!("room for {:.0} bytes, ", supplier.budget.bytes);
            if supplier.requested.is_empty() {
                eprintln!("asked for nothing");
            } else {
                let waiting = self.now - supplier.waiting_since;
                let requested = list(supplier.requested.iter().copied().map(name));
                eprintln!("waiting {waiting:?} for {requested}");
            }
        }
        self.customers.print();
        self.places.print();
    }
}

impl TrackerGroup {
    fn new(trackers: Vec<TrackerId>) -> Self {
        Self {
            trackers,
            answered: BTreeMap::new(),
            failed: BTreeSet::new(),
            turn: Turn::Announce,
        }
    }

    /// The announce in progress got an answer. Returns whether it was the first one of its
    /// tracker.
    fn answered(&mut self, now: Instant, interval: Duration, token: &Option<TrackerToken>) -> bool {
        let Turn::Announcing(tracker) = self.turn else {
            panic!("nobody announced");
        };
        let old = self.answered.remove(&tracker);
        let is_new = old.is_none();
        let token = token.clone().or(old.flatten());
        self.answered.insert(tracker, token);
        self.failed.clear();
        let end = now + interval.clamp(ANNOUNCING.first_retry.get(), ANNOUNCING.max_interval);
        self.turn = Turn::Wait {
            earliest: end,
            latest: end,
        };
        is_new
    }

    /// The announce in progress failed.
    fn failed(&mut self, now: Instant) {
        let Turn::Announcing(tracker) = self.turn else {
            panic!("nobody announced");
        };
        self.failed.insert(tracker);
        self.turn = if self.failed.len() < self.trackers.len() {
            Turn::Announce
        } else {
            self.failed.clear();
            Turn::Wait {
                earliest: now + ANNOUNCING.first_retry.get(),
                latest: now + ANNOUNCING.max_retry,
            }
        };
    }

    /// At a tick, a wait that is over has to end.
    fn end_wait(&mut self, now: Instant) {
        match self.turn {
            Turn::Wait { latest, .. } if latest <= now => self.turn = Turn::Announce,
            Turn::Wait { .. } | Turn::Announce | Turn::Announcing(_) | Turn::Over => {}
        }
    }

    /// Returns the cases that this is one of.
    fn check_announce(&mut self, now: Instant, announce: Announce) -> Vec<Case> {
        let Announce {
            tracker,
            event,
            token,
            progress: _,
            timeout: _,
        } = announce;
        let announce = format!("announced to {tracker:?}");
        match self.turn {
            Turn::Announce => {}
            Turn::Announcing(other) => panic!("{announce}: {other:?} has not answered yet"),
            Turn::Wait { earliest, .. } => {
                assert!(earliest <= now, "{announce}: {:?} early", earliest - now);
            }
            Turn::Over => panic!("{announce}: the client stops"),
        }
        assert!(!self.failed.contains(&tracker), "{announce}: it failed");
        self.turn = Turn::Announcing(tracker);

        let mut cases = Vec::new();
        if !self.failed.is_empty() {
            cases.push(Case::NextTracker);
        }
        if let Some(expected) = self.answered.get(&tracker) {
            assert_eq!(event, None, "{announce}: it knows us");
            assert_eq!(token, *expected, "{announce}");
            cases.push(Case::AnnounceAgain);
        } else {
            let started = Some(AnnounceEvent::Started);
            assert_eq!(event, started, "{announce}: it doesn't know us");
            assert_eq!(token, None, "{announce}: it doesn't know us");
        }
        cases
    }

    fn print(&self, now: Instant) {
        eprint!("{:?}: ", self.trackers);
        match self.turn {
            Turn::Announce => eprintln!("has to announce"),
            Turn::Announcing(tracker) => eprintln!("waits for {tracker:?}"),
            Turn::Over => eprintln!("announces no more"),
            Turn::Wait { earliest, latest } => {
                let (earliest, latest) = (earliest - now, latest - now);
                eprintln!("announces in {earliest:?} to {latest:?}");
            }
        }
    }
}

impl Budget {
    pub fn new(rate: MaxRate) -> Self {
        let rate = match rate {
            // More than any download takes
            MaxRate::Unlimited => 1e12,
            MaxRate::AtMost(cap) => cap.rate().bytes_per_second(),
        };
        Self { rate, bytes: rate }
    }

    pub fn grow(&mut self, time: Duration) {
        self.bytes = (self.bytes + self.rate * time.as_secs_f64()).min(self.rate);
    }

    pub fn take(&mut self, bytes: usize) {
        self.bytes -= bytes as f64;
    }

    fn give_back(&mut self, bytes: usize) {
        self.bytes = (self.bytes + bytes as f64).min(self.rate);
    }
}

impl Pipeline {
    fn max_requests(self, limits: Limits) -> usize {
        match self {
            Self::Closed => 0,
            Self::Probe => 1,
            Self::Full => limits.requests_per_peer,
        }
    }
}
