use super::*;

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
