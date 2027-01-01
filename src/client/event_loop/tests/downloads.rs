use super::*;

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
