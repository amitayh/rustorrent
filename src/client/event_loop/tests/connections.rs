use super::*;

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
