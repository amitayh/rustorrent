use super::*;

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
