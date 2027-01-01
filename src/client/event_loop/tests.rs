mod connections;
mod discovery;
mod downloads;
mod stopping;
mod ticks;

use std::fs::File;
use std::io::{self, Cursor};
use std::num::{NonZeroU32, NonZeroUsize};
use std::path::Path;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use bit_set::BitSet;
use futures::SinkExt;
use log::Level;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWriteExt, DuplexStream, Join, ReadBuf, Sink, duplex, join, sink,
};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_stream::StreamExt;
use tokio_util::codec::Framed;

use super::*;
use crate::client::config::NetworkConfig;
use crate::core::{NonZeroDuration, PeerId, Sha1, TransferRate};
use crate::fixtures::{
    ALICE, LOOPBACK, Log, PARTS, SlowDisk, TempDir, alice, at_most, non_zero_duration, soon,
    test_metainfo as one_file, three_files, with_one_blocking_thread,
};
use crate::message::{Message, MessageCodec, WireRange};
use crate::metainfo::{FileEntry, Visibility};
use crate::swarm::config::{ConnectConfig, SwarmConfig, UploadConfig};
use crate::swarm::event::{self, Progress, TrackerId, TrackerIds, TrackerToken};
use crate::swarm::stats::Phase;
use crate::transport::Tcp;

/// Short, so that no test waits long for a tick
const TICK: Duration = Duration::from_millis(20);

const SECOND: Duration = Duration::from_secs(1);

/// Longer than any test takes
const NEVER: Duration = Duration::from_hours(1);

/// The Alice torrent: 6 pieces of 2 blocks, but the last one has a single block
const ALICE_SIZE: usize = 170_597;
const PIECE_LENGTH: usize = 32 * 1024;
const TOTAL_BLOCKS: usize = 11;

/// An empty folder
fn folder() -> TempDir {
    TempDir::new("event-loop")
}

/// A folder with the whole text in one file
fn folder_with_alice() -> TempDir {
    TempDir::with_alice("event-loop")
}

/// Ticks and unchokes often
fn config(folder: &TempDir) -> Config {
    Config {
        swarm: SwarmConfig {
            tick_interval: non_zero_duration(TICK),
            uploading: UploadConfig {
                choking_interval: TICK,
                ..UploadConfig::default()
            },
            ..SwarmConfig::default()
        },
        ..Config::new(folder.path().into())
    }
}

/// Every loop here runs one of these, so this starts the log too.
fn open(metainfo: &Metainfo, config: Config) -> OpenTorrent {
    Log::start();
    OpenTorrent::open(metainfo.clone(), config).unwrap()
}

fn assert_same_md5(path: &Path, expected: &[u8]) {
    let data = std::fs::read(path).unwrap();
    assert_eq!(
        md5::compute(data),
        md5::compute(expected),
        "{} differs",
        path.display()
    );
}

/// Which pieces of the text are in `folder`, as one file
fn pieces_on_disk(folder: &TempDir) -> Vec<usize> {
    let expected = alice();
    let data = std::fs::read(folder.path().join(ALICE)).unwrap();
    let pieces = data.chunks(PIECE_LENGTH).zip(expected.chunks(PIECE_LENGTH));
    pieces
        .enumerate()
        .filter(|(_, (data, expected))| data == expected)
        .map(|(piece, _)| piece)
        .collect()
}

/// Trackers and a DHT that the test plays: it gets every announce and every search, and
/// answers them. A search also passes on the addresses that the test sends to it.
struct FakeDiscovery {
    announces: UnboundedSender<Announce>,
    searches: UnboundedSender<Search>,
    found: tokio::sync::Mutex<mpsc::Receiver<SocketAddr>>,
}

/// An announce in progress. Dropping `reply` makes it panic. No other test may drop one,
/// or a [`Search`], while its event loop still runs: all tests share the log, and one test
/// for each of the two counts the lines of its panic.
struct Announce {
    tracker: TrackerId,
    event: Option<AnnounceEvent>,
    progress: Progress,
    token: Option<TrackerToken>,
    reply: oneshot::Sender<Result<AnnounceResponse>>,
}

/// The tracker wants no other announce during the test.
fn answer(token: Option<TrackerToken>) -> AnnounceResponse {
    AnnounceResponse {
        interval: NEVER,
        token,
        ..AnnounceResponse::default()
    }
}

/// Ends a search. Dropping it makes the search panic.
type Search = oneshot::Sender<Result<()>>;

/// What a [`FakeDiscovery`] was asked for
struct Asked {
    announces: UnboundedReceiver<Announce>,
    searches: UnboundedReceiver<Search>,
}

impl FakeDiscovery {
    fn new(found: mpsc::Receiver<SocketAddr>) -> (Self, Asked) {
        let (announces, announces_rx) = mpsc::unbounded_channel();
        let (searches, searches_rx) = mpsc::unbounded_channel();
        let asked = Asked {
            announces: announces_rx,
            searches: searches_rx,
        };
        (
            Self {
                announces,
                searches,
                found: tokio::sync::Mutex::new(found),
            },
            asked,
        )
    }

    /// Never ends by itself
    async fn pass_on(&self, events: &mpsc::Sender<Event>) -> Result<()> {
        let mut found = self.found.lock().await;
        while let Some(addr) = found.recv().await {
            events.send(Event::PeerFound(addr)).await?;
        }
        std::future::pending().await
    }
}

impl Discovery for FakeDiscovery {
    async fn announce(&self, announce: event::Announce) -> Result<AnnounceResponse> {
        let event::Announce {
            tracker,
            event,
            progress,
            token,
            timeout: _,
        } = announce;
        let (reply, answer) = oneshot::channel();
        let announce = Announce {
            tracker,
            event,
            progress,
            token,
            reply,
        };
        let _ = self.announces.send(announce);
        answer.await.expect("the test dropped the announce")
    }

    async fn search_dht(&self, events: &mpsc::Sender<Event>) -> Result<()> {
        let (reply, answer) = oneshot::channel();
        // Keeps `reply` when no test answers the searches, so this one goes on
        let _unanswered = self.searches.send(reply);
        tokio::select! {
            answered = answer => answered.expect("the test dropped the search"),
            ended = self.pass_on(events) => ended,
        }
    }
}

fn trackers<const N: usize>() -> [TrackerId; N] {
    let mut ids = TrackerIds::default();
    std::array::from_fn(|_| ids.next_id())
}

fn no_sources() -> PeerSources {
    PeerSources {
        tracker_groups: Vec::new(),
        visibility: Visibility::Private,
    }
}

/// No trackers, and a DHT
fn dht_only() -> PeerSources {
    PeerSources {
        visibility: Visibility::Public,
        ..no_sources()
    }
}

/// [`run`] with peers only from `found`
async fn run_without_sources(
    torrent: OpenTorrent,
    transport: Arc<Node>,
    found: mpsc::Receiver<SocketAddr>,
    stats: watch::Sender<Stats>,
    stop: CancellationToken,
) -> Result<()> {
    let (discovery, _) = FakeDiscovery::new(found);
    let discovery = Arc::new(discovery);
    run(torrent, transport, discovery, dht_only(), stats, stop).await
}

/// The event loop of a client, in a task
struct RunningLoop<T> {
    transport: Arc<T>,
    found: mpsc::Sender<SocketAddr>,
    stats: watch::Receiver<Stats>,
    stop: CancellationToken,
    running: JoinHandle<Result<()>>,
}

impl<T: Transport> RunningLoop<T> {
    fn start(torrent: OpenTorrent, transport: T) -> Self {
        let (found, found_rx) = mpsc::channel(8);
        // Drops [`Asked`] before the loop starts. If a search came first, it would panic.
        let (discovery, _) = FakeDiscovery::new(found_rx);
        Self::spawn(torrent, transport, dht_only(), discovery, found)
    }

    fn with_trackers(
        torrent: OpenTorrent,
        transport: T,
        tracker_groups: Vec<Vec<TrackerId>>,
    ) -> (Self, UnboundedReceiver<Announce>) {
        let sources = PeerSources {
            tracker_groups,
            ..no_sources()
        };
        let (client, asked) = Self::with_sources(torrent, transport, sources);
        (client, asked.announces)
    }

    fn with_dht(torrent: OpenTorrent, transport: T) -> (Self, UnboundedReceiver<Search>) {
        let (client, asked) = Self::with_sources(torrent, transport, dht_only());
        (client, asked.searches)
    }

    fn with_sources(torrent: OpenTorrent, transport: T, sources: PeerSources) -> (Self, Asked) {
        let (found, found_rx) = mpsc::channel(8);
        let (discovery, asked) = FakeDiscovery::new(found_rx);
        let client = Self::spawn(torrent, transport, sources, discovery, found);
        (client, asked)
    }

    /// `discovery` finds what is sent to `found`.
    fn spawn(
        torrent: OpenTorrent,
        transport: T,
        sources: PeerSources,
        discovery: FakeDiscovery,
        found: mpsc::Sender<SocketAddr>,
    ) -> Self {
        let transport = Arc::new(transport);
        let (stats_tx, stats) = watch::channel(torrent.stats());
        let stop = CancellationToken::new();
        let running = tokio::spawn({
            let (transport, stop) = (Arc::clone(&transport), stop.clone());
            async move {
                let discovery = Arc::new(discovery);
                let result = run(
                    torrent,
                    Arc::clone(&transport),
                    Arc::clone(&discovery),
                    sources,
                    stats_tx,
                    stop,
                )
                .await;
                // The tasks that dial, accept, announce and search have one too. This is
                // the moment to look: any later, and those that were only told to end
                // have ended.
                assert_eq!(Arc::strong_count(&transport), 2, "a task goes on");
                assert_eq!(Arc::strong_count(&discovery), 1, "discovery goes on");
                result
            }
        });
        Self {
            transport,
            found,
            stats,
            stop,
            running,
        }
    }

    async fn find(&self, addr: SocketAddr) {
        self.found.send(addr).await.unwrap();
    }

    async fn completes(&mut self) {
        let seeding = self.stats.wait_for(|stats| stats.phase() == Phase::Seeding);
        soon(seeding).await.expect("the client ended");
    }

    async fn has_downloaded(&mut self, bytes: usize) {
        let done = self
            .stats
            .wait_for(|stats| stats.download.bytes == bytes as u64);
        soon(done).await.expect("the client ended");
    }

    /// Waits until the client ends. Returns why it did, and the last stats.
    async fn ends(self) -> (Result<()>, Stats) {
        let result = soon(self.running).await.unwrap();
        let stats = self.stats.borrow().clone();
        assert_eq!(stats.connected_peers, 0);
        (result, stats)
    }

    async fn stop(self) -> Stats {
        self.stop.cancel();
        let (result, stats) = self.ends().await;
        result.unwrap();
        stats
    }
}

/// The end of a connection for the node that is dialed, and who dialed it
type Dialed = (DuplexStream, SocketAddr);

/// What the clients and peers of a test have instead of the internet
#[derive(Clone, Default)]
struct Network {
    nodes: Arc<Mutex<HashMap<SocketAddr, UnboundedSender<Dialed>>>>,
}

impl Network {
    /// Adds a node, which the others can dial at an address ending in `number`.
    fn join(&self, number: u8) -> Node {
        let addr = SocketAddr::from(([10, 0, 0, number], 6881));
        let (dialed, incoming) = mpsc::unbounded_channel();
        self.nodes.lock().unwrap().insert(addr, dialed);
        Node {
            network: self.clone(),
            addr,
            incoming: tokio::sync::Mutex::new(incoming),
        }
    }
}

/// A transport without TCP
struct Node {
    network: Network,
    addr: SocketAddr,
    incoming: tokio::sync::Mutex<UnboundedReceiver<Dialed>>,
}

impl Transport for Node {
    type Incoming = DuplexStream;
    type Stream = DuplexStream;

    async fn dial(&self, addr: SocketAddr) -> io::Result<DuplexStream> {
        // Room for the whole text
        let (ours, theirs) = duplex(256 * 1024);
        let nodes = self.network.nodes.lock().unwrap();
        nodes
            .get(&addr)
            .and_then(|node| node.send((theirs, self.addr)).ok())
            .ok_or(io::ErrorKind::ConnectionRefused)?;
        Ok(ours)
    }

    async fn accept(&self) -> io::Result<Dialed> {
        let connection = self.incoming.lock().await.recv().await;
        // As if it took another round trip. The connection is lost if the client
        // gives up on this to do something else.
        sleep(3 * TICK).await;
        connection.ok_or(io::ErrorKind::NotConnected.into())
    }

    async fn complete(&self, incoming: DuplexStream) -> io::Result<DuplexStream> {
        Ok(incoming)
    }
}

/// A peer that the test plays, after the handshake
struct Peer {
    messages: Framed<DuplexStream, MessageCodec>,
}

impl Peer {
    fn handshake() -> Handshake {
        Handshake::new(one_file().info.info_hash, PeerId::random())
    }

    fn new(peer: Handshaken<DuplexStream>) -> Self {
        Self {
            messages: Framed::new(peer.into_stream(), MessageCodec::new(64 * 1024)),
        }
    }

    /// Waits for a client to dial `node`.
    async fn accept(node: &Node) -> Self {
        let (stream, _) = soon(node.accept()).await.unwrap();
        Self::new(soon(respond(stream, &Self::handshake())).await.unwrap())
    }

    /// Dials the client at `addr` from `node`.
    async fn dial(node: &Node, addr: SocketAddr) -> Self {
        let stream = node.dial(addr).await.unwrap();
        Self::new(soon(initiate(stream, &Self::handshake())).await.unwrap())
    }

    async fn send(&mut self, message: Message) {
        soon(self.messages.send(message)).await.unwrap();
    }

    /// The next message from the client
    async fn received(&mut self) -> Message {
        let message = soon(self.messages.next()).await;
        message.expect("the client hung up").unwrap()
    }

    /// Tells the client that it has all pieces.
    async fn has_all(&mut self) {
        let all = BitSet::from_bytes(&[0b1111_1100]);
        self.send(Message::Bitfield(all)).await;
    }

    /// Offers all pieces, and waits until the client asked for every block.
    async fn offer_all(&mut self) -> Vec<WireRange> {
        self.has_all().await;
        self.send(Message::Unchoke).await;
        self.requests(TOTAL_BLOCKS).await
    }

    /// Waits until the client asked for `count` blocks more.
    async fn requests(&mut self, count: usize) -> Vec<WireRange> {
        let mut requests = Vec::new();
        while requests.len() < count {
            if let Message::Request(range) = self.received().await {
                requests.push(range);
            }
        }
        requests
    }

    /// Sends the blocks at `ranges`, all at once.
    async fn deliver(&mut self, ranges: &[WireRange]) {
        let text = alice();
        for range in ranges {
            let start = range.piece as usize * PIECE_LENGTH + range.offset as usize;
            let block = Message::Block {
                piece: range.piece,
                offset: range.offset,
                data: text[start..start + range.length as usize].to_vec().into(),
            };
            soon(self.messages.feed(block)).await.unwrap();
        }
        soon(self.messages.flush()).await.unwrap();
    }

    /// Waits until the client hangs up.
    async fn is_left(&mut self) {
        soon(async { while let Some(Ok(_)) = self.messages.next().await {} }).await
    }
}

/// A client on loopback, and the address to dial it at
async fn tcp_client(metainfo: &Metainfo, folder: &TempDir) -> (RunningLoop<Tcp>, SocketAddr) {
    let transport = Tcp::bind(0).await.unwrap();
    let addr = SocketAddr::from((LOOPBACK, transport.port().unwrap()));
    let client = RunningLoop::start(open(metainfo, config(folder)), transport);
    (client, addr)
}

/// `leecher` finds `seeder` at `addr`, and gets everything from it.
async fn download<T: Transport>(
    seeder: RunningLoop<T>,
    addr: SocketAddr,
    mut leecher: RunningLoop<T>,
) {
    leecher.find(addr).await;
    leecher.completes().await;

    let stats = leecher.stop().await;
    assert_eq!((stats.completed_pieces, stats.left), (6, 0));
    assert_eq!(stats.download.bytes, ALICE_SIZE as u64);
    let stats = seeder.stop().await;
    assert_eq!(stats.upload.bytes, ALICE_SIZE as u64);
}

/// Lets `running` go on until `what` is done. In between, it stands still.
async fn meanwhile<R>(
    running: Pin<&mut impl Future<Output = Result<()>>>,
    what: impl Future<Output = R>,
) -> R {
    tokio::select! {
        result = running => panic!("the client ended: {result:?}"),
        done = what => done,
    }
}

/// How an error starts for a piece that is in the read-only file
fn cant_store(piece: usize, folder: &TempDir) -> String {
    let part1 = folder.path().join("alice/part1.txt");
    format!("failed to store piece {piece}: {}", part1.display())
}

/// The client ended because it can't write piece 0.
fn assert_failed(result: Result<()>, folder: &TempDir) {
    let err = format!("{:#}", result.unwrap_err());
    assert!(err.starts_with(&cant_store(0, folder)), "{err}");
}
