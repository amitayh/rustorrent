mod choking;
mod connections;
mod finding;
mod limits;
mod requests;
mod stalls;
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

    /// The latest stats that the swarm published
    fn last_stats(&self) -> &Stats {
        self.published.last().expect("no stats were published")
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
    client.wait(2);
    client.deliver(a, (0, 1));
    client.wait(1);
    let published = client.published.iter();
    let downloaded: Vec<_> = published.map(|stats| stats.download.bytes).collect();
    let block_size = data((0, 0)).len() as u64;
    assert_eq!(downloaded, [block_size, block_size, 2 * block_size]);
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
    assert_eq!(client.published.len(), 1);
    assert_eq!(client.last_stats().phase(), Phase::Seeding);
}

#[test]
fn stats_start_with_the_pieces_we_had() {
    // The last piece has 10 bytes
    let geometry = geometry(100, 4, &[310]);
    let mut client = Client::with_geometry(geometry, &[0], patient());
    client.wait(1);
    let stats = client.last_stats();
    assert_eq!(
        *stats,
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
    client.wait(1);
    let stats = client.last_stats();
    assert_eq!((stats.completed_pieces, stats.left), (3, 10));
    assert_eq!(stats.phase(), Phase::Leeching);

    client.stored(3);
    let stats = client.last_stats();
    assert_eq!((stats.completed_pieces, stats.left), (4, 0));
    assert_eq!(stats.phase(), Phase::Seeding);
    assert_eq!(stats.completed_percentage(), 100.0);
}

#[test]
fn only_sessions_count_as_connected() {
    let mut client = Client::with_default_config((1, 1));
    let connected = |client: &mut Client| {
        client.wait(1);
        client.last_stats().connected_peers
    };
    client.find(ADDR);
    client.find(OTHER_ADDR);
    assert_eq!(connected(&mut client), 0);

    let [a, _] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(connected(&mut client), 2);
    client.disconnect(a);
    assert_eq!(connected(&mut client), 1);
}

#[test]
fn only_blocks_we_asked_for_count_as_downloaded() {
    let mut client = Client::with_default_config((1, 2));
    let downloaded = |client: &mut Client| {
        client.wait(1);
        client.last_stats().download.bytes
    };
    let block_size = data((0, 0)).len() as u64;
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    client.deliver(a, (0, 0));
    assert_eq!(downloaded(&mut client), 0);

    client.unchoke(a);
    client.unchoke(b);
    client.deliver(a, (0, 0));
    // The copy that lost
    client.deliver(b, (0, 0));
    assert_eq!(downloaded(&mut client), block_size);
    client.deliver(b, (0, 1));
    assert_eq!(downloaded(&mut client), 2 * block_size);

    // The second time around counts too
    client.corrupt(0);
    client.deliver(a, (0, 0));
    assert_eq!(downloaded(&mut client), 3 * block_size);
    assert_eq!(client.last_stats().upload.bytes, 0);
}

/// The stats have whole bytes per second
fn rounded(bytes_per_second: f64) -> TransferRate {
    TransferRate::from_bytes_per_second(bytes_per_second.round() as u64)
}

#[test]
fn rates_are_summed_over_the_peers_we_have() {
    let mut client = Client::new((2, 3), &[1], choking_at_every_tick());
    let rates = |client: &Client| {
        let stats = client.last_stats();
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
    client.wait(1);
    assert_eq!(rates(&client), (rounded(block_size / 3.0), rounded(100.0)));
    assert_eq!(client.last_stats().upload.bytes, 400);

    // What it did more than 10 seconds ago no longer counts
    client.wait(7);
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
            let stats = client.last_stats();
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
