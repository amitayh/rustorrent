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

#[tokio::test]
async fn downloads_one_file_over_tcp() {
    let (seeder_folder, leecher_folder) = (folder_with_alice(), folder());
    let (seeder, addr) = tcp_client(&one_file(), &seeder_folder).await;
    let (leecher, _) = tcp_client(&one_file(), &leecher_folder).await;
    download(seeder, addr, leecher).await;
    assert_same_md5(&leecher_folder.path().join(ALICE), &alice());
}

#[tokio::test]
async fn downloads_several_files_over_tcp() {
    let (seeder_folder, leecher_folder) = (folder(), folder());
    let text = alice();
    for (path, range) in PARTS {
        let path = seeder_folder.path().join("alice").join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, &text[range]).unwrap();
    }
    let (seeder, addr) = tcp_client(&three_files(), &seeder_folder).await;
    let (leecher, _) = tcp_client(&three_files(), &leecher_folder).await;
    download(seeder, addr, leecher).await;
    for (path, range) in PARTS {
        let path = leecher_folder.path().join("alice").join(path);
        assert_same_md5(&path, &text[range]);
    }
}

/// So nothing outside of `Tcp` depends on TCP
#[tokio::test]
async fn downloads_one_file_over_another_transport() {
    let (seeder_folder, leecher_folder) = (folder_with_alice(), folder());
    let network = Network::default();
    let (seeder, leecher) = (network.join(1), network.join(2));
    let addr = seeder.addr;
    let seeder = RunningLoop::start(open(&one_file(), config(&seeder_folder)), seeder);
    let leecher = RunningLoop::start(open(&one_file(), config(&leecher_folder)), leecher);
    download(seeder, addr, leecher).await;
    assert_same_md5(&leecher_folder.path().join(ALICE), &alice());
}

#[tokio::test]
async fn downloads_from_a_peer_that_dials_us() {
    let (seeder_folder, leecher_folder) = (folder_with_alice(), folder());
    let network = Network::default();
    let (seeder, leecher) = (network.join(1), network.join(2));
    let leecher_addr = leecher.addr;
    let seeder = RunningLoop::start(open(&one_file(), config(&seeder_folder)), seeder);
    let mut leecher = RunningLoop::start(open(&one_file(), config(&leecher_folder)), leecher);

    // This one says nothing, and that holds nobody up
    let silent = network.join(3);
    let _silent = silent.dial(leecher_addr).await.unwrap();
    seeder.find(leecher_addr).await;

    leecher.completes().await;
    leecher.stop().await;
    seeder.stop().await;
}

/// How long it takes until a client with this config and two others all have every piece.
/// The others know only that client, and not each other.
async fn time_with_two_others(limited: Config, folders: [TempDir; 2]) -> Duration {
    let network = Network::default();
    let node = network.join(1);
    let addr = node.addr;
    let started = Instant::now();
    let mut clients = vec![RunningLoop::start(open(&one_file(), limited), node)];
    for (number, folder) in [2, 3].into_iter().zip(&folders) {
        let torrent = open(&one_file(), config(folder));
        let client = RunningLoop::start(torrent, network.join(number));
        client.find(addr).await;
        clients.push(client);
    }
    for client in &mut clients {
        client.completes().await;
    }
    let elapsed = started.elapsed();
    for client in clients {
        client.stop().await;
    }
    elapsed
}

#[tokio::test(start_paused = true)]
async fn two_seeders_together_keep_to_the_total_download_limit() {
    let folder = folder();
    let mut config = config(&folder);
    // The first 70,000 bytes are free, and so is the last block, which has 16,384 at
    // most. The other 84,213 take 1.2 seconds.
    config.swarm.downloading.rates.total = at_most(TransferRate::from_bytes_per_second(70_000));
    let time = time_with_two_others(config, [folder_with_alice(), folder_with_alice()]).await;
    assert!(time >= SECOND, "{time:?}");
}

#[tokio::test(start_paused = true)]
async fn two_leechers_together_keep_to_the_total_upload_limit() {
    let seeder_folder = folder_with_alice();
    let mut config = config(&seeder_folder);
    // They take the text twice. The first 150,000 bytes are free, and so is the last
    // block, which has 16,384 at most. The other 174,810 take 1.2 seconds.
    config.swarm.uploading.rates.total = at_most(TransferRate::from_bytes_per_second(150_000));
    let time = time_with_two_others(config, [folder(), folder()]).await;
    assert!(time >= SECOND, "{time:?}");
}

#[tokio::test(start_paused = true)]
async fn a_limited_download_needs_no_tick() {
    let (seeder_folder, leecher_folder) = (folder_with_alice(), folder());
    let network = Network::default();
    let (seeder, node) = (network.join(1), network.join(2));
    let addr = seeder.addr;
    let seeder = RunningLoop::start(open(&one_file(), config(&seeder_folder)), seeder);
    let mut limited = config(&leecher_folder);
    limited.swarm.tick_interval = non_zero_duration(NEVER);
    // The first 65,536 bytes are free, and so is the last block, which has 16,384 at
    // most. The other 88,677 take 1.3 seconds.
    limited.swarm.downloading.rates.total = at_most(TransferRate::from_bytes_per_second(64 * 1024));
    let leecher = RunningLoop::start(open(&one_file(), limited), node);

    let started = Instant::now();
    download(seeder, addr, leecher).await;
    let time = started.elapsed();
    assert!(time >= SECOND, "{time:?}");
}

#[tokio::test]
async fn a_lost_peer_that_still_listens_is_dialed_again() {
    let folder = folder();
    let network = Network::default();
    let node = network.join(1);
    let mut config = config(&folder);
    config.swarm.connecting.first_redial = non_zero_duration(TICK);
    let mut client = RunningLoop::start(open(&one_file(), config), network.join(2));

    client.find(node.addr).await;
    drop(Peer::accept(&node).await);
    let mut peer = Peer::accept(&node).await;
    let requests = peer.offer_all().await;
    peer.deliver(&requests).await;

    client.completes().await;
    client.stop().await;
}

/// The DHT also finds us, once we are announced there.
#[tokio::test(start_paused = true)]
async fn our_own_address_makes_no_peer() {
    let folder = folder();
    let node = Network::default().join(1);
    let addr = node.addr;
    let client = RunningLoop::start(open(&one_file(), config(&folder)), node);

    client.find(addr).await;
    // Much longer than it takes to connect
    sleep(SECOND).await;

    assert_eq!(client.stats.borrow().connected_peers, 0);
    client.stop().await;
}

#[tokio::test]
async fn the_first_stats_are_what_is_on_disk() {
    let folder = folder();
    std::fs::write(folder.path().join(ALICE), &alice()[..100_000]).unwrap();
    let torrent = open(&one_file(), config(&folder));

    let first = torrent.stats();
    assert_eq!(first.total_pieces, 6);
    assert_eq!(first.completed_pieces, 3);
    assert_eq!(first.left, (ALICE_SIZE - 3 * PIECE_LENGTH) as u64);

    let mut client = RunningLoop::start(torrent, Network::default().join(1));
    soon(client.stats.changed()).await.unwrap();
    assert_eq!(*client.stats.borrow(), first);
    client.stop().await;
}

#[tokio::test]
async fn a_finished_download_seeds_without_peers() {
    let folder = folder_with_alice();
    let torrent = open(&one_file(), config(&folder));
    assert_eq!(torrent.stats().phase(), Phase::Seeding);

    let mut client = RunningLoop::start(torrent, Network::default().join(1));
    soon(client.stats.changed()).await.unwrap();
    let stats = client.stats.borrow().clone();
    assert_eq!(stats.phase(), Phase::Seeding);
    assert_eq!((stats.connected_peers, stats.left), (0, 0));
    client.stop().await;
}

/// A client with `config` gets everything from a peer.
async fn downloads_from_a_peer(config: Config) {
    let network = Network::default();
    let node = network.join(1);
    let mut client = RunningLoop::start(open(&one_file(), config), network.join(2));

    client.find(node.addr).await;
    let mut peer = Peer::accept(&node).await;
    let requests = peer.offer_all().await;
    peer.deliver(&requests).await;

    client.completes().await;
    client.stop().await;
}

#[tokio::test]
async fn seeding_is_published_without_a_tick() {
    let folder = folder();
    let mut config = config(&folder);
    config.swarm.tick_interval = NonZeroDuration::MAX;
    downloads_from_a_peer(config).await;
}

#[tokio::test]
async fn any_number_of_pieces_may_be_stored_at_the_same_time() {
    let folder = folder();
    let mut config = config(&folder);
    config.swarm.downloading.max_concurrent_stores = NonZeroUsize::MAX;
    downloads_from_a_peer(config).await;
}

#[tokio::test]
async fn any_number_of_connections_may_be_open() {
    let folder = folder();
    let mut config = config(&folder);
    config.swarm.connecting.max_connections = NonZeroUsize::MAX;
    downloads_from_a_peer(config).await;
}

#[tokio::test]
async fn the_last_blocks_of_a_peer_that_hangs_up_count() {
    let folder = folder();
    let network = Network::default();
    let node = network.join(1);
    let mut client = RunningLoop::start(open(&one_file(), config(&folder)), network.join(2));

    client.find(node.addr).await;
    let mut peer = Peer::accept(&node).await;
    let requests = peer.offer_all().await;
    peer.deliver(&requests).await;
    drop(peer);

    client.completes().await;
    client.stop().await;
    assert_same_md5(&folder.path().join(ALICE), &alice());
}

#[tokio::test]
async fn a_corrupt_piece_is_downloaded_again() {
    let folder = folder();
    let network = Network::default();
    let node = network.join(1);
    let mut client = RunningLoop::start(open(&one_file(), config(&folder)), network.join(2));

    client.find(node.addr).await;
    let mut peer = Peer::accept(&node).await;
    let requests = peer.offer_all().await;
    let (first, others) = requests.split_first().unwrap();
    peer.send(Message::Block {
        piece: first.piece,
        offset: first.offset,
        data: vec![0; first.length as usize].into(),
    })
    .await;
    peer.deliver(others).await;
    let again = peer.requests(1).await;
    assert_eq!(again[0].piece, first.piece);
    let rest = peer.requests(1).await;
    peer.deliver(&[again, rest].concat()).await;

    client.completes().await;
    client.stop().await;
    assert_same_md5(&folder.path().join(ALICE), &alice());
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_dials_us_has_to_shake_hands_in_time() {
    let folder = folder();
    let network = Network::default();
    let node = network.join(1);
    let addr = node.addr;
    let config = config(&folder);
    let limit = config.swarm.connecting.connect_timeout;
    let client = RunningLoop::start(open(&one_file(), config), node);

    let mut silent = network.join(2).dial(addr).await.unwrap();
    let dialed = Instant::now();
    let mut received = Vec::new();
    let hung_up = timeout(limit + SECOND, silent.read_to_end(&mut received));
    hung_up.await.expect("the client still waits").unwrap();

    assert!(dialed.elapsed() >= limit, "after {:?}", dialed.elapsed());
    client.stop().await;
}

/// A seeder with room for `max` connections, and the address to dial it at
fn crowded(folder: &TempDir, network: &Network, max: usize) -> (RunningLoop<Node>, SocketAddr) {
    let node = network.join(1);
    let addr = node.addr;
    let mut config = config(folder);
    config.swarm.connecting.max_connections = NonZeroUsize::new(max).unwrap();
    let client = RunningLoop::start(open(&one_file(), config), node);
    (client, addr)
}

/// The client at `addr` hangs up on `node`, without waiting for its handshake.
async fn assert_refused(node: &Node, addr: SocketAddr) {
    let mut stream = node.dial(addr).await.unwrap();
    let mut received = Vec::new();
    let hung_up = timeout(SECOND, stream.read_to_end(&mut received));
    hung_up.await.expect("the client let it in").unwrap();
    assert_eq!(received, b"");
}

#[tokio::test(start_paused = true)]
async fn one_peer_too_many_is_refused_and_the_others_are_served() {
    let folder = folder_with_alice();
    let network = Network::default();
    let (client, addr) = crowded(&folder, &network, 2);
    let mut peers = [
        Peer::dial(&network.join(2), addr).await,
        Peer::dial(&network.join(3), addr).await,
    ];

    assert_refused(&network.join(4), addr).await;

    for peer in &mut peers {
        peer.send(Message::Interested).await;
        while peer.received().await != Message::Unchoke {}
        let block = WireRange::new(0, 0, 16 * 1024);
        peer.send(Message::Request(block)).await;
        assert!(matches!(peer.received().await, Message::Block { .. }));
    }
    client.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_leaves_makes_room_for_another() {
    let folder = folder_with_alice();
    let network = Network::default();
    let (mut client, addr) = crowded(&folder, &network, 1);
    let first = Peer::dial(&network.join(2), addr).await;
    assert_refused(&network.join(3), addr).await;

    drop(first);
    let left = client.stats.wait_for(|stats| stats.connected_peers == 0);
    soon(left).await.unwrap();

    let mut next = Peer::dial(&network.join(3), addr).await;
    assert!(matches!(next.received().await, Message::Bitfield(_)));
    client.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_seeder_hangs_up_on_another_to_make_room() {
    let folder = folder_with_alice();
    let network = Network::default();
    let (client, addr) = crowded(&folder, &network, 1);

    let mut seeder = Peer::dial(&network.join(2), addr).await;
    seeder.has_all().await;
    seeder.is_left().await;

    Peer::dial(&network.join(3), addr).await;
    client.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_peer_takes_up_room_until_its_handshake_fails() {
    let folder = folder_with_alice();
    let network = Network::default();
    let (client, addr) = crowded(&folder, &network, 1);
    let mut silent = network.join(2).dial(addr).await.unwrap();
    assert_refused(&network.join(3), addr).await;

    let mut received = Vec::new();
    let connect_timeout = ConnectConfig::default().connect_timeout;
    let hung_up = timeout(connect_timeout + SECOND, silent.read_to_end(&mut received));
    hung_up.await.expect("the client still waits").unwrap();

    Peer::dial(&network.join(3), addr).await;
    client.stop().await;
}

#[tokio::test(start_paused = true)]
async fn a_dial_waits_for_room() {
    let folder = folder();
    let network = Network::default();
    let (us, found) = (network.join(1), network.join(2));
    let addr = us.addr;
    let mut config = config(&folder);
    config.swarm.connecting.max_connections = NonZeroUsize::MIN;
    // An address that fails once is not dialed again
    config.swarm.connecting.max_failed_dials = NonZeroU32::MIN;
    let connect_timeout = config.swarm.connecting.connect_timeout;
    let client = RunningLoop::start(open(&one_file(), config), us);

    let first = Peer::dial(&network.join(3), addr).await;
    client.find(found.addr).await;
    let dialed = timeout(2 * connect_timeout, found.accept()).await;
    assert!(dialed.is_err(), "it is dialed at once");

    drop(first);
    let _second = Peer::accept(&found).await;
    assert_refused(&network.join(3), addr).await;
    client.stop().await;
}

/// What a peer says, and then how reading goes on
struct Script {
    words: Cursor<Vec<u8>>,
    rest: Rest,
}

enum Rest {
    Silence,
    Panic,
}

impl AsyncRead for Script {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.words.position() < self.words.get_ref().len() as u64 {
            return Pin::new(&mut self.words).poll_read(context, buf);
        }
        match self.rest {
            // Nothing wakes it. The time limits of the client end the wait.
            Rest::Silence => Poll::Pending,
            Rest::Panic => panic!("this is part of the test"),
        }
    }
}

/// How each dial goes
enum Dial {
    /// It takes this long. Then the peer says nothing.
    SilentAfter(Duration),
    Panics,
    /// The peer shakes hands, and then the session panics
    PanicsInSession,
}

/// A transport on which nobody dials us, and where what we send is lost
struct Dialer {
    dial: Dial,
    dialed: UnboundedSender<SocketAddr>,
}

impl Transport for Dialer {
    type Incoming = Join<Script, Sink>;
    type Stream = Join<Script, Sink>;

    async fn dial(&self, addr: SocketAddr) -> io::Result<Self::Stream> {
        self.dialed.send(addr).unwrap();
        let mut words = Vec::new();
        let rest = match self.dial {
            Dial::SilentAfter(time) => {
                sleep(time).await;
                Rest::Silence
            }
            Dial::Panics => panic!("this is part of the test"),
            Dial::PanicsInSession => {
                Peer::handshake().encode(&mut words).await.unwrap();
                Rest::Panic
            }
        };
        let words = Cursor::new(words);
        Ok(join(Script { words, rest }, sink()))
    }

    async fn accept(&self) -> io::Result<(Self::Incoming, SocketAddr)> {
        std::future::pending().await
    }

    async fn complete(&self, incoming: Self::Incoming) -> io::Result<Self::Stream> {
        Ok(incoming)
    }
}

/// The client dials an address again by itself, after a connection that goes like
/// `dial` has failed in less than `time`.
async fn is_dialed_again(dial: Dial, time: Duration) {
    let folder = folder();
    let (dialed, mut dials) = mpsc::unbounded_channel();
    let config = config(&folder);
    let first_redial = config.swarm.connecting.first_redial.get();
    let client = RunningLoop::start(open(&one_file(), config), Dialer { dial, dialed });
    let addr = SocketAddr::from(([10, 0, 0, 1], 6881));

    client.find(addr).await;
    assert_eq!(soon(dials.recv()).await, Some(addr));
    let first = Instant::now();
    let second = timeout(first_redial + time, dials.recv()).await;
    assert_eq!(second.expect("it is not dialed again"), Some(addr));
    assert!(first.elapsed() >= first_redial);

    let stats = client.stop().await;
    assert_eq!(stats.connected_peers, 0);
}

/// Just over the time that connecting may take in all
const TOO_LONG: Duration = Duration::from_secs(11);

#[tokio::test(start_paused = true)]
async fn an_address_is_dialed_again_when_a_dial_never_ends() {
    is_dialed_again(Dial::SilentAfter(NEVER), TOO_LONG).await;
}

#[tokio::test(start_paused = true)]
async fn an_address_that_never_answers_is_dialed_again() {
    is_dialed_again(Dial::SilentAfter(Duration::ZERO), TOO_LONG).await;
}

#[tokio::test(start_paused = true)]
async fn the_dial_and_the_handshake_share_one_time_limit() {
    is_dialed_again(Dial::SilentAfter(6 * SECOND), TOO_LONG).await;
}

#[tokio::test(start_paused = true)]
async fn an_address_is_dialed_again_after_a_panic_in_dial() {
    is_dialed_again(Dial::Panics, SECOND).await;
}

#[tokio::test(start_paused = true)]
async fn an_address_is_dialed_again_after_a_panic_in_the_session() {
    is_dialed_again(Dial::PanicsInSession, SECOND).await;
}

/// How accepting fails
enum Failure {
    Error,
    Panic,
}

/// A node that can't accept at first
struct Flaky {
    node: Node,
    fail: Failure,
    failures_left: AtomicUsize,
    /// When `accept` was called
    calls: Arc<Mutex<Vec<Instant>>>,
}

impl Transport for Flaky {
    type Incoming = DuplexStream;
    type Stream = DuplexStream;

    async fn dial(&self, addr: SocketAddr) -> io::Result<DuplexStream> {
        self.node.dial(addr).await
    }

    async fn accept(&self) -> io::Result<Dialed> {
        self.calls.lock().unwrap().push(Instant::now());
        let one_less = |left: usize| left.checked_sub(1);
        let order = Ordering::Relaxed;
        match self.failures_left.try_update(order, order, one_less) {
            Ok(_) => match self.fail {
                Failure::Error => Err(io::Error::other("this is part of the test")),
                Failure::Panic => panic!("this is part of the test"),
            },
            Err(_) => self.node.accept().await,
        }
    }

    async fn complete(&self, incoming: DuplexStream) -> io::Result<DuplexStream> {
        self.node.complete(incoming).await
    }
}

/// Accepting goes on when it failed with `fail`, but not at once.
async fn accepts_after(fail: Failure) {
    let folder = folder_with_alice();
    let network = Network::default();
    let node = network.join(1);
    let addr = node.addr;
    let calls = Arc::default();
    let transport = Flaky {
        node,
        fail,
        failures_left: AtomicUsize::new(3),
        calls: Arc::clone(&calls),
    };
    let mut config = config(&folder);
    config.network.accept_retry = non_zero_duration(2 * SECOND);
    let client = RunningLoop::start(open(&one_file(), config), transport);

    let mut peer = Peer::dial(&network.join(2), addr).await;

    assert!(matches!(peer.received().await, Message::Bitfield(_)));
    let calls = std::mem::take(&mut *calls.lock().unwrap());
    let waits: Vec<_> = calls.windows(2).map(|calls| calls[1] - calls[0]).collect();
    assert!(waits.len() >= 3);
    assert!(
        waits[..3].iter().all(|wait| *wait >= 2 * SECOND),
        "waited {waits:?}"
    );
    client.stop().await;
}

#[tokio::test(start_paused = true)]
async fn accepting_goes_on_after_an_error() {
    accepts_after(Failure::Error).await;
}

#[tokio::test(start_paused = true)]
async fn accepting_goes_on_after_a_panic() {
    accepts_after(Failure::Panic).await;
}

/// A node that waits for a byte from everyone who dials it. The byte says how that
/// goes on.
struct Greeted(Node);

const WELCOME: u8 = 1;
const REFUSED: u8 = 2;
const PANICS: u8 = 3;

impl Transport for Greeted {
    type Incoming = DuplexStream;
    type Stream = DuplexStream;

    async fn dial(&self, addr: SocketAddr) -> io::Result<DuplexStream> {
        self.0.dial(addr).await
    }

    async fn accept(&self) -> io::Result<Dialed> {
        self.0.accept().await
    }

    async fn complete(&self, mut incoming: DuplexStream) -> io::Result<DuplexStream> {
        match incoming.read_u8().await? {
            WELCOME => Ok(incoming),
            PANICS => panic!("this is part of the test"),
            _ => Err(io::Error::other("this is part of the test")),
        }
    }
}

/// A seeder that is [`Greeted`], and that others dial
struct Greeter {
    network: Network,
    addr: SocketAddr,
    client: RunningLoop<Greeted>,
}

impl Greeter {
    fn start(folder: &TempDir, connect_timeout: Duration) -> Self {
        let network = Network::default();
        let node = network.join(1);
        let addr = node.addr;
        let mut config = config(folder);
        config.swarm.connecting.connect_timeout = connect_timeout;
        let client = RunningLoop::start(open(&one_file(), config), Greeted(node));
        Self {
            network,
            addr,
            client,
        }
    }

    /// Dials it, and sends nothing yet.
    async fn dial(&self) -> DuplexStream {
        self.network.join(2).dial(self.addr).await.unwrap()
    }

    /// Fails unless another peer can connect in less than `limit`.
    async fn serves_others_within(&self, limit: Duration) {
        let connecting = async {
            let mut stream = self.dial().await;
            stream.write_u8(WELCOME).await.unwrap();
            let handshaken = initiate(stream, &Peer::handshake()).await.unwrap();
            let first = Peer::new(handshaken).received().await;
            assert!(matches!(first, Message::Bitfield(_)));
        };
        let connected = timeout(limit, connecting).await;
        connected.expect("the others hold it up");
    }
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_is_never_ready_to_talk_holds_up_nobody() {
    let folder = folder_with_alice();
    let limit = 10 * SECOND;
    let greeter = Greeter::start(&folder, limit);
    let dialed = Instant::now();
    let silent = greeter.dial().await;
    let mut slow = greeter.dial().await;

    greeter.serves_others_within(SECOND).await;

    // It is ready after a while, but then doesn't shake hands
    sleep(limit / 2).await;
    slow.write_u8(WELCOME).await.unwrap();
    for mut stream in [silent, slow] {
        let mut received = Vec::new();
        let hung_up = timeout(limit, stream.read_to_end(&mut received));
        hung_up.await.expect("the client still waits").unwrap();
        let waited = dialed.elapsed();
        assert!((limit..limit + SECOND).contains(&waited), "{waited:?}");
    }
    greeter.client.stop().await;
}

/// `byte` ends the connection that it is sent on, and nobody else notices.
async fn ends_only_its_connection(byte: u8) {
    let folder = folder_with_alice();
    let greeter = Greeter::start(&folder, 10 * SECOND);
    let mut stream = greeter.dial().await;
    stream.write_u8(byte).await.unwrap();

    let accept_retry = NetworkConfig::default().accept_retry.get();
    greeter.serves_others_within(accept_retry).await;

    let mut received = Vec::new();
    soon(stream.read_to_end(&mut received)).await.unwrap();
    assert_eq!(received, b"");
    greeter.client.stop().await;
}

#[tokio::test(start_paused = true)]
async fn an_error_before_a_peer_is_ready_doesnt_pause_accepting() {
    ends_only_its_connection(REFUSED).await;
}

#[tokio::test(start_paused = true)]
async fn a_panic_before_a_peer_is_ready_doesnt_pause_accepting() {
    ends_only_its_connection(PANICS).await;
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

#[tokio::test(start_paused = true)]
async fn blocks_that_wait_when_a_tick_is_late_came_in_time() {
    let folder = folder();
    let network = Network::default();
    let node = network.join(1);
    let mut config = Config::new(folder.path().into());
    // So that the client has no other reason to send something
    config.swarm.connecting.keep_alive_interval = NEVER;
    let stall_timeout = config.swarm.downloading.stall_timeout;
    let torrent = open(&one_file(), config);
    let (stats, _) = watch::channel(torrent.stats());
    let (found, found_rx) = mpsc::channel(1);
    let transport = Arc::new(network.join(2));
    let mut running = pin!(run_without_sources(
        torrent,
        transport,
        found_rx,
        stats,
        CancellationToken::new()
    ));

    found.send(node.addr).await.unwrap();
    let (mut peer, requests) = meanwhile(running.as_mut(), async {
        let mut peer = Peer::accept(&node).await;
        let requests = peer.offer_all().await;
        (peer, requests)
    })
    .await;

    // Several times, because it may be luck. The last piece stays out of it: once
    // a piece is stored, the client has something to say.
    for block in requests.chunks(2).map(|piece| piece[0]).take(5) {
        peer.deliver(&[block]).await;
        sleep(stall_timeout + SECOND).await;
        let answer = timeout(3 * SECOND, peer.messages.next());
        let answer = meanwhile(running.as_mut(), answer).await;
        assert!(answer.is_err(), "the client sent {answer:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn missed_ticks_are_not_made_up_for() {
    let folder = folder();
    let torrent = open(&one_file(), Config::new(folder.path().into()));
    let (stats, mut published) = watch::channel(torrent.stats());
    let (_, found) = mpsc::channel(1);
    let transport = Arc::new(Network::default().join(1));
    let stop = CancellationToken::new();
    let mut running = pin!(run_without_sources(torrent, transport, found, stats, stop));

    let changed = meanwhile(running.as_mut(), published.changed());
    changed.await.unwrap();
    sleep(10 * SECOND + SECOND / 2).await;
    let late = Instant::now();
    let changed = meanwhile(running.as_mut(), published.changed());
    changed.await.unwrap();
    assert_eq!(late.elapsed(), Duration::ZERO);
    let changed = meanwhile(running.as_mut(), published.changed());
    changed.await.unwrap();
    assert!(late.elapsed() >= SECOND, "after {:?}", late.elapsed());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ticks_go_on_while_events_never_stop() {
    // So many pieces that the client needs longer for a bitfield than the peers
    const TOTAL_PIECES: usize = 10_000;
    let mut metainfo = one_file();
    metainfo.info.piece_length = 1;
    metainfo.info.piece_hashes = vec![Sha1([0; 20]); TOTAL_PIECES];
    metainfo.info.files = vec![FileEntry {
        path: ALICE.into(),
        size: TOTAL_PIECES,
        md5sum: None,
    }];
    let folder = folder();
    let network = Network::default();
    let node = network.join(1);
    let addr = node.addr;
    let mut client = RunningLoop::start(open(&metainfo, config(&folder)), node);

    let mut flood = JoinSet::new();
    for number in 2..6 {
        let mut peer = Peer::dial(&network.join(number), addr).await;
        flood.spawn(async move {
            let bitfield = Message::Bitfield(BitSet::from_bytes(&[0xff; TOTAL_PIECES / 8]));
            while peer.messages.send(bitfield.clone()).await.is_ok() {}
        });
    }
    let connected = client.stats.wait_for(|stats| stats.connected_peers == 4);
    soon(connected).await.unwrap();

    for _ in 0..3 {
        soon(client.stats.changed()).await.unwrap();
    }
    client.stop().await;
}

impl SlowDisk {
    /// A client that got every block from a peer, and that waits for this disk with
    /// all of its pieces. The peer stays connected.
    async fn holds_up(&self, metainfo: &Metainfo, config: Config) -> (RunningLoop<Node>, Peer) {
        let network = Network::default();
        let node = network.join(1);
        let mut client = RunningLoop::start(open(metainfo, config), network.join(2));
        client.find(node.addr).await;
        let mut peer = Peer::accept(&node).await;
        let requests = peer.offer_all().await;
        peer.deliver(&requests).await;
        client.has_downloaded(ALICE_SIZE).await;
        // Until the client has done all it can
        sleep(5 * TICK).await;
        assert_eq!(client.stats.borrow().completed_pieces, 0);
        (client, peer)
    }
}

#[test]
fn stopping_waits_for_the_complete_pieces() {
    with_one_blocking_thread(async {
        let folder = folder();
        let disk = SlowDisk::occupy().await;
        let mut config = config(&folder);
        config.swarm.downloading.max_concurrent_stores = NonZeroUsize::MIN;
        let (mut client, _peer) = disk.holds_up(&one_file(), config).await;

        client.stop.cancel();
        let ended = timeout(10 * TICK, &mut client.running).await;
        assert!(ended.is_err(), "ended before the pieces were written");

        drop(disk);
        let stats = client.stop().await;
        assert_eq!((stats.completed_pieces, stats.left), (6, 0));
        assert_same_md5(&folder.path().join(ALICE), &alice());
    });
}

#[test]
fn only_so_many_pieces_are_stored_at_the_same_time() {
    with_one_blocking_thread(async {
        let folder = folder();
        let disk = SlowDisk::occupy().await;
        let two = NonZeroUsize::new(2).unwrap();
        let mut config = config(&folder);
        config.swarm.downloading.max_concurrent_stores = two;
        let (mut client, _peer) = disk.holds_up(&one_file(), config).await;

        // Such as the read of an upload. It waits for no more than two pieces.
        let read = SlowDisk::queue();
        drop(disk);
        let read = soon(read).await.unwrap();
        assert_eq!(pieces_on_disk(&folder).len(), 2);

        drop(read);
        client.completes().await;
        client.stop().await;
    });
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

#[test]
fn a_piece_that_cant_be_written_ends_the_client() {
    with_one_blocking_thread(async {
        let log = Log::start();
        let folder = TempDir::with_read_only_part("event-loop");
        let disk = SlowDisk::occupy().await;
        let mut config = config(&folder);
        config.swarm.downloading.max_concurrent_stores = NonZeroUsize::MIN;
        let (client, mut peer) = disk.holds_up(&three_files(), config).await;

        // The disk gets to one piece, and then it hangs
        let hanging = SlowDisk::queue();
        drop(disk);
        let (result, stats) = client.ends().await;

        assert_failed(result, &folder);
        assert_eq!(log.levels_of(&cant_store(0, &folder)), [Level::Error]);
        assert_eq!(stats.completed_pieces, 0);
        peer.is_left().await;

        // The pieces that waited are not written later either
        drop(hanging);
        sleep(5 * TICK).await;
        let part3 = std::fs::read(folder.path().join("alice/part3.txt")).unwrap();
        assert!(part3.iter().all(|byte| *byte == 0), "a piece was written");
    });
}

#[test]
fn a_write_that_fails_after_the_stop_is_returned() {
    with_one_blocking_thread(async {
        let log = Log::start();
        let folder = TempDir::with_read_only_part("event-loop");
        let disk = SlowDisk::occupy().await;
        let mut config = config(&folder);
        config.swarm.downloading.max_concurrent_stores = NonZeroUsize::MIN;
        let (client, mut peer) = disk.holds_up(&three_files(), config).await;

        client.stop.cancel();
        // So the client has noticed
        peer.is_left().await;
        drop(disk);
        let (result, stats) = client.ends().await;

        assert_failed(result, &folder);
        for piece in [0, 1] {
            let levels = log.levels_of(&cant_store(piece, &folder));
            assert_eq!(levels, [Level::Error], "piece {piece}");
        }
        // The pieces that are not in that file are written
        assert_eq!(stats.completed_pieces, 4);
        let part3 = folder.path().join("alice/part3.txt");
        assert_same_md5(&part3, &alice()[140_000..]);
    });
}

#[test]
fn dropping_it_leaves_no_piece_for_later() {
    with_one_blocking_thread(async {
        let folder = folder();
        let disk = SlowDisk::occupy().await;
        let two = NonZeroUsize::new(2).unwrap();
        let mut config = config(&folder);
        config.swarm.downloading.max_concurrent_stores = two;
        let (mut client, mut peer) = disk.holds_up(&one_file(), config).await;

        client.running.abort();
        assert!(soon(&mut client.running).await.unwrap_err().is_cancelled());
        peer.is_left().await;
        // Behind the two pieces that wait for the thread
        let after = SlowDisk::queue();
        drop(disk);
        let _after = soon(after).await.unwrap();
        assert_eq!(pieces_on_disk(&folder), Vec::<usize>::new());
    });
}

#[tokio::test(start_paused = true)]
async fn blocks_that_wait_when_it_stops_are_stored() {
    let folder = folder();
    let network = Network::default();
    let node = network.join(1);
    let mut config = config(&folder);
    // A tick would handle all that waits, before the client looks at `stop`
    config.swarm.tick_interval = non_zero_duration(NEVER);
    let torrent = open(&one_file(), config);
    let (stats, published) = watch::channel(torrent.stats());
    let (found, found_rx) = mpsc::channel(1);
    let transport = Arc::new(network.join(2));
    let stop = CancellationToken::new();
    let mut running = pin!(run_without_sources(
        torrent,
        transport,
        found_rx,
        stats,
        stop.clone()
    ));

    found.send(node.addr).await.unwrap();
    let (mut peer, requests) = meanwhile(running.as_mut(), async {
        let mut peer = Peer::accept(&node).await;
        let requests = peer.offer_all().await;
        (peer, requests)
    })
    .await;
    // Enough before the blocks that the client looks at `stop` first
    let before = 100;
    // The end of the session is an event too. If one finds no room, the session still
    // waits for that at `stop`, and the blocks behind it are lost.
    let events = before + requests.len() + 1;
    assert!(events <= EVENTS_BUFFER, "no room for {events} events");
    for _ in 0..before {
        peer.send(Message::Interested).await;
    }
    peer.deliver(&requests).await;
    // The session is over by then, so waiting for its end is not what saves the blocks
    drop(peer);
    // Until all of it is in the queue
    sleep(SECOND).await;
    assert_eq!(published.borrow().download.bytes, 0);

    stop.cancel();
    soon(running).await.unwrap();

    assert_eq!(published.borrow().completed_pieces, 6);
    assert_same_md5(&folder.path().join(ALICE), &alice());
}

#[tokio::test]
async fn stopping_doesnt_wait_for_busy_peers() {
    let folder = folder_with_alice();
    let network = Network::default();
    let node = network.join(1);
    let addr = node.addr;
    let torrent = open(&one_file(), config(&folder));
    let (stats, mut published) = watch::channel(torrent.stats());
    let (_found, found) = mpsc::channel(1);
    let stop = CancellationToken::new();
    let mut running = pin!(run_without_sources(
        torrent,
        Arc::new(node),
        found,
        stats,
        stop.clone()
    ));

    let mut peers = Vec::new();
    for number in 2..5 {
        let node = network.join(number);
        let connecting = async {
            let mut peer = Peer::dial(&node, addr).await;
            peer.send(Message::Interested).await;
            while peer.received().await != Message::Unchoke {}
            peer
        };
        peers.push(meanwhile(running.as_mut(), connecting).await);
    }
    // The connections to these have room for 8 of the blocks, and their sessions have the
    // other 4
    const BLOCK: u32 = 30 * 1024;
    let (busy, uploading) = peers.split_first_mut().unwrap();
    for peer in &mut *uploading {
        for index in 0..12 {
            let block = WireRange::new(index % 5, index, BLOCK);
            peer.send(Message::Request(block)).await;
        }
    }
    let sent = async {
        let uploaded = (2 * 8 * BLOCK) as u64;
        let sent = published.wait_for(|stats| stats.upload.bytes == uploaded);
        soon(sent).await.unwrap();
        sleep(5 * TICK).await;
    };
    meanwhile(running.as_mut(), sent).await;
    // From here on, nobody handles events. The first peer sends more than fit in
    // the queue.
    for _ in 0..2 * EVENTS_BUFFER {
        busy.send(Message::Interested).await;
    }
    sleep(5 * TICK).await;
    // The sessions of the others have uploads to report, and no room for that
    for peer in uploading {
        for _ in 0..12 {
            assert!(matches!(peer.received().await, Message::Block { .. }));
        }
    }

    stop.cancel();
    soon(running).await.unwrap();

    let stats = published.borrow();
    assert_eq!(stats.connected_peers, 0);
    assert_eq!(stats.upload.bytes, (2 * 12 * BLOCK) as u64);
}

#[tokio::test]
async fn a_block_that_cannot_be_read_does_not_end_the_session() {
    let folder = folder_with_alice();
    let network = Network::default();
    let node = network.join(1);
    let addr = node.addr;
    let client = RunningLoop::start(open(&one_file(), config(&folder)), node);
    let mut peer = Peer::dial(&network.join(2), addr).await;
    peer.send(Message::Interested).await;
    while peer.received().await != Message::Unchoke {}

    // Only the first piece is left
    let file = File::options().write(true).open(folder.path().join(ALICE));
    file.unwrap().set_len(PIECE_LENGTH as u64).unwrap();
    // More than are read at once
    for offset in 0..10 {
        let gone = WireRange::new(1, offset, 1000);
        peer.send(Message::Request(gone)).await;
    }
    let there = WireRange::new(0, 0, 1000);
    peer.send(Message::Request(there)).await;
    let block = Message::Block {
        piece: 0,
        offset: 0,
        data: alice()[..1000].to_vec().into(),
    };
    assert_eq!(peer.received().await, block);

    let stats = client.stop().await;
    assert_eq!(stats.upload.bytes, 1000);
}

/// A client with a session and with two unfinished handshakes: one with a peer that
/// it dialed, and one with a peer that dialed it. Also returns the peers' ends.
async fn busy_client(folder: &TempDir) -> (RunningLoop<Node>, Peer, [DuplexStream; 2]) {
    let network = Network::default();
    let node = network.join(1);
    let addr = node.addr;
    let mut config = config(folder);
    config.swarm.connecting.connect_timeout = NEVER;
    let mut client = RunningLoop::start(open(&one_file(), config), node);

    let (other, silent) = (network.join(2), network.join(3));
    let dialed_us = silent.dial(addr).await.unwrap();
    client.find(silent.addr).await;
    let (dialed, _) = soon(silent.accept()).await.unwrap();
    let peer = Peer::dial(&other, addr).await;
    let connected = client.stats.wait_for(|stats| stats.connected_peers == 1);
    soon(connected).await.unwrap();
    (client, peer, [dialed_us, dialed])
}

async fn assert_hung_up(mut peer: Peer, silent: [DuplexStream; 2]) {
    peer.is_left().await;
    for mut stream in silent {
        let mut received = Vec::new();
        soon(stream.read_to_end(&mut received)).await.unwrap();
    }
}

#[tokio::test]
async fn stopping_ends_sessions_and_handshakes() {
    let folder = folder();
    let (client, peer, silent) = busy_client(&folder).await;
    client.stop().await;
    assert_hung_up(peer, silent).await;
}

/// A [`Node`] whose dials never end
struct Unreachable {
    node: Node,
    dialed: UnboundedSender<SocketAddr>,
}

impl Transport for Unreachable {
    type Incoming = DuplexStream;
    type Stream = DuplexStream;

    async fn dial(&self, addr: SocketAddr) -> io::Result<DuplexStream> {
        self.dialed.send(addr).unwrap();
        std::future::pending().await
    }

    async fn accept(&self) -> io::Result<Dialed> {
        self.node.accept().await
    }

    async fn complete(&self, incoming: DuplexStream) -> io::Result<DuplexStream> {
        self.node.complete(incoming).await
    }
}

#[tokio::test(start_paused = true)]
async fn a_hang_up_ends_a_dial_and_a_handshake() {
    let folder = folder();
    let network = Network::default();
    let (node, silent) = (network.join(1), network.join(2));
    let addr = node.addr;
    let (dialed, mut dials) = mpsc::unbounded_channel();
    let transport = Unreachable { node, dialed };
    let client = RunningLoop::start(open(&one_file(), config(&folder)), transport);
    let mut dialed_us = silent.dial(addr).await.unwrap();
    client.find(silent.addr).await;
    assert_eq!(soon(dials.recv()).await, Some(silent.addr));
    // Until the client has accepted the other one
    sleep(SECOND).await;

    let stopping = Instant::now();
    client.stop().await;
    let mut received = Vec::new();
    soon(dialed_us.read_to_end(&mut received)).await.unwrap();
    // Less than what is left of the time to connect
    let waited = stopping.elapsed();
    assert!(waited < SECOND, "{waited:?}");
}

#[tokio::test(start_paused = true)]
async fn stopping_dials_nobody_in_the_place_of_a_peer() {
    let folder = folder();
    let network = Network::default();
    let (node, other) = (network.join(1), network.join(2));
    let mut config = config(&folder);
    config.swarm.connecting.max_peers = NonZeroUsize::MIN;
    let client = RunningLoop::start(open(&one_file(), config), network.join(3));

    client.find(node.addr).await;
    let mut peer = Peer::accept(&node).await;
    client.find(other.addr).await;
    // Until the client knows the address
    sleep(SECOND).await;

    // Fails if a dial goes on after it
    client.stop().await;
    peer.is_left().await;
}

#[tokio::test]
async fn dropping_it_ends_everything() {
    let folder = folder();
    let (client, peer, silent) = busy_client(&folder).await;
    client.running.abort();
    assert_hung_up(peer, silent).await;
    // The tasks that dial and accept have the others
    soon(async {
        while Arc::strong_count(&client.transport) > 1 {
            sleep(TICK).await;
        }
    })
    .await;
}

#[tokio::test]
async fn dropping_it_ends_the_search() {
    let folder = folder();
    let torrent = open(&one_file(), config(&folder));
    let (client, mut searches) = RunningLoop::with_dht(torrent, Network::default().join(1));
    let search = soon(searches.recv()).await.unwrap();

    client.running.abort();
    soon(async {
        while !search.is_closed() {
            sleep(TICK).await;
        }
    })
    .await;
}

#[tokio::test(start_paused = true)]
async fn announces_at_the_start_and_after_the_interval() {
    let folder = folder();
    let [tracker] = trackers();
    let mut config = config(&folder);
    config.swarm.tick_interval = non_zero_duration(SECOND);
    config.swarm.announcing.first_retry = non_zero_duration(SECOND);
    let node = Network::default().join(1);
    let torrent = open(&one_file(), config);
    let started = Instant::now();
    let (client, mut announces) = RunningLoop::with_trackers(torrent, node, vec![vec![tracker]]);

    let first = soon(announces.recv()).await.unwrap();
    assert!(started.elapsed() < SECOND, "it waited for a tick");
    assert_eq!(first.tracker, tracker);
    assert_eq!(first.event, Some(AnnounceEvent::Started));
    assert_eq!(first.progress.left, ALICE_SIZE as u64);
    let answered = Instant::now();
    let response = AnnounceResponse {
        interval: 5 * SECOND,
        ..AnnounceResponse::default()
    };
    first.reply.send(Ok(response)).unwrap();

    let second = soon(announces.recv()).await.unwrap();
    assert!(answered.elapsed() >= 5 * SECOND, "it came early");
    assert_eq!((second.tracker, second.event), (tracker, None));

    client.stop.cancel();
    let last = soon(announces.recv()).await.unwrap();
    last.reply.send(Ok(answer(None))).unwrap();
    client.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stopping_waits_until_the_trackers_are_told() {
    let log = Log::start();
    let folder = folder();
    let [a, b] = trackers();
    let node = Network::default().join(1);
    let torrent = open(&one_file(), config(&folder));
    let groups = vec![vec![a], vec![b]];
    let (mut client, mut announces) = RunningLoop::with_trackers(torrent, node, groups);
    let tokens = [b"for a", b"for b"].map(|token| Some(TrackerToken(token.to_vec())));
    for token in &tokens {
        let first = soon(announces.recv()).await.unwrap();
        first.reply.send(Ok(answer(token.clone()))).unwrap();
    }
    // Until the client knows the answers
    sleep(SECOND).await;

    client.stop.cancel();
    let [last_of_a, last_of_b] = [
        soon(announces.recv()).await.unwrap(),
        soon(announces.recv()).await.unwrap(),
    ];
    for (last, tracker, token) in [(&last_of_a, a, &tokens[0]), (&last_of_b, b, &tokens[1])] {
        assert_eq!(last.tracker, tracker);
        assert_eq!(last.event, Some(AnnounceEvent::Stopped));
        assert_eq!(last.token, *token);
    }

    last_of_a.reply.send(Ok(answer(None))).unwrap();
    let ended = timeout(SECOND, &mut client.running).await;
    assert!(ended.is_err(), "one tracker has not answered");
    let failure = "this failure at the end";
    last_of_b.reply.send(Err(anyhow!(failure))).unwrap();
    client.stop().await;
    assert_eq!(log.levels_of(failure), [Level::Error]);
}

#[tokio::test(start_paused = true)]
async fn an_answer_that_is_there_when_it_stops_still_counts() {
    let folder = folder();
    let [tracker] = trackers();
    let node = Network::default().join(1);
    let torrent = open(&one_file(), config(&folder));
    let (client, mut announces) = RunningLoop::with_trackers(torrent, node, vec![vec![tracker]]);
    let first = soon(announces.recv()).await.unwrap();
    let token = Some(TrackerToken(b"abc".to_vec()));

    // No `await` between the two. The loop runs first, and the task of the announce then
    // finds both the answer and that it has to end.
    client.stop.cancel();
    first.reply.send(Ok(answer(token.clone()))).unwrap();

    let last = soon(announces.recv()).await.expect("it was not told");
    assert_eq!(
        (last.event, last.token),
        (Some(AnnounceEvent::Stopped), token)
    );
    last.reply.send(Ok(answer(None))).unwrap();
    client.stop().await;
}

#[tokio::test(start_paused = true)]
async fn stopping_does_not_wait_for_a_tracker_that_never_answers() {
    let folder = folder();
    let [tracker] = trackers();
    let node = Network::default().join(1);
    let torrent = open(&one_file(), config(&folder));
    let (client, mut announces) = RunningLoop::with_trackers(torrent, node, vec![vec![tracker]]);
    let _unanswered = soon(announces.recv()).await.unwrap();

    let stopping = Instant::now();
    client.stop().await;

    let waited = stopping.elapsed();
    assert!(waited < SECOND, "{waited:?}");
    assert!(announces.recv().await.is_none(), "it heard of the end");
}

#[tokio::test(start_paused = true)]
async fn a_failed_announce_and_one_that_panics_move_on_to_the_next_tracker() {
    let log = Log::start();
    let folder = folder();
    let [a, b, c] = trackers();
    let node = Network::default().join(1);
    let torrent = open(&one_file(), config(&folder));
    let (client, mut announces) = RunningLoop::with_trackers(torrent, node, vec![vec![a, b, c]]);

    let (failure, panic) = ("this failure of a tracker", "the test dropped the announce");
    let first = soon(announces.recv()).await.unwrap();
    assert_eq!(first.tracker, a);
    first.reply.send(Err(anyhow!(failure))).unwrap();
    let second = soon(announces.recv()).await.unwrap();
    assert_eq!(second.tracker, b);
    drop(second.reply);
    let third = soon(announces.recv()).await.unwrap();
    assert_eq!(third.tracker, c);

    assert_eq!(log.levels_of(failure), [Level::Warn]);
    assert_eq!(log.levels_of(panic), [Level::Error]);
    client.stop().await;
}

/// `client` gets a piece that it can't write to `folder`, and ends.
async fn fail(client: RunningLoop<Node>, folder: &TempDir, network: &Network) {
    let node = network.join(3);
    client.find(node.addr).await;
    let mut peer = Peer::accept(&node).await;
    let mut requests = peer.offer_all().await;
    requests.retain(|range| range.piece == 0);
    peer.deliver(&requests).await;
    let (result, _) = client.ends().await;
    assert_failed(result, folder);
}

#[tokio::test]
async fn nothing_goes_on_after_the_end() {
    let network = Network::default();
    let [tracker] = trackers();
    let start = async |torrent, node| {
        let sources = PeerSources {
            tracker_groups: vec![vec![tracker]],
            visibility: Visibility::Public,
        };
        let (client, mut asked) = RunningLoop::with_sources(torrent, node, sources);
        let announce = soon(asked.announces.recv()).await.unwrap();
        let search = soon(asked.searches.recv()).await.unwrap();
        assert!(!announce.reply.is_closed());
        assert!(!search.is_closed());
        (client, announce, search)
    };

    let folder = folder();
    let torrent = open(&one_file(), config(&folder));
    let (client, announce, search) = start(torrent, network.join(1)).await;
    client.stop().await;
    assert!(announce.reply.is_closed());
    assert!(search.is_closed());

    let folder = TempDir::with_read_only_part("event-loop");
    let torrent = open(&three_files(), config(&folder));
    let (client, announce, search) = start(torrent, network.join(2)).await;
    fail(client, &folder, &network).await;
    assert!(announce.reply.is_closed());
    assert!(search.is_closed());
}

#[tokio::test(start_paused = true)]
async fn a_search_that_fails_and_one_that_panics_are_tried_again() {
    let log = Log::start();
    let folder = folder();
    let mut config = config(&folder);
    config.swarm.searching.first_retry = non_zero_duration(SECOND);
    let node = Network::default().join(1);
    let torrent = open(&one_file(), config);
    let (client, mut searches) = RunningLoop::with_dht(torrent, node);

    let (failure, panic) = ("this failure of a search", "the test dropped the search");
    let first = soon(searches.recv()).await.unwrap();
    first.send(Err(anyhow!(failure))).unwrap();
    let second = soon(searches.recv()).await.unwrap();
    drop(second);
    let third = soon(searches.recv()).await.unwrap();
    assert!(!third.is_closed());

    for words in [failure, panic] {
        assert_eq!(log.levels_of(words), [Level::Error], "{words}");
    }
    client.stop().await;
}
