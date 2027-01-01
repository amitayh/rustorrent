mod stopping;
mod timeouts;
mod uploads;

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::{NonZeroU32, NonZeroUsize};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::config::{AnnounceConfig, ConnectConfig, DownloadConfig, SwarmConfig, UploadConfig};
use super::event::{
    Announce, AnnounceEvent, Command, Event, FromPeer, Progress, SessionId, ToPeer, TrackerId,
    TrackerIds,
};
use super::piece_states::tests::{At, data};
use super::stats::{Phase, Stats, Traffic};
use super::{PeerSources, Swarm};
use crate::core::{MaxRate, NonZeroDuration, Rates, TransferRate};
use crate::fixtures::{at_most, non_zero_duration};
use crate::geometry::tests::{geometry, pieces_at};
use crate::geometry::{BLOCK_SIZE, BlockId, ByteRange, Geometry, PieceIndex, PieceSet};
use crate::message::WireRange;
use crate::metainfo::Visibility;
use crate::piece_data::PieceData;

/// The address of every peer, in tests where it doesn't matter
const ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 6881);
const OTHER_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 6881);

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_mins(1);

/// The shortest time there is
const NANOSECOND: Duration = Duration::from_nanos(1);

/// How long a dial or an accept may take
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a tracker may take to answer
const ANNOUNCE_TIMEOUT: Duration = Duration::from_secs(15);

const ONE_BLOCK_LEFT: Progress = Progress {
    uploaded: 0,
    downloaded: 0,
    left: BLOCK_SIZE as u64,
};

/// Plays the rest of the client to a [`Swarm`]: tells it what happens, and
/// returns every command it answers with.
struct Client {
    geometry: Arc<Geometry>,
    swarm: Swarm,
    /// The latest dial to each address
    dials: HashMap<SocketAddr, SessionId>,
    /// How many messages each session has and has not reported as sent
    unsent: BTreeMap<SessionId, usize>,
    /// The stats of every [`Command::Publish`], which no method returns
    published: Vec<Stats>,
    now: Instant,
}

/// Hangs up on nobody for being silent or not reading, and sends no keep-alives. Most
/// tests don't say what else the peers and their sessions do. Every complete piece goes
/// to the disk at once, however many cores there are.
fn patient() -> SwarmConfig {
    SwarmConfig {
        downloading: DownloadConfig {
            max_concurrent_stores: NonZeroUsize::MAX,
            ..DownloadConfig::default()
        },
        connecting: ConnectConfig {
            idle_timeout: Duration::MAX,
            keep_alive_interval: Duration::MAX,
            ..ConnectConfig::default()
        },
        ..SwarmConfig::default()
    }
}

/// [`patient`], and every wake-up is a tick and a choking round
fn choking_at_every_tick() -> SwarmConfig {
    SwarmConfig {
        tick_interval: non_zero_duration(NANOSECOND),
        uploading: UploadConfig {
            choking_interval: Duration::ZERO,
            ..patient().uploading
        },
        ..patient()
    }
}

impl Client {
    /// For a torrent of `pieces` pieces with `blocks` blocks each
    fn new(torrent: (usize, usize), have: &[usize], config: SwarmConfig) -> Self {
        Self::with_geometry(full_blocks(torrent), have, config)
    }

    fn with_geometry(geometry: Geometry, have: &[usize], config: SwarmConfig) -> Self {
        let nowhere = PeerSources {
            tracker_groups: Vec::new(),
            visibility: Visibility::Private,
        };
        Self::with_sources(geometry, have, config, nowhere)
    }

    fn with_sources(
        geometry: Geometry,
        have: &[usize],
        config: SwarmConfig,
        sources: PeerSources,
    ) -> Self {
        let geometry = Arc::new(geometry);
        let now = Instant::now();
        Self {
            swarm: Swarm::new(
                Arc::clone(&geometry),
                config,
                pieces_at(&geometry, have),
                sources,
                StdRng::seed_from_u64(0),
                now,
            ),
            geometry,
            dials: HashMap::new(),
            unsent: BTreeMap::new(),
            published: Vec::new(),
            now,
        }
    }

    /// Has no pieces yet, and asks a peer for as many blocks as it can
    fn with_default_config(torrent: (usize, usize)) -> Self {
        Self::new(torrent, &[], patient())
    }

    /// Has no pieces yet, and asks a peer for at most `requests` blocks at a time
    fn with_requests_per_peer(requests: usize, torrent: (usize, usize)) -> Self {
        let config = SwarmConfig {
            downloading: DownloadConfig {
                requests_per_peer: non_zero(requests),
                ..patient().downloading
            },
            ..patient()
        };
        Self::new(torrent, &[], config)
    }

    /// Has no pieces yet, and downloads no faster than `rates`
    fn with_rates(rates: Rates, torrent: (usize, usize)) -> Self {
        let config = SwarmConfig {
            downloading: DownloadConfig {
                rates,
                ..patient().downloading
            },
            ..patient()
        };
        Self::new(torrent, &[], config)
    }

    /// The same, but there is no tick, so only the limits wake it up
    fn without_ticks(rates: Rates, torrent: (usize, usize)) -> Self {
        let config = SwarmConfig {
            downloading: DownloadConfig {
                rates,
                ..patient().downloading
            },
            tick_interval: NonZeroDuration::MAX,
            ..patient()
        };
        Self::new(torrent, &[], config)
    }

    /// Has no pieces yet, and has not started. The torrent is private.
    fn with_trackers(tracker_groups: Vec<Vec<TrackerId>>, torrent: (usize, usize)) -> Self {
        let sources = PeerSources {
            tracker_groups,
            visibility: Visibility::Private,
        };
        Self::with_sources(full_blocks(torrent), &[], patient(), sources)
    }

    /// Has not started. The torrent has one piece, and no trackers.
    fn with_dht(have: &[usize]) -> Self {
        let sources = PeerSources {
            tracker_groups: Vec::new(),
            visibility: Visibility::Public,
        };
        Self::with_sources(full_blocks((1, 1)), have, patient(), sources)
    }

    /// Has no pieces yet, and dials nobody while there are `max_peers` peers
    fn with_max_peers(max_peers: usize) -> Self {
        let config = SwarmConfig {
            connecting: ConnectConfig {
                max_peers: non_zero(max_peers),
                ..patient().connecting
            },
            ..patient()
        };
        Self::new((1, 1), &[], config)
    }

    /// Has the only piece, and at most `max_connections` at once
    fn with_max_connections(max_connections: NonZeroUsize) -> Self {
        let config = SwarmConfig {
            connecting: ConnectConfig {
                max_connections,
                ..patient().connecting
            },
            ..patient()
        };
        Self::new((1, 1), &[0], config)
    }

    fn handle(&mut self, event: Event) -> Vec<Command> {
        let mut commands = self.swarm.handle(self.now, event);
        commands.retain(|command| {
            let Command::Publish(stats) = command else {
                return true;
            };
            self.published.push(stats.clone());
            false
        });
        for command in &commands {
            if let Command::Send(id, _) = command {
                *self.unsent.entry(*id).or_default() += 1;
            }
            if let Command::Dial { id, addr, .. } = command {
                self.dials.insert(*addr, *id);
            }
        }
        commands
    }

    /// Time passes until the next wake-up. Fails if the swarm then wants another at once.
    fn wake_up_once(&mut self) -> Vec<Command> {
        self.now = self.swarm.next_wakeup();
        let commands = self.handle(Event::WakeUp);
        assert!(
            self.swarm.next_wakeup() > self.now,
            "it would wake up again at once"
        );
        commands
    }

    /// Time passes until a wake-up makes the swarm do something. Fails if that takes longer
    /// than 10 minutes.
    fn wake_up(&mut self) -> Vec<Command> {
        let end = self.now + 10 * MINUTE;
        loop {
            assert!(self.swarm.next_wakeup() <= end, "nothing wakes it");
            let commands = self.wake_up_once();
            if !commands.is_empty() {
                return commands;
            }
        }
    }

    fn start(&mut self) -> Vec<Command> {
        self.handle(Event::Started)
    }

    /// `tracker` asks us to wait for so many `seconds`.
    fn answer_announce(&mut self, tracker: TrackerId, seconds: u64) -> Vec<Command> {
        let interval = Duration::from_secs(seconds);
        self.announced(tracker, interval, &[])
    }

    fn announced(
        &mut self,
        tracker: TrackerId,
        interval: Duration,
        peers: &[SocketAddr],
    ) -> Vec<Command> {
        let peers = peers.to_vec();
        self.handle(Event::Announced {
            tracker,
            interval,
            token: None,
            peers,
        })
    }

    fn fail_announce(&mut self, tracker: TrackerId) -> Vec<Command> {
        self.handle(Event::AnnounceFailed(tracker))
    }

    fn end_search(&mut self) -> Vec<Command> {
        self.handle(Event::SearchEnded)
    }

    /// Fails unless nothing happens for `seconds`, and then a search starts.
    fn searches_after(&mut self, seconds: u64) {
        assert_eq!(self.wait(seconds - 1), []);
        assert_eq!(self.wait(1), [Command::SearchDht]);
    }

    fn find(&mut self, addr: SocketAddr) -> Vec<Command> {
        self.handle(Event::PeerFound(addr))
    }

    fn fail_dial(&mut self, addr: SocketAddr) -> Vec<Command> {
        self.handle(Event::ConnectFailed(self.dials[&addr]))
    }

    /// The dial to `addr` leads to a session with a peer that has `pieces`.
    fn connect_dial(&mut self, addr: SocketAddr, pieces: &[usize]) -> SessionId {
        let id = self.dials[&addr];
        self.handle(Event::Connected(id));
        self.bitfield(id, pieces);
        id
    }

    /// A peer dials us from `addr`.
    fn incoming(&mut self, addr: SocketAddr) -> Vec<Command> {
        self.handle(Event::Incoming(addr))
    }

    /// Fails unless a peer that dials us from `addr` is let in. It still has to shake
    /// hands.
    fn is_let_in(&mut self, addr: SocketAddr) -> SessionId {
        let commands = self.incoming(addr);
        let [Command::Accept { id, .. }] = commands[..] else {
            panic!("{addr} is not let in: {commands:?}");
        };
        let timeout = CONNECT_TIMEOUT;
        assert_eq!(commands, [Command::Accept { id, addr, timeout }]);
        id
    }

    /// Fails unless nothing happens for `minutes`, and then [`ADDR`] is dialed.
    fn redials_after(&mut self, minutes: u64) {
        assert_eq!(self.wait(minutes * 60 - 1), []);
        assert_eq!(self.wait(1), [self.dial(ADDR)]);
    }

    /// `seconds` pass, with a wake-up after each one. Returns the commands of all of them.
    fn wait(&mut self, seconds: u64) -> Vec<Command> {
        (0..seconds).flat_map(|_| self.wake_after(SECOND)).collect()
    }

    fn wake_after(&mut self, time: Duration) -> Vec<Command> {
        self.now += time;
        self.handle(Event::WakeUp)
    }

    fn receive(&mut self, from: SessionId, message: FromPeer) -> Vec<Command> {
        self.handle(Event::Received(from, message))
    }

    /// A peer that has `pieces` dials us and connects. Like every peer, it chokes us at
    /// first.
    fn connect(&mut self, pieces: &[usize]) -> SessionId {
        let id = self.is_let_in(ADDR);
        self.handle(Event::Connected(id));
        self.bitfield(id, pieces);
        id
    }

    fn disconnect(&mut self, id: SessionId) -> Vec<Command> {
        self.handle(Event::Disconnected(id))
    }

    fn unchoke(&mut self, from: SessionId) -> Vec<Command> {
        self.receive(from, FromPeer::Unchoke)
    }

    fn choke(&mut self, from: SessionId) -> Vec<Command> {
        self.receive(from, FromPeer::Choke)
    }

    fn interested(&mut self, from: SessionId) -> Vec<Command> {
        self.receive(from, FromPeer::Interested)
    }

    fn not_interested(&mut self, from: SessionId) -> Vec<Command> {
        self.receive(from, FromPeer::NotInterested)
    }

    fn keep_alive(&mut self, from: SessionId) -> Vec<Command> {
        self.receive(from, FromPeer::KeepAlive)
    }

    fn ask(&mut self, from: SessionId, range: WireRange) -> Vec<Command> {
        self.receive(from, FromPeer::Request(self.range(range)))
    }

    fn cancel_upload(&mut self, from: SessionId, range: WireRange) -> Vec<Command> {
        self.receive(from, FromPeer::Cancel(self.range(range)))
    }

    /// The disk has read `range`.
    fn was_read(&mut self, to: SessionId, range: WireRange) -> Vec<Command> {
        let (range, data) = (self.range(range), contents(range));
        self.handle(Event::BlockRead { to, range, data })
    }

    /// The session has sent so many `messages` more.
    fn sent(&mut self, to: SessionId, messages: usize) -> Vec<Command> {
        let unsent = self.unsent.get_mut(&to).expect("it has no messages");
        *unsent = unsent.checked_sub(messages).expect("it has fewer");
        self.handle(Event::Sent(to, messages))
    }

    /// The session has sent everything.
    fn all_sent(&mut self, to: SessionId) -> Vec<Command> {
        self.sent(to, self.unsent[&to])
    }

    /// `to` gets the first `bytes` of a piece that we have.
    fn upload(&mut self, to: SessionId, piece: u32, bytes: u32) {
        let range = WireRange::new(piece, 0, bytes);
        assert_eq!(self.ask(to, range), [self.read(to, range)]);
        assert_eq!(self.was_read(to, range), [self.block_at(to, range)]);
        self.all_sent(to);
    }

    fn have(&mut self, from: SessionId, piece: usize) -> Vec<Command> {
        self.receive(from, FromPeer::Have(self.piece(piece)))
    }

    fn bitfield(&mut self, from: SessionId, pieces: &[usize]) -> Vec<Command> {
        self.receive(from, FromPeer::Bitfield(self.pieces(pieces)))
    }

    fn deliver(&mut self, from: SessionId, at: At) -> Vec<Command> {
        let (block, data) = (self.block(at), data(at));
        self.receive(from, FromPeer::Block { block, data })
    }

    fn stored(&mut self, piece: usize) -> Vec<Command> {
        self.handle(Event::PieceStored(self.piece(piece)))
    }

    fn corrupt(&mut self, piece: usize) -> Vec<Command> {
        self.handle(Event::PieceCorrupt(self.piece(piece)))
    }

    /// The latest dial to `addr`
    fn dial(&self, addr: SocketAddr) -> Command {
        Command::Dial {
            id: self.dials[&addr],
            addr,
            timeout: CONNECT_TIMEOUT,
        }
    }

    fn piece(&self, index: usize) -> PieceIndex {
        self.geometry.piece(index).unwrap()
    }

    fn pieces(&self, indices: &[usize]) -> PieceSet {
        pieces_at(&self.geometry, indices)
    }

    fn block(&self, (piece, index): At) -> BlockId {
        let mut blocks = self.geometry.blocks(self.piece(piece));
        blocks.nth(index).unwrap()
    }

    fn range(&self, range: WireRange) -> ByteRange {
        self.geometry.check_range(range).unwrap()
    }

    fn read(&self, to: SessionId, range: WireRange) -> Command {
        let range = self.range(range);
        Command::Read { to, range }
    }

    fn block_at(&self, to: SessionId, range: WireRange) -> Command {
        let (range, data) = (self.range(range), contents(range));
        Command::Send(to, ToPeer::Block { range, data })
    }

    fn request(&self, to: SessionId, at: At) -> Command {
        Command::Send(to, ToPeer::Request(self.block(at)))
    }

    /// Requests for these `blocks` of the first piece
    fn requests(&self, to: SessionId, blocks: Range<usize>) -> Vec<Command> {
        blocks.map(|index| self.request(to, (0, index))).collect()
    }

    fn cancel(&self, to: SessionId, at: At) -> Command {
        Command::Send(to, ToPeer::Cancel(self.block(at)))
    }

    fn announce(&self, to: SessionId, piece: usize) -> Command {
        Command::Send(to, ToPeer::Have(self.piece(piece)))
    }

    /// Stores the data of all blocks of `piece`, in order
    fn store(&self, piece: usize) -> Command {
        let total_blocks = self.geometry.blocks(self.piece(piece)).count();
        let blocks: Vec<_> = (0..total_blocks)
            .map(|index| data((piece, index)))
            .collect();
        Command::Store {
            piece: self.piece(piece),
            data: PieceData::from(blocks),
        }
    }
}

/// `pieces` pieces with `blocks` blocks each
fn full_blocks((pieces, blocks): (usize, usize)) -> Geometry {
    let piece_length = blocks * BLOCK_SIZE as usize;
    geometry(piece_length, pieces, &[pieces * piece_length])
}

/// What is on disk at `range`
fn contents(range: WireRange) -> Bytes {
    let first = range.piece + range.offset;
    let bytes = (first..first + range.length).map(|byte| byte as u8);
    bytes.collect()
}

/// Other addresses than [`ADDR`], the lowest first
fn addrs<const N: usize>() -> [SocketAddr; N] {
    std::array::from_fn(|index| SocketAddr::from(([10, 0, 1, index as u8], 6881)))
}

fn trackers<const N: usize>() -> [TrackerId; N] {
    let mut ids = TrackerIds::default();
    std::array::from_fn(|_| ids.next_id())
}

/// What we announce to `tracker` until it answers, if nothing of our only block is there
fn first_announce(tracker: TrackerId) -> Command {
    Command::Announce(Announce {
        tracker,
        event: Some(AnnounceEvent::Started),
        progress: ONE_BLOCK_LEFT,
        token: None,
        timeout: ANNOUNCE_TIMEOUT,
    })
}

/// The same after it has answered
fn next_announce(tracker: TrackerId) -> Command {
    Command::Announce(Announce {
        tracker,
        event: None,
        progress: ONE_BLOCK_LEFT,
        token: None,
        timeout: ANNOUNCE_TIMEOUT,
    })
}

fn interested(to: SessionId) -> Command {
    Command::Send(to, ToPeer::Interested)
}

fn not_interested(to: SessionId) -> Command {
    Command::Send(to, ToPeer::NotInterested)
}

fn unchoke(to: SessionId) -> Command {
    Command::Send(to, ToPeer::Unchoke)
}

fn choke(to: SessionId) -> Command {
    Command::Send(to, ToPeer::Choke)
}

fn hang_up(id: SessionId) -> Command {
    Command::HangUp(id)
}

fn non_zero(value: usize) -> NonZeroUsize {
    NonZeroUsize::new(value).unwrap()
}

// Announcing

#[test]
fn announces_when_it_starts_and_when_the_interval_is_over() {
    let [a] = trackers();
    let mut client = Client::with_trackers(vec![vec![a]], (1, 1));
    assert_eq!(client.start(), [first_announce(a)]);
    assert_eq!(client.wait(60), []);

    assert_eq!(client.answer_announce(a, 60), []);
    assert_eq!(client.wait(59), []);
    assert_eq!(client.wait(1), [next_announce(a)]);
}

#[test]
fn every_group_announces_by_itself() {
    let [a, b, c] = trackers();
    let mut client = Client::with_trackers(vec![vec![a, b], vec![c]], (1, 1));
    assert_eq!(client.start(), [first_announce(a), first_announce(c)]);
    assert_eq!(client.fail_announce(a), [first_announce(b)]);

    client.answer_announce(c, 60);
    assert_eq!(client.wait(30), []);
    client.answer_announce(b, 60);
    assert_eq!(client.wait(30), [next_announce(c)]);
    assert_eq!(client.wait(30), [next_announce(b)]);
}

#[test]
fn announces_say_how_far_we_are() {
    let [a, b] = trackers();
    let mut client = Client::with_trackers(vec![vec![a, b]], (3, 1));
    client.start();
    let peer = client.connect(&[0]);
    client.unchoke(peer);
    client.deliver(peer, (0, 0));
    client.stored(0);
    client.interested(peer);
    client.wait(10);
    client.upload(peer, 0, 100);

    let progress = Progress {
        uploaded: 100,
        downloaded: data((0, 0)).len() as u64,
        left: 2 * u64::from(BLOCK_SIZE),
    };
    assert_eq!(Progress::from(&client.swarm.stats()), progress);
    assert_eq!(
        client.fail_announce(a),
        [Command::Announce(Announce {
            tracker: b,
            event: Some(AnnounceEvent::Started),
            progress,
            token: None,
            timeout: ANNOUNCE_TIMEOUT,
        })]
    );
}

#[test]
fn an_announce_says_how_long_it_may_take() {
    let [a] = trackers();
    for timeout in [Duration::from_secs(15), Duration::from_secs(3)] {
        let config = SwarmConfig {
            announcing: AnnounceConfig {
                timeout,
                ..AnnounceConfig::default()
            },
            ..patient()
        };
        let sources = PeerSources {
            tracker_groups: vec![vec![a]],
            visibility: Visibility::Private,
        };
        let mut client = Client::with_sources(full_blocks((1, 1)), &[], config, sources);

        let announce = Announce {
            tracker: a,
            event: Some(AnnounceEvent::Started),
            progress: ONE_BLOCK_LEFT,
            token: None,
            timeout,
        };
        assert_eq!(client.start(), [Command::Announce(announce)]);
    }
}

#[test]
fn the_peers_of_an_answer_are_dialed() {
    let [a] = trackers();
    let config = SwarmConfig {
        connecting: ConnectConfig {
            max_peers: non_zero(2),
            ..patient().connecting
        },
        ..patient()
    };
    let sources = PeerSources {
        tracker_groups: vec![vec![a]],
        visibility: Visibility::Private,
    };
    let mut client = Client::with_sources(full_blocks((1, 1)), &[], config, sources);
    client.start();
    let [first, second, third] = addrs();

    // All at once, so the order in the answer doesn't say who is dialed
    let commands = client.announced(a, Duration::from_secs(60), &[third, second, first]);

    assert_eq!(commands, [client.dial(first), client.dial(second)]);
}

#[test]
fn an_answer_that_nobody_waits_for_is_ignored() {
    let [a, b] = trackers();
    let mut client = Client::with_trackers(vec![vec![a, b]], (1, 1));
    client.start();
    assert_eq!(client.answer_announce(b, 60), []);
    assert_eq!(client.fail_announce(b), []);
    // It is still the turn of `a`, and `b` has not heard of us
    assert_eq!(client.wait(60), []);
    assert_eq!(client.fail_announce(a), [first_announce(b)]);

    client.answer_announce(b, 60);
    assert_eq!(client.wait(30), []);
    assert_eq!(client.answer_announce(b, 60), []);
    assert_eq!(client.fail_announce(b), []);
    assert_eq!(client.wait(30), [next_announce(b)]);
}

// Searching the DHT

#[test]
fn searches_the_dht_when_it_starts_and_when_the_wait_is_over() {
    let mut client = Client::with_dht(&[]);
    assert_eq!(client.start(), [Command::SearchDht]);
    assert_eq!(client.wait(60 * 60), []);

    assert_eq!(client.end_search(), []);
    client.searches_after(60);
}

#[test]
fn a_connected_peer_makes_the_searches_rarer() {
    let mut client = Client::with_dht(&[]);
    client.start();
    let peer = client.connect(&[]);
    client.end_search();
    client.searches_after(15 * 60);

    client.disconnect(peer);
    client.end_search();
    client.searches_after(60);
}

/// Also when no search is due while it is there
#[test]
fn a_peer_that_comes_and_goes_starts_the_waits_over_unless_we_seed() {
    for (have, next_wait) in [(&[][..], 60), (&[0], 4 * 60)] {
        let mut client = Client::with_dht(have);
        client.start();
        for wait in [60, 2 * 60] {
            client.end_search();
            client.searches_after(wait);
        }
        client.end_search();

        let peer = client.connect(&[]);
        assert_eq!(client.wait(1), []);
        client.disconnect(peer);

        client.searches_after(next_wait - 1);
    }
}

#[test]
fn a_private_torrent_stays_off_the_dht() {
    let mut client = Client::with_trackers(Vec::new(), (1, 1));
    assert_eq!(client.start(), []);
    assert_eq!(client.wait(60 * 60), []);
}

// Connecting

#[test]
fn address_that_is_found_again_keeps_its_state() {
    let mut client = Client::with_default_config((1, 1));
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
    assert_eq!(client.find(ADDR), []);
    assert_eq!(client.find(OTHER_ADDR), [client.dial(OTHER_ADDR)]);

    let a = client.connect_dial(ADDR, &[]);
    assert_eq!(client.find(ADDR), []);

    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.wait(59), []);
    assert_eq!(client.find(ADDR), []);
    assert_eq!(client.wait(1), [client.dial(ADDR)]);
}

#[test]
fn address_that_fails_is_dialed_less_and_less_often_and_then_forgotten() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    for minutes in [1, 2, 4, 8] {
        assert_eq!(client.fail_dial(ADDR), []);
        client.redials_after(minutes);
    }
    assert_eq!(client.fail_dial(ADDR), []);
    assert_eq!(client.wait(60 * 60), []);

    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
    assert_eq!(client.fail_dial(ADDR), []);
    client.redials_after(1);
}

#[test]
fn connection_that_is_lost_within_the_first_redial_is_a_failure() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    for minutes in [1, 2, 4, 8] {
        let a = client.connect_dial(ADDR, &[]);
        assert_eq!(client.wait(59), []);
        assert_eq!(client.disconnect(a), []);
        client.redials_after(minutes);
    }
    let a = client.connect_dial(ADDR, &[]);
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.wait(60 * 60), []);
}

#[test]
fn connection_that_lasts_clears_the_failures() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    for minutes in [1, 2, 4, 8] {
        client.fail_dial(ADDR);
        client.redials_after(minutes);
    }

    let a = client.connect_dial(ADDR, &[]);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.disconnect(a), []);
    client.redials_after(1);
    for minutes in [1, 2, 4, 8] {
        client.fail_dial(ADDR);
        client.redials_after(minutes);
    }
}

#[test]
fn address_is_forgotten_at_once_if_it_is_never_dialed_again() {
    let config = SwarmConfig {
        connecting: ConnectConfig {
            first_redial: NonZeroDuration::MAX,
            ..patient().connecting
        },
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);
    client.find(ADDR);
    assert_eq!(client.fail_dial(ADDR), []);
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);

    let a = client.connect_dial(ADDR, &[]);
    client.wait(60 * 60);
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
}

#[test]
fn address_of_a_peer_that_dialed_us_is_not_dialed_while_any_session_has_it() {
    let mut client = Client::with_default_config((1, 1));
    let [a, b] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.find(ADDR), []);

    client.disconnect(a);
    assert_eq!(client.find(ADDR), []);

    client.disconnect(b);
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
}

#[test]
fn peer_that_dialed_us_is_dialed_when_it_left_only_if_its_address_was_found() {
    let mut client = Client::with_default_config((1, 1));
    let a = client.connect(&[]);
    client.disconnect(a);
    assert_eq!(client.wait(60 * 60), []);

    client.find(ADDR);
    client.fail_dial(ADDR);
    let [a, b] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.wait(60 * 60), []);
    client.disconnect(a);
    assert_eq!(client.wait(60 * 60), []);
    client.disconnect(b);
    client.redials_after(1);
}

#[test]
fn dial_that_fails_after_the_peer_dialed_us_changes_nothing() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    let a = client.connect(&[]);
    assert_eq!(client.fail_dial(ADDR), []);
    assert_eq!(client.wait(60 * 60), []);
    client.disconnect(a);
    client.redials_after(1);

    // Or even after it has left again
    let a = client.connect(&[]);
    client.disconnect(a);
    assert_eq!(client.fail_dial(ADDR), []);
    client.redials_after(1);
}

#[test]
fn nobody_is_dialed_while_there_are_enough_peers() {
    let mut client = Client::with_max_peers(2);
    let [first, second, third] = addrs();
    let a = client.connect(&[]);
    assert_eq!(client.find(first), [client.dial(first)]);
    assert_eq!(client.find(second), []);
    assert_eq!(client.find(third), []);

    // Every place that gets free is used at once
    assert_eq!(client.fail_dial(first), [client.dial(second)]);
    let b = client.dials[&second];
    assert_eq!(client.handle(Event::Connected(b)), []);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.disconnect(b), [client.dial(third)]);

    // Peers that dial us get in anyway, and take the places of others
    let [c, d] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.fail_dial(third), []);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.disconnect(c), [client.dial(first)]);
    assert_eq!(client.disconnect(d), [client.dial(second)]);
}

#[test]
fn address_that_is_due_first_is_dialed_first() {
    let mut client = Client::with_max_peers(1);
    let [first, second, third] = addrs();
    client.find(second);
    client.wait(1);
    assert_eq!(client.find(third), []);
    client.wait(1);
    assert_eq!(client.find(first), []);
    assert_eq!(client.fail_dial(second), [client.dial(third)]);

    // `second` is due again now, but `first` has waited for longer
    assert_eq!(client.wait(60), []);
    assert_eq!(client.fail_dial(third), [client.dial(first)]);
    assert_eq!(client.fail_dial(first), [client.dial(second)]);
}

#[test]
fn new_addresses_are_ignored_while_the_list_is_full() {
    let config = SwarmConfig {
        connecting: ConnectConfig {
            max_peers: non_zero(1),
            max_failed_dials: NonZeroU32::MIN,
            max_addresses: non_zero(2),
            ..patient().connecting
        },
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);
    let [first, second, third] = addrs();
    client.find(first);
    client.find(second);
    assert_eq!(client.find(third), []);

    // The first is forgotten, which makes room for another
    assert_eq!(client.fail_dial(first), [client.dial(second)]);
    assert_eq!(client.find(first), []);
    assert_eq!(client.find(third), []);
    assert_eq!(client.fail_dial(second), [client.dial(first)]);
    assert_eq!(client.fail_dial(first), []);
}

#[test]
fn a_peer_that_dials_us_is_let_in_while_there_is_room() {
    let mut client = Client::with_max_connections(non_zero(2));
    let [first, second, third] = addrs();
    let [a, b] = [client.is_let_in(first), client.is_let_in(second)];
    assert_ne!(a, b);
    assert_eq!(client.incoming(third), [Command::Refuse(third)]);
}

#[test]
fn a_place_is_taken_until_the_connection_has_ended() {
    let mut client = Client::with_max_connections(non_zero(1));
    let a = client.is_let_in(ADDR);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);
    assert_eq!(client.handle(Event::ConnectFailed(a)), []);

    let b = client.connect(&[]);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);
    // It has every piece, as we do
    assert_eq!(client.have(b, 0), [hang_up(b)]);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);
    assert_eq!(client.disconnect(b), []);
    client.is_let_in(ADDR);
}

#[test]
fn an_address_that_is_due_waits_for_a_place_and_goes_first() {
    let mut client = Client::with_max_connections(non_zero(1));
    let [first, second] = addrs();
    let a = client.is_let_in(ADDR);
    assert_eq!(client.find(first), []);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.handle(Event::ConnectFailed(a)), [client.dial(first)]);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);

    assert_eq!(client.find(second), []);
    let b = client.connect_dial(first, &[]);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.disconnect(b), [client.dial(second)]);
    assert_eq!(client.incoming(ADDR), [Command::Refuse(ADDR)]);
}

#[test]
fn an_address_that_got_due_goes_before_a_peer_that_dials_us() {
    let mut client = Client::with_max_connections(non_zero(1));
    client.find(ADDR);
    client.fail_dial(ADDR);
    assert_eq!(client.wait(59), []);
    // Before the next tick
    client.now += Duration::from_secs(1);
    assert_eq!(
        client.incoming(OTHER_ADDR),
        [client.dial(ADDR), Command::Refuse(OTHER_ADDR)]
    );
}

#[test]
fn a_peer_that_fails_to_shake_hands_says_nothing_about_its_address() {
    let mut client = Client::with_default_config((1, 1));
    client.find(ADDR);
    // Neither while we dial it
    let a = client.is_let_in(ADDR);
    assert_eq!(client.handle(Event::ConnectFailed(a)), []);
    assert_eq!(client.wait(5), []);
    assert_eq!(client.fail_dial(ADDR), []);

    // Nor while it waits
    assert_eq!(client.wait(30), []);
    let b = client.is_let_in(ADDR);
    assert_eq!(client.handle(Event::ConnectFailed(b)), []);
    assert_eq!(client.wait(29), []);
    assert_eq!(client.wait(1), [client.dial(ADDR)]);
    assert_eq!(client.fail_dial(ADDR), []);
    client.redials_after(2);
}

#[test]
fn without_a_limit_everybody_gets_in() {
    let mut client = Client::with_max_connections(NonZeroUsize::MAX);
    let [found] = addrs();
    for _ in 0..1000 {
        client.is_let_in(ADDR);
    }
    assert_eq!(client.find(found), [client.dial(found)]);
}

#[test]
fn the_config_says_how_long_a_connection_may_take() {
    let timeout = Duration::from_secs(3);
    let config = SwarmConfig {
        connecting: ConnectConfig {
            connect_timeout: timeout,
            ..patient().connecting
        },
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);

    let commands = client.find(ADDR);
    let id = client.dials[&ADDR];
    let addr = ADDR;
    assert_eq!(commands, [Command::Dial { id, addr, timeout }]);
    let commands = client.incoming(OTHER_ADDR);
    let [Command::Accept { id, .. }] = commands[..] else {
        panic!("it is not let in: {commands:?}");
    };
    let addr = OTHER_ADDR;
    assert_eq!(commands, [Command::Accept { id, addr, timeout }]);
}

#[test]
fn our_bitfield_is_the_first_message() {
    let mut client = Client::new((3, 1), &[0, 2], patient());
    let a = client.is_let_in(ADDR);
    assert_eq!(
        client.handle(Event::Connected(a)),
        [Command::Send(a, ToPeer::Bitfield(client.pieces(&[0, 2])))]
    );
}

#[test]
fn no_bitfield_is_sent_when_we_have_nothing() {
    let mut client = Client::with_default_config((3, 1));
    let a = client.is_let_in(ADDR);
    assert_eq!(client.handle(Event::Connected(a)), []);
}

// Interest

#[test]
fn interest_is_sent_once() {
    let mut client = Client::with_default_config((3, 1));
    let [a, b] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.have(a, 1), [interested(a)]);
    assert_eq!(client.have(a, 0), []);
    assert_eq!(client.bitfield(a, &[0, 1, 2]), []);

    assert_eq!(client.bitfield(b, &[0, 1]), [interested(b)]);
    assert_eq!(client.have(b, 2), []);
}

#[test]
fn we_are_not_interested_in_pieces_we_have() {
    let mut client = Client::new((3, 1), &[0, 1], patient());
    let a = client.connect(&[]);
    assert_eq!(client.have(a, 0), []);
    assert_eq!(client.bitfield(a, &[0, 1]), []);
    assert_eq!(client.have(a, 2), [interested(a)]);
}

#[test]
fn interest_is_withdrawn_when_a_peer_has_nothing_left_for_us() {
    let mut client = Client::with_default_config((3, 1));
    let [a, b] = [client.connect(&[0]), client.connect(&[0, 1])];
    client.unchoke(a);
    // We still need the piece until it is verified
    assert_eq!(client.deliver(a, (0, 0)), [client.store(0)]);
    assert_eq!(
        client.stored(0),
        [
            client.announce(a, 0),
            not_interested(a),
            client.announce(b, 0),
        ]
    );

    // It serves us still, so its next piece is requested at once
    assert_eq!(
        client.have(a, 2),
        [interested(a), client.request(a, (2, 0))]
    );
}

// Requests

#[test]
fn unchoke_fills_the_pipeline_and_a_delivery_frees_one_slot() {
    let mut client = Client::with_default_config((1, 100));
    let a = client.connect(&[0]);

    let first_64: Vec<_> = (0..64).map(|index| client.request(a, (0, index))).collect();
    assert_eq!(client.unchoke(a), first_64);
    assert_eq!(client.deliver(a, (0, 5)), [client.request(a, (0, 64))]);
    assert_eq!(client.deliver(a, (0, 0)), [client.request(a, (0, 65))]);
}

#[test]
fn two_peers_share_a_piece() {
    // Nobody has piece 1, so there is no end game
    let mut client = Client::with_requests_per_peer(1, (2, 4));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.unchoke(b), [client.request(b, (0, 1))]);
    assert_eq!(client.deliver(a, (0, 0)), [client.request(a, (0, 2))]);
    assert_eq!(client.deliver(b, (0, 1)), [client.request(b, (0, 3))]);
    assert_eq!(client.deliver(a, (0, 2)), []);
    assert_eq!(client.deliver(b, (0, 3)), [client.store(0)]);
}

#[test]
fn new_pieces_of_a_peer_that_serves_us_are_requested_at_once() {
    let mut client = Client::with_requests_per_peer(2, (4, 1));
    let a = client.connect(&[]);
    assert_eq!(client.unchoke(a), []);
    assert_eq!(
        client.have(a, 3),
        [interested(a), client.request(a, (3, 0))]
    );
    assert_eq!(client.bitfield(a, &[0, 1]), [client.request(a, (0, 0))]);
}

#[test]
fn choke_empties_the_pipeline() {
    let mut client = Client::with_requests_per_peer(2, (1, 3));
    let a = client.connect(&[0]);
    let both = [client.request(a, (0, 0)), client.request(a, (0, 1))];
    assert_eq!(client.unchoke(a), both);

    assert_eq!(client.choke(a), []);
    assert_eq!(client.choke(a), []);
    assert_eq!(client.unchoke(a), both);
}

#[test]
fn block_we_did_not_ask_for_changes_nothing() {
    let mut client = Client::with_requests_per_peer(1, (1, 3));
    let a = client.connect(&[0]);
    assert_eq!(client.deliver(a, (0, 0)), []);

    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.deliver(a, (0, 1)), []);
    assert_eq!(client.deliver(a, (0, 0)), [client.request(a, (0, 1))]);
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.deliver(a, (0, 1)), [client.request(a, (0, 2))]);
}

// Repeats

#[test]
fn second_unchoke_sends_nothing() {
    let mut client = Client::with_requests_per_peer(1, (1, 3));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.unchoke(a), []);
    // The first request still takes up the only slot
    assert_eq!(client.deliver(a, (0, 0)), [client.request(a, (0, 1))]);
}

#[test]
fn piece_in_a_have_and_in_a_bitfield_counts_once() {
    let mut client = Client::with_requests_per_peer(1, (2, 1));
    let a = client.connect(&[]);
    client.connect(&[0]);
    client.have(a, 1);
    client.have(a, 1);
    client.bitfield(a, &[0, 1]);

    // Two peers have piece 0. If piece 1 counted more than once, 0 would win.
    assert_eq!(client.unchoke(a), [client.request(a, (1, 0))]);
}

#[test]
fn pieces_of_a_peer_that_left_do_not_count() {
    let mut client = Client::with_requests_per_peer(1, (2, 1));
    let [a, b] = [client.connect(&[]), client.connect(&[0, 1])];
    client.have(a, 0);
    client.bitfield(a, &[0]);
    client.disconnect(a);

    // One peer has each, so the first goes first
    assert_eq!(client.unchoke(b), [client.request(b, (0, 0))]);
}

// Pieces

#[test]
fn complete_piece_is_stored_and_then_announced_to_everyone() {
    let mut client = Client::with_default_config((2, 2));
    let [a, b, c] = [
        client.connect(&[0]),
        client.connect(&[]),
        client.connect(&[0]),
    ];
    client.unchoke(a);
    assert_eq!(client.deliver(a, (0, 1)), []);
    assert_eq!(client.deliver(a, (0, 0)), [client.store(0)]);
    assert_eq!(
        client.stored(0),
        [
            client.announce(a, 0),
            not_interested(a),
            client.announce(b, 0),
            client.announce(c, 0),
            not_interested(c),
        ]
    );

    let d = client.is_let_in(ADDR);
    assert_eq!(
        client.handle(Event::Connected(d)),
        [Command::Send(d, ToPeer::Bitfield(client.pieces(&[0])))]
    );
}

#[test]
fn corrupt_piece_is_requested_again_at_once() {
    let mut client = Client::with_requests_per_peer(1, (2, 2));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    client.unchoke(a);
    client.unchoke(b);
    client.deliver(a, (0, 0));
    assert_eq!(client.deliver(b, (0, 1)), [client.store(0)]);

    // Also from a peer that did not send any of it
    let c = client.connect(&[0]);
    assert_eq!(client.unchoke(c), []);
    client.choke(b);
    assert_eq!(
        client.corrupt(0),
        [client.request(a, (0, 0)), client.request(c, (0, 1))]
    );
}

#[test]
fn pieces_waiting_for_the_disk_hold_back_new_ones() {
    let piece_length = 2 * BLOCK_SIZE as usize;
    // Room for less than one piece still lets one wait
    for (max_storing_bytes, max_storing) in [(1, 1), (piece_length, 1), (3 * piece_length - 1, 2)] {
        let config = SwarmConfig {
            downloading: DownloadConfig {
                max_storing_bytes,
                ..patient().downloading
            },
            ..patient()
        };
        let mut client = Client::new((4, 2), &[], config);
        // A peer for each of the first pieces, and nobody has the last
        let peers = [0, 1, 2].map(|piece| client.connect(&[piece]));
        for (piece, peer) in peers.into_iter().enumerate().take(max_storing) {
            client.unchoke(peer);
            client.deliver(peer, (piece, 0));
            assert_eq!(client.deliver(peer, (piece, 1)), [client.store(piece)]);
        }
        let next = peers[max_storing];
        assert_eq!(client.unchoke(next), [], "{max_storing_bytes} bytes");

        // Any piece on disk makes room, also for peers that did not send it
        assert_eq!(
            client.stored(0),
            [
                client.announce(peers[0], 0),
                not_interested(peers[0]),
                client.announce(peers[1], 0),
                client.announce(peers[2], 0),
                client.request(next, (max_storing, 0)),
                client.request(next, (max_storing, 1)),
            ]
        );
    }
}

// Peers that stop serving us

#[test]
fn idle_peer_gets_the_blocks_of_a_peer_that_stops_serving_us() {
    let endings: [fn(SessionId) -> Event; 2] = [
        |id| Event::Received(id, FromPeer::Choke),
        Event::Disconnected,
    ];
    for ending in endings {
        // Nobody has piece 1, so there is no end game
        let mut client = Client::with_default_config((2, 3));
        let [a, b] = [client.connect(&[0]), client.connect(&[0])];
        client.unchoke(a);
        assert_eq!(client.unchoke(b), []);
        client.deliver(a, (0, 1));

        assert_eq!(
            client.handle(ending(a)),
            [client.request(b, (0, 0)), client.request(b, (0, 2))]
        );

        // The block it had already sent is too late
        assert_eq!(client.deliver(a, (0, 0)), []);
        assert_eq!(client.deliver(b, (0, 0)), []);
        assert_eq!(client.deliver(b, (0, 2)), [client.store(0)]);
    }
}

// End game

#[test]
fn copies_start_once_the_last_block_is_requested() {
    let mut client = Client::with_default_config((2, 2));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    assert_eq!(
        client.unchoke(a),
        [client.request(a, (0, 0)), client.request(a, (0, 1))]
    );
    // Nobody has piece 1, so some blocks can't be requested yet
    assert_eq!(client.unchoke(b), []);

    // The idle peer gets copies too, though nothing happened to it. No block is
    // left for the new peer to copy: two peers are asked for each.
    let c = client.connect(&[0, 1]);
    assert_eq!(
        client.unchoke(c),
        [
            client.request(c, (1, 0)),
            client.request(c, (1, 1)),
            client.request(b, (0, 0)),
            client.request(b, (0, 1)),
        ]
    );
}

#[test]
fn no_copies_while_some_piece_has_no_peer() {
    let mut client = Client::with_default_config((2, 2));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    client.unchoke(a);
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.deliver(a, (0, 1)), [client.store(0)]);
}

#[test]
fn losing_copy_is_cancelled_and_its_slot_is_used_again() {
    let mut client = Client::with_requests_per_peer(1, (1, 4));
    let [a, b, c, d] = [(); 4].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.unchoke(b), [client.request(b, (0, 1))]);
    assert_eq!(client.unchoke(c), [client.request(c, (0, 2))]);
    assert_eq!(client.unchoke(d), [client.request(d, (0, 3))]);

    assert_eq!(client.deliver(b, (0, 1)), [client.request(b, (0, 0))]);
    assert_eq!(
        client.deliver(b, (0, 0)),
        [
            client.cancel(a, (0, 0)),
            client.request(b, (0, 2)),
            client.request(a, (0, 3)),
        ]
    );
    // Sent before our cancel arrived
    assert_eq!(client.deliver(a, (0, 0)), []);

    assert_eq!(client.deliver(c, (0, 2)), [client.cancel(b, (0, 2))]);
    assert_eq!(
        client.deliver(d, (0, 3)),
        [client.cancel(a, (0, 3)), client.store(0)]
    );

    // Every slot is free again
    assert_eq!(
        client.corrupt(0),
        [
            client.request(a, (0, 0)),
            client.request(b, (0, 1)),
            client.request(c, (0, 2)),
            client.request(d, (0, 3)),
        ]
    );
}

#[test]
fn peer_that_leaves_in_end_game_makes_room_for_another_copy() {
    let mut client = Client::with_default_config((1, 1));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.unchoke(b), [client.request(b, (0, 0))]);
    assert_eq!(client.unchoke(c), []);

    assert_eq!(client.disconnect(a), [client.request(c, (0, 0))]);
    assert_eq!(client.choke(b), []);
    assert_eq!(client.deliver(c, (0, 0)), [client.store(0)]);
}

#[test]
fn piece_that_is_corrupt_after_its_peers_left_goes_on_with_a_new_one() {
    let mut client = Client::with_default_config((1, 2));
    let a = client.connect(&[0]);
    // All of it, so this is end game
    let both = |id, client: &Client| [client.request(id, (0, 0)), client.request(id, (0, 1))];
    assert_eq!(client.unchoke(a), both(a, &client));
    client.deliver(a, (0, 0));
    assert_eq!(client.deliver(a, (0, 1)), [client.store(0)]);
    client.disconnect(a);
    assert_eq!(client.corrupt(0), []);

    let b = client.connect(&[]);
    assert_eq!(client.have(b, 0), [interested(b)]);
    assert_eq!(client.unchoke(b), both(b, &client));
}

// Stalls

#[test]
fn slow_peer_that_keeps_delivering_is_asked_for_each_block_once() {
    let mut client = Client::with_requests_per_peer(3, (1, 10));
    let a = client.connect(&[0]);
    let mut commands = client.unchoke(a);
    // Each block but the first few is in flight for 87 seconds
    for index in 0..10 {
        commands.extend(client.wait(29));
        commands.extend(client.deliver(a, (0, index)));
    }

    let mut expected: Vec<_> = (0..10).map(|index| client.request(a, (0, index))).collect();
    expected.push(client.store(0));
    assert_eq!(commands, expected);
}

#[test]
fn blocks_of_a_stalled_peer_go_to_another() {
    // Nobody has piece 1, so there is no end game
    let mut client = Client::with_default_config((2, 2));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    client.unchoke(a);
    assert_eq!(client.unchoke(b), []);

    assert_eq!(client.wait(29), []);
    assert_eq!(
        client.wait(1),
        [
            client.cancel(a, (0, 0)),
            client.cancel(a, (0, 1)),
            client.request(b, (0, 0)),
            client.request(b, (0, 1)),
        ]
    );
    // Too late
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.deliver(b, (0, 0)), []);
    assert_eq!(client.deliver(b, (0, 1)), [client.store(0)]);
}

#[test]
fn stalled_peer_that_leaves_takes_no_block_from_another() {
    // Nobody has piece 1, so there is no end game
    let mut client = Client::with_default_config((2, 1));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[0]));
    client.unchoke(a);
    client.unchoke(b);
    assert_eq!(
        client.wait(30),
        [client.cancel(a, (0, 0)), client.request(b, (0, 0))]
    );

    // It is still up to `b` alone
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.unchoke(c), []);
    assert_eq!(client.deliver(b, (0, 0)), [client.store(0)]);
}

#[test]
fn only_peer_gets_one_request_at_a_time_from_its_stall_to_its_next_delivery() {
    let mut client = Client::with_requests_per_peer(3, (1, 10));
    let a = client.connect(&[0]);
    client.unchoke(a);
    assert_eq!(
        client.wait(30),
        [
            client.cancel(a, (0, 0)),
            client.cancel(a, (0, 1)),
            client.cancel(a, (0, 2)),
            client.request(a, (0, 0)),
        ]
    );

    // A block it sent before our cancel arrived does not end that
    assert_eq!(client.deliver(a, (0, 1)), []);
    assert_eq!(client.have(a, 0), []);

    // It can stall again, and is not given up on
    assert_eq!(client.wait(29), []);
    let again = [client.cancel(a, (0, 0)), client.request(a, (0, 0))];
    assert_eq!(client.wait(1), again);
    assert_eq!(client.wait(30), again);

    assert_eq!(
        client.deliver(a, (0, 0)),
        [
            client.request(a, (0, 1)),
            client.request(a, (0, 2)),
            client.request(a, (0, 3)),
        ]
    );
}

#[test]
fn stalled_peer_that_chokes_us_starts_over() {
    let mut client = Client::with_requests_per_peer(2, (1, 3));
    let a = client.connect(&[0]);
    let both = [client.request(a, (0, 0)), client.request(a, (0, 1))];
    assert_eq!(client.unchoke(a), both);
    assert_eq!(client.wait(30).len(), 3, "2 cancels and 1 request");

    assert_eq!(client.choke(a), []);
    assert_eq!(client.wait(100), []);
    assert_eq!(client.unchoke(a), both);
}

#[test]
fn time_with_nothing_in_flight_does_not_count_towards_a_stall() {
    let mut client = Client::with_default_config((3, 1));
    let a = client.connect(&[]);
    client.unchoke(a);
    assert_eq!(client.wait(100), []);

    // Asked for the first time, and again after it delivered all it was asked for
    for piece in [0, 1] {
        client.have(a, piece);
        assert_eq!(client.wait(29), []);
        assert_eq!(client.deliver(a, (piece, 0)), [client.store(piece)]);
        assert_eq!(client.wait(100), []);
    }

    client.have(a, 2);
    assert_eq!(client.wait(29), []);
    assert_eq!(
        client.wait(1),
        [client.cancel(a, (2, 0)), client.request(a, (2, 0))]
    );
}

#[test]
fn another_request_does_not_restart_the_clock() {
    let mut client = Client::with_default_config((3, 1));
    let a = client.connect(&[0]);
    client.unchoke(a);
    assert_eq!(client.wait(20), []);
    assert_eq!(client.have(a, 1), [client.request(a, (1, 0))]);

    assert_eq!(client.wait(9), []);
    assert_eq!(
        client.wait(1),
        [
            client.cancel(a, (0, 0)),
            client.cancel(a, (1, 0)),
            client.request(a, (0, 0)),
        ]
    );
}

#[test]
fn cancelled_copy_does_not_restart_the_clock() {
    let mut client = Client::with_default_config((1, 2));
    let a = client.connect(&[0]);
    client.unchoke(a);
    client.wait(20);
    let b = client.connect(&[0]);
    assert_eq!(
        client.unchoke(b),
        [client.request(b, (0, 0)), client.request(b, (0, 1))]
    );
    assert_eq!(client.deliver(b, (0, 0)), [client.cancel(a, (0, 0))]);
    // Sent before our cancel arrived, and that changes nothing either
    assert_eq!(client.deliver(a, (0, 0)), []);

    // Another 10 seconds for the block it still has to send
    assert_eq!(client.wait(9), []);
    assert_eq!(
        client.wait(1),
        [client.cancel(a, (0, 1)), client.request(a, (0, 1))]
    );
}

// Whom we ask first

#[test]
fn copies_go_to_the_fastest_peer() {
    let mut client = Client::with_default_config((5, 1));
    let slow = [client.connect(&[1]), client.connect(&[2])];
    let fast = client.connect(&[0, 4]);
    for id in [slow[0], slow[1], fast] {
        client.unchoke(id);
    }
    client.deliver(fast, (0, 0));
    client.wait(1);

    // All three have one request. Now each slow peer could copy the block that the
    // other was asked for, and the fast one both. But nobody has piece 3, so there is
    // no end game yet.
    assert_eq!(client.have(slow[0], 2), []);
    assert_eq!(client.have(slow[1], 1), []);
    assert_eq!(client.bitfield(fast, &[1, 2]), []);

    assert_eq!(
        client.have(slow[0], 3),
        [
            client.request(slow[0], (3, 0)),
            client.request(fast, (1, 0)),
            client.request(fast, (2, 0)),
        ]
    );
}

#[test]
fn copies_go_to_an_idle_peer_before_a_faster_one_that_is_busy() {
    let mut client = Client::with_default_config((4, 1));
    let [a, idle] = [client.connect(&[1]), client.connect(&[0])];
    let fast = client.connect(&[0, 2]);
    for id in [a, fast, idle] {
        client.unchoke(id);
    }
    client.deliver(fast, (0, 0));
    client.wait(1);

    // Nobody has piece 3, so there is no end game yet
    assert_eq!(client.have(idle, 1), []);
    assert_eq!(client.have(fast, 1), []);
    assert_eq!(
        client.have(a, 3),
        [client.request(a, (3, 0)), client.request(idle, (1, 0))]
    );
}

#[test]
fn stalled_peer_goes_last_even_if_it_was_the_fastest() {
    let config = SwarmConfig {
        downloading: DownloadConfig {
            stall_timeout: Duration::from_secs(3),
            ..patient().downloading
        },
        ..patient()
    };
    // Nobody has piece 2, so there is no end game
    let mut client = Client::new((3, 3), &[], config);
    let [a, b] = [client.connect(&[0]), client.connect(&[0, 1])];
    client.unchoke(a);
    client.deliver(a, (0, 0));
    client.wait(1);
    client.unchoke(b);

    // Still within the time that rates are measured over. `b` has three requests, and
    // `a` has none now.
    assert_eq!(
        client.wait(2),
        [
            client.cancel(a, (0, 1)),
            client.cancel(a, (0, 2)),
            client.request(b, (0, 1)),
            client.request(b, (0, 2)),
        ]
    );
}

#[test]
fn recovered_peer_is_asked_again_however_many_dead_ones_there_are() {
    for total_dead in [1, 4] {
        // Nobody has piece 1, so there is no end game
        let mut client = Client::with_default_config((2, 1));
        let peers: Vec<_> = (0..=total_dead).map(|_| client.connect(&[0])).collect();
        for id in &peers {
            client.unchoke(*id);
        }

        // Nobody delivers at first, so they all get two turns. The last one is of
        // the only peer that is alive.
        let mut turns = peers.iter().copied().cycle().take(2 * peers.len());
        let mut asked = turns.next().unwrap();
        for next in turns {
            assert_eq!(
                client.wait(30),
                [client.cancel(asked, (0, 0)), client.request(next, (0, 0))],
                "{total_dead} dead peers"
            );
            asked = next;
        }
        assert_eq!(client.deliver(asked, (0, 0)), [client.store(0)]);

        client.stored(0);
        client.have(asked, 1);
        assert_eq!(client.deliver(asked, (1, 0)), [client.store(1)]);
        client.stored(1);
        assert_eq!(client.swarm.stats().phase(), Phase::Seeding);
    }
}

#[test]
fn recovered_peer_is_asked_again_in_end_game() {
    let mut client = Client::with_default_config((1, 1));
    let [d1, d2, alive] = [(); 3].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(d1), [client.request(d1, (0, 0))]);
    assert_eq!(client.unchoke(alive), [client.request(alive, (0, 0))]);
    assert_eq!(client.unchoke(d2), []);

    assert_eq!(
        client.wait(30),
        [
            client.cancel(d1, (0, 0)),
            client.cancel(alive, (0, 0)),
            client.request(d2, (0, 0)),
            client.request(d1, (0, 0)),
        ]
    );
    // The two dead peers stalled after it did
    assert_eq!(
        client.wait(30),
        [
            client.cancel(d1, (0, 0)),
            client.cancel(d2, (0, 0)),
            client.request(alive, (0, 0)),
            client.request(d1, (0, 0)),
        ]
    );
    assert_eq!(
        client.deliver(alive, (0, 0)),
        [client.cancel(d1, (0, 0)), client.store(0)]
    );
    client.stored(0);
    assert_eq!(client.swarm.stats().phase(), Phase::Seeding);
}

// Limits

fn total(rate: TransferRate) -> Rates {
    Rates {
        total: at_most(rate),
        per_peer: MaxRate::Unlimited,
    }
}

fn per_peer(rate: TransferRate) -> Rates {
    Rates {
        total: MaxRate::Unlimited,
        per_peer: at_most(rate),
    }
}

fn blocks_per_second(blocks: u32) -> TransferRate {
    TransferRate::from_bytes_per_second(u64::from(blocks * BLOCK_SIZE))
}

/// The rate at which a block takes this many seconds
fn block_every(seconds: u64) -> TransferRate {
    TransferRate::new(u64::from(BLOCK_SIZE), Duration::from_secs(seconds))
}

#[test]
fn total_limit_lets_one_second_go_at_once() {
    let mut client = Client::with_rates(total(blocks_per_second(4)), (1, 20));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    // Not more than that, however long there was nobody to ask
    assert_eq!(client.wait(100), []);
    assert_eq!(client.unchoke(a), client.requests(a, 0..4));
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.wait(1), client.requests(b, 4..8));

    // A delivery doesn't have to wait for the tick
    client.now += Duration::from_millis(500);
    assert_eq!(client.deliver(a, (0, 1)), client.requests(a, 8..10));
    assert_eq!(client.deliver(a, (0, 2)), []);
}

#[test]
fn peer_with_the_fewest_requests_goes_first_and_then_the_fastest() {
    let mut client = Client::with_rates(total(blocks_per_second(1)), (1, 20));
    let [a, b, fast] = [(); 3].map(|()| client.connect(&[0]));
    client.unchoke(fast);
    client.deliver(fast, (0, 0));
    assert_eq!(client.unchoke(a), []);
    assert_eq!(client.unchoke(b), []);
    for (index, id) in [(1, fast), (2, a), (3, b), (4, fast), (5, a), (6, b)] {
        assert_eq!(client.wait(1), [client.request(id, (0, index))]);
    }
}

#[test]
fn peers_that_are_slower_than_the_limit_are_all_asked_within_the_first_ticks() {
    let mut client = Client::with_rates(total(blocks_per_second(4)), (1, 20));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(a), client.requests(a, 0..4));
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.unchoke(c), []);
    assert_eq!(client.wait(1), client.requests(b, 4..8));
    // `a` is the fastest now, but still has three requests
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.wait(1), client.requests(c, 8..12));
    assert_eq!(client.wait(1), client.requests(a, 12..16));
}

#[test]
fn peer_at_its_own_limit_leaves_blocks_to_the_others() {
    let mut client = Client::with_rates(per_peer(blocks_per_second(2)), (1, 20));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    assert_eq!(client.unchoke(a), client.requests(a, 0..2));
    assert_eq!(client.unchoke(b), client.requests(b, 2..4));
    let mut next = client.requests(a, 4..6);
    next.extend(client.requests(b, 6..8));
    assert_eq!(client.wait(1), next);
}

#[test]
fn both_limits_hold_together() {
    let rates = Rates {
        total: at_most(blocks_per_second(4)),
        per_peer: at_most(blocks_per_second(2)),
    };
    let mut client = Client::with_rates(rates, (1, 20));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(a), client.requests(a, 0..2));
    assert_eq!(client.unchoke(b), client.requests(b, 2..4));
    assert_eq!(client.unchoke(c), []);
}

#[test]
fn block_that_takes_longer_than_a_second_is_requested_too() {
    for rates in [total(block_every(4)), per_peer(block_every(4))] {
        let mut client = Client::with_rates(rates, (1, 20));
        let a = client.connect(&[0]);
        assert_eq!(client.unchoke(a), client.requests(a, 0..1));
        for index in 0..10 {
            assert_eq!(client.deliver(a, (0, index)), []);
            assert_eq!(client.wait(3), []);
            assert_eq!(client.wait(1), client.requests(a, index + 1..index + 2));
        }
    }
}

#[test]
fn others_get_what_a_peer_that_stops_serving_us_was_asked_for_despite_the_limit() {
    let endings: [fn(&mut Client, SessionId) -> Vec<Command>; 3] =
        [Client::choke, Client::disconnect, |client, id| {
            let mut stall = client.wait(30);
            assert_eq!(stall.remove(0), client.cancel(id, (0, 0)));
            stall
        }];
    for ending in endings {
        // Nobody has piece 1, so there is no end game
        let mut client = Client::with_rates(total(block_every(60)), (2, 3));
        let [a, b] = [client.connect(&[0]), client.connect(&[0])];
        assert_eq!(client.unchoke(a), client.requests(a, 0..1));
        assert_eq!(client.unchoke(b), []);
        assert_eq!(ending(&mut client, a), client.requests(b, 0..1));
        assert_eq!(client.wait(29), []);
    }
}

#[test]
fn peer_that_did_not_deliver_can_be_asked_again_despite_its_limit() {
    let mut client = Client::with_rates(per_peer(block_every(60)), (1, 3));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    client.choke(a);
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(
        client.wait(30),
        [client.cancel(a, (0, 0)), client.request(a, (0, 0))]
    );
}

#[test]
fn copies_use_up_the_limits_until_they_are_cancelled() {
    // `a` has room for so many blocks, and `b` is asked for the rest
    for (rates, room) in [
        (total(blocks_per_second(4)), 3),
        (per_peer(blocks_per_second(2)), 2),
    ] {
        let mut client = Client::with_rates(rates, (1, 3));
        let [a, b] = [client.connect(&[0]), client.connect(&[0])];
        assert_eq!(client.unchoke(a), client.requests(a, 0..room));
        // There is no room for a second copy
        let mut rest = client.requests(b, room..3);
        rest.push(client.request(b, (0, 0)));
        assert_eq!(client.unchoke(b), rest);
        assert_eq!(
            client.deliver(a, (0, 0)),
            [client.cancel(b, (0, 0)), client.request(b, (0, 1))]
        );
    }
}

#[test]
fn block_that_we_do_not_wait_for_uses_up_the_limits() {
    for rates in [total(blocks_per_second(2)), per_peer(blocks_per_second(2))] {
        let mut client = Client::with_rates(rates, (1, 20));
        let a = client.connect(&[0]);
        assert_eq!(client.unchoke(a), client.requests(a, 0..2));
        client.choke(a);
        // It was already on the way
        assert_eq!(client.deliver(a, (0, 0)), []);
        assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    }
}

// Waking up

/// A peer that serves us, with a limit of one block per second that the first two requests
/// used up. Returns when there is room again.
fn held_back() -> (Client, SessionId, Instant) {
    let mut client = Client::without_ticks(total(blocks_per_second(1)), (1, 20));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(client.wake_up(), client.requests(a, 1..2));
    let at = client.swarm.next_wakeup();
    (client, a, at)
}

#[test]
fn a_limited_download_goes_on_at_the_wake_up() {
    let mut client = Client::without_ticks(total(blocks_per_second(1)), (1, 20));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(client.wake_up_once(), client.requests(a, 1..2));
    assert_eq!(client.wake_up_once(), client.requests(a, 2..3));
}

#[test]
fn any_event_after_the_wake_up_time_does_its_work() {
    let (mut client, a, at) = held_back();
    let b = client.connect(&[0]);
    client.now = at + Duration::from_millis(1);
    assert_eq!(client.interested(b), client.requests(a, 2..3));
}

#[test]
fn a_wake_up_that_was_missed_stays_due() {
    let (mut client, _, at) = held_back();
    let b = client.connect(&[0]);
    client.now = at - Duration::from_millis(1);
    assert_eq!(client.interested(b), []);
    assert_eq!(client.swarm.next_wakeup(), at);
}

#[test]
fn what_is_given_back_goes_to_whoever_was_held_back() {
    let mut client = Client::without_ticks(total(blocks_per_second(1)), (1, 20));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.choke(a), client.requests(b, 0..1));
}

/// A delivery refills only the peers that had the block
#[test]
fn what_a_cancelled_copy_gives_back_goes_to_whoever_was_held_back() {
    let mut client = Client::without_ticks(total(blocks_per_second(1)), (2, 1));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    let [c, d] = [client.connect(&[1]), client.connect(&[1])];
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(client.unchoke(d), []);
    assert_eq!(client.wake_up(), [client.request(d, (1, 0))]);
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.unchoke(c), []);
    assert_eq!(client.wake_up(), [client.request(b, (0, 0))]);
    assert_eq!(
        client.deliver(a, (0, 0)),
        [
            client.cancel(b, (0, 0)),
            client.store(0),
            client.request(c, (1, 0)),
        ]
    );
}

#[test]
fn a_tick_is_due_one_interval_after_the_last() {
    let mut client = Client::with_default_config((1, 1));
    let started = client.now;
    let moment = Duration::from_millis(1);

    client.wake_after(SECOND - moment);
    assert_eq!(client.published, []);
    assert_eq!(client.swarm.next_wakeup(), started + SECOND);
    client.wake_after(moment);
    assert_eq!(client.published.len(), 1);
    assert_eq!(client.swarm.next_wakeup(), started + 2 * SECOND);

    // Those that were missed are not made up for
    client.wake_after(10 * SECOND + moment);
    assert_eq!(client.published.len(), 2);
    assert_eq!(client.swarm.next_wakeup(), client.now + SECOND);
}

#[test]
fn only_a_wake_up_is_a_tick() {
    let mut client = Client::with_default_config((1, 1));
    let due = client.now + SECOND;
    client.now += 5 * SECOND;
    client.connect(&[]);
    assert_eq!(client.published, []);
    assert_eq!(client.swarm.next_wakeup(), due);
}

#[test]
fn ticks_come_in_time_while_a_limit_wakes_us_up() {
    let mut client = Client::with_rates(total(blocks_per_second(4)), (1, 100));
    let a = client.connect(&[0]);
    let end = client.now + 10 * SECOND;
    let mut requests = client.unchoke(a).len();
    while client.swarm.next_wakeup() <= end {
        requests += client.wake_up_once().len();
    }
    assert_eq!(client.published.len(), 10);
    // A second's worth at once, and a block more
    assert!((44..=45).contains(&requests), "{requests} requests");
}

#[test]
fn without_a_limit_only_ticks_wake_us() {
    let mut client = Client::with_default_config((1, 100));
    let started = client.now;
    let a = client.connect(&[0]);
    client.unchoke(a);
    client.deliver(a, (0, 0));
    assert_eq!(client.swarm.next_wakeup(), started + SECOND);
    client.wait(1);
    assert_eq!(client.swarm.next_wakeup(), started + 2 * SECOND);
}

// Choking

#[test]
fn round_only_tells_the_peers_for_whom_it_changes_something() {
    let mut client = Client::with_default_config((1, 1));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[]));
    assert_eq!(client.interested(b), []);
    assert_eq!(client.interested(c), []);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.wait(1), [unchoke(b), unchoke(c)]);

    client.interested(a);
    client.not_interested(c);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.wait(1), [unchoke(a), choke(c)]);
    assert_eq!(client.wait(100), []);
}

#[test]
fn peer_keeps_its_slot_until_the_round_after_it_lost_interest() {
    let mut client = Client::with_default_config((1, 1));
    let a = client.connect(&[]);
    client.interested(a);
    assert_eq!(client.wait(10), [unchoke(a)]);

    // It changes its mind before the round, so it keeps the slot
    assert_eq!(client.not_interested(a), []);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.interested(a), []);
    assert_eq!(client.wait(1), []);

    assert_eq!(client.not_interested(a), []);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.wait(1), [choke(a)]);
}

#[test]
fn rounds_go_by_the_time_and_not_by_the_number_of_ticks() {
    let config = SwarmConfig {
        tick_interval: non_zero_duration(NANOSECOND),
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);
    let a = client.connect(&[]);
    client.interested(a);
    for _ in 0..100 {
        assert_eq!(client.wake_after(NANOSECOND), []);
    }
    assert_eq!(client.wake_after(Duration::from_secs(13)), [unchoke(a)]);

    // That tick was late, but the next round still is 20 seconds after the start
    client.not_interested(a);
    assert_eq!(client.wait(6), []);
    assert_eq!(client.wait(1), [choke(a)]);

    // The rounds of a long pause are not made up for
    client.interested(a);
    assert_eq!(client.wake_after(Duration::from_secs(95)), [unchoke(a)]);
    client.not_interested(a);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.wait(1), [choke(a)]);
}

#[test]
fn three_peers_are_served_and_from_the_third_round_one_more() {
    let mut client = Client::with_default_config((1, 1));
    let [a, b, c, d] = [(); 4].map(|()| client.connect(&[]));
    for id in [a, b, c, d] {
        client.interested(id);
    }
    assert_eq!(client.wait(10), [unchoke(a), unchoke(b), unchoke(c)]);
    assert_eq!(client.wait(10), []);
    assert_eq!(client.wait(10), [unchoke(d)]);
}

#[test]
fn slots_go_by_download_rate_and_while_seeding_by_upload_rate() {
    let config = SwarmConfig {
        uploading: UploadConfig {
            slots: non_zero(1),
            // No optimistic slot in this test
            rounds_per_rotation: NonZeroU32::MAX,
            ..patient().uploading
        },
        ..patient()
    };
    // Neither has every piece, so both stay when we seed
    let mut client = Client::new((2, 2), &[1], config);
    let [a, b] = [client.connect(&[]), client.connect(&[0])];
    client.interested(a);
    assert_eq!(client.wait(10), [unchoke(a)]);
    client.all_sent(a);
    let ranges = [WireRange::new(1, 0, 1000), WireRange::new(1, 1000, 1000)];
    for range in ranges {
        client.ask(a, range);
        assert_eq!(client.was_read(a, range), [client.block_at(a, range)]);
    }

    client.interested(b);
    client.unchoke(b);
    client.deliver(b, (0, 0));
    client.sent(a, 1);
    assert_eq!(client.wait(10), [choke(a), unchoke(b)]);

    client.deliver(b, (0, 1));
    client.stored(0);
    // It has the second block since before the choke
    client.sent(a, 1);
    assert_eq!(client.swarm.stats().upload.bytes, 2000);
    assert_eq!(client.wait(10), [unchoke(a), choke(b)]);
}

#[test]
fn optimistic_peer_that_loses_interest_is_choked() {
    let config = SwarmConfig {
        uploading: UploadConfig {
            slots: non_zero(1),
            rounds_per_rotation: NonZeroU32::new(2).unwrap(),
            ..patient().uploading
        },
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);
    // Neither sends us anything, so the older session counts as the fastest
    let [fast, slow] = [client.connect(&[]), client.connect(&[])];
    client.interested(fast);
    client.interested(slow);
    assert_eq!(client.wait(10), [unchoke(fast)]);
    assert_eq!(client.wait(10), [unchoke(slow)]);

    client.not_interested(slow);
    assert_eq!(client.wait(10), [choke(slow)]);
    assert_eq!(client.wait(100), []);
}

// Hanging up

#[test]
fn seeder_is_hung_up_on_once_we_have_every_piece() {
    let mut client = Client::with_default_config((2, 1));
    let [seeder, leecher] = [client.connect(&[0, 1]), client.connect(&[1])];
    client.unchoke(seeder);
    client.deliver(seeder, (0, 0));
    client.deliver(seeder, (1, 0));
    assert_eq!(
        client.stored(0),
        [client.announce(seeder, 0), client.announce(leecher, 0)]
    );
    assert_eq!(
        client.stored(1),
        [
            client.announce(seeder, 1),
            not_interested(seeder),
            client.announce(leecher, 1),
            not_interested(leecher),
            hang_up(seeder),
        ]
    );
}

#[test]
fn peer_is_hung_up_on_once_it_has_every_piece_while_we_seed() {
    let mut client = Client::new((3, 1), &[0, 1, 2], patient());
    let [a, b] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.bitfield(a, &[0, 1, 2]), [hang_up(a)]);

    assert_eq!(client.bitfield(b, &[0]), []);
    assert_eq!(client.have(b, 2), []);
    assert_eq!(client.have(b, 1), [hang_up(b)]);
}

#[test]
fn seeder_that_was_hung_up_on_is_dialed_only_if_it_is_found_again() {
    let mut client = Client::new((1, 1), &[0], patient());
    client.find(ADDR);
    let a = client.connect_dial(ADDR, &[0]);
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.wait(60 * 60), []);
    assert_eq!(client.find(ADDR), [client.dial(ADDR)]);
}

// Stats

#[test]
fn stats_are_published_at_every_tick() {
    let mut client = Client::with_default_config((1, 2));
    let a = client.connect(&[0]);
    client.unchoke(a);
    client.deliver(a, (0, 0));
    assert_eq!(client.published, []);
    client.wait(3);
    assert_eq!(client.published.len(), 3);
    assert_eq!(client.published.last(), Some(&client.swarm.stats()));
}

#[test]
fn the_last_piece_is_published_without_a_tick() {
    let mut client = Client::with_default_config((2, 1));
    let a = client.connect(&[0, 1]);
    client.unchoke(a);
    client.deliver(a, (0, 0));
    client.deliver(a, (1, 0));
    client.stored(0);
    assert_eq!(client.published, []);
    client.stored(1);
    assert_eq!(client.published, [client.swarm.stats()]);
    assert_eq!(client.published[0].phase(), Phase::Seeding);
}

#[test]
fn stats_start_with_the_pieces_we_had() {
    // The last piece has 10 bytes
    let geometry = geometry(100, 4, &[310]);
    let client = Client::with_geometry(geometry, &[0], patient());
    let stats = client.swarm.stats();
    assert_eq!(
        stats,
        Stats {
            total_pieces: 4,
            completed_pieces: 1,
            connected_peers: 0,
            left: 210,
            download: Traffic::EMPTY,
            upload: Traffic::EMPTY,
        }
    );
    assert_eq!(stats.phase(), Phase::Leeching);
    assert_eq!(stats.completed_percentage(), 25.0);
}

#[test]
fn nothing_is_left_once_the_last_piece_is_stored() {
    let geometry = geometry(100, 4, &[310]);
    let mut client = Client::with_geometry(geometry, &[0, 1, 2], patient());
    let a = client.connect(&[3]);
    client.unchoke(a);
    client.deliver(a, (3, 0));
    let stats = client.swarm.stats();
    assert_eq!((stats.completed_pieces, stats.left), (3, 10));
    assert_eq!(stats.phase(), Phase::Leeching);

    client.stored(3);
    let stats = client.swarm.stats();
    assert_eq!((stats.completed_pieces, stats.left), (4, 0));
    assert_eq!(stats.phase(), Phase::Seeding);
    assert_eq!(stats.completed_percentage(), 100.0);
}

#[test]
fn only_sessions_count_as_connected() {
    let mut client = Client::with_default_config((1, 1));
    let connected = |client: &Client| client.swarm.stats().connected_peers;
    client.find(ADDR);
    client.find(OTHER_ADDR);
    assert_eq!(connected(&client), 0);

    let [a, _] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(connected(&client), 2);
    client.disconnect(a);
    assert_eq!(connected(&client), 1);
}

#[test]
fn only_blocks_we_asked_for_count_as_downloaded() {
    let mut client = Client::with_default_config((1, 2));
    let downloaded = |client: &Client| client.swarm.stats().download.bytes;
    let block_size = data((0, 0)).len() as u64;
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    client.deliver(a, (0, 0));
    assert_eq!(downloaded(&client), 0);

    client.unchoke(a);
    client.unchoke(b);
    client.deliver(a, (0, 0));
    // The copy that lost
    client.deliver(b, (0, 0));
    assert_eq!(downloaded(&client), block_size);
    client.deliver(b, (0, 1));
    assert_eq!(downloaded(&client), 2 * block_size);

    // The second time around counts too
    client.corrupt(0);
    client.deliver(a, (0, 0));
    assert_eq!(downloaded(&client), 3 * block_size);
    assert_eq!(client.swarm.stats().upload.bytes, 0);
}

/// The stats have whole bytes per second
fn rounded(bytes_per_second: f64) -> TransferRate {
    TransferRate::from_bytes_per_second(bytes_per_second.round() as u64)
}

#[test]
fn rates_are_summed_over_the_peers_we_have() {
    let mut client = Client::new((2, 3), &[1], choking_at_every_tick());
    let rates = |client: &Client| {
        let stats = client.swarm.stats();
        (stats.download.rate, stats.upload.rate)
    };
    let block_size = data((0, 0)).len() as f64;
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    client.interested(a);
    client.interested(b);
    client.wake_after(NANOSECOND);
    client.unchoke(a);
    client.unchoke(b);
    client.deliver(a, (0, 0));
    client.deliver(a, (0, 1));
    client.deliver(b, (0, 2));
    client.upload(a, 1, 100);
    client.upload(b, 1, 300);
    client.wait(2);
    assert_eq!(rates(&client), (rounded(1.5 * block_size), rounded(200.0)));

    client.disconnect(a);
    assert_eq!(rates(&client), (rounded(0.5 * block_size), rounded(150.0)));
    assert_eq!(client.swarm.stats().upload.bytes, 400);

    // What it did more than 10 seconds ago no longer counts
    client.wait(8);
    assert_eq!(rates(&client), (rounded(0.1 * block_size), rounded(30.0)));
    client.wait(1);
    assert_eq!(rates(&client), (TransferRate::EMPTY, TransferRate::EMPTY));
}

#[test]
fn the_config_says_how_long_a_transfer_counts() {
    let seconds = Duration::from_secs;
    let block_size = data((0, 0)).len() as f64;
    for (rate_window, after_3_seconds, after_4_seconds) in [
        (seconds(3), 1.0 / 3.0, 0.0),
        // The average since the peer connected
        (Duration::MAX, 1.0 / 3.0, 1.0 / 4.0),
        (Duration::ZERO, 0.0, 0.0),
    ] {
        let config = SwarmConfig {
            rate_window,
            ..choking_at_every_tick()
        };
        let mut client = Client::new((2, 2), &[1], config);
        let a = client.connect(&[0]);
        client.interested(a);
        client.wake_after(NANOSECOND);
        client.unchoke(a);
        client.deliver(a, (0, 0));
        client.upload(a, 1, 1200);
        // The rest of the first second, so that the times below are whole seconds
        client.wake_after(SECOND - NANOSECOND);
        for (wait, expected) in [(2, after_3_seconds), (1, after_4_seconds)] {
            client.wait(wait);
            let stats = client.swarm.stats();
            assert_eq!(stats.download.rate, rounded(block_size * expected));
            assert_eq!(stats.upload.rate, rounded(1200.0 * expected));
        }
    }
}

// Late events

#[test]
fn late_events_of_an_ended_session_return_no_commands() {
    let mut client = Client::with_requests_per_peer(1, (2, 2));
    let a = client.connect(&[0, 1]);
    client.unchoke(a);
    client.disconnect(a);

    let block = FromPeer::Block {
        block: client.block((0, 0)),
        data: data((0, 0)),
    };
    let range = client.range(WireRange::new(0, 0, 1));
    for message in [
        FromPeer::Unchoke,
        FromPeer::Choke,
        FromPeer::Interested,
        FromPeer::NotInterested,
        FromPeer::Have(client.piece(0)),
        FromPeer::Bitfield(client.pieces(&[0])),
        block,
        FromPeer::Request(range),
        FromPeer::Cancel(range),
        FromPeer::KeepAlive,
    ] {
        assert_eq!(client.receive(a, message), []);
    }
    assert_eq!(client.handle(Event::Sent(a, 1)), []);
    assert_eq!(client.disconnect(a), []);

    // Nor do they count. Otherwise piece 1 would be the rarest.
    let b = client.connect(&[0, 1]);
    assert_eq!(client.unchoke(b), [client.request(b, (0, 0))]);
}

#[test]
fn late_interest_of_an_ended_session_gets_no_upload_slot() {
    let mut client = Client::with_default_config((1, 1));
    let a = client.connect(&[]);
    client.disconnect(a);
    assert_eq!(client.interested(a), []);
    // One choking round
    assert_eq!(client.wait(10), []);
}
