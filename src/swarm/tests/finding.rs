use super::*;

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
