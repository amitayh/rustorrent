use super::*;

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
