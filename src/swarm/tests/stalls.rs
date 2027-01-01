use super::*;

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
