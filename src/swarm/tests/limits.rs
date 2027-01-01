use super::*;

// Limits

/// The rate at which a block takes this many seconds
fn block_every(seconds: u64) -> TransferRate {
    TransferRate::new(u64::from(BLOCK_SIZE), Duration::from_secs(seconds))
}

#[test]
fn total_limit_lets_one_second_go_at_once() {
    let mut client = Client::with_rates(total(blocks_per_second(4)), (1, 20));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    // Not more than that, however long there was nobody to ask
    assert_eq!(client.wait(100), []);
    assert_eq!(client.unchoke(a), client.requests(a, 0..4));
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.wait(1), client.requests(b, 4..8));

    // A delivery doesn't have to wait for the tick
    client.now += Duration::from_millis(500);
    assert_eq!(client.deliver(a, (0, 1)), client.requests(a, 8..10));
    assert_eq!(client.deliver(a, (0, 2)), []);
}

#[test]
fn peer_with_the_fewest_requests_goes_first_and_then_the_fastest() {
    let mut client = Client::with_rates(total(blocks_per_second(1)), (1, 20));
    let [a, b, fast] = [(); 3].map(|()| client.connect(&[0]));
    client.unchoke(fast);
    client.deliver(fast, (0, 0));
    assert_eq!(client.unchoke(a), []);
    assert_eq!(client.unchoke(b), []);
    for (index, id) in [(1, fast), (2, a), (3, b), (4, fast), (5, a), (6, b)] {
        assert_eq!(client.wait(1), [client.request(id, (0, index))]);
    }
}

#[test]
fn peers_that_are_slower_than_the_limit_are_all_asked_within_the_first_ticks() {
    let mut client = Client::with_rates(total(blocks_per_second(4)), (1, 20));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(a), client.requests(a, 0..4));
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.unchoke(c), []);
    assert_eq!(client.wait(1), client.requests(b, 4..8));
    // `a` is the fastest now, but still has three requests
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.wait(1), client.requests(c, 8..12));
    assert_eq!(client.wait(1), client.requests(a, 12..16));
}

#[test]
fn peer_at_its_own_limit_leaves_blocks_to_the_others() {
    let mut client = Client::with_rates(per_peer(blocks_per_second(2)), (1, 20));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    assert_eq!(client.unchoke(a), client.requests(a, 0..2));
    assert_eq!(client.unchoke(b), client.requests(b, 2..4));
    let mut next = client.requests(a, 4..6);
    next.extend(client.requests(b, 6..8));
    assert_eq!(client.wait(1), next);
}

#[test]
fn both_limits_hold_together() {
    let rates = Rates {
        total: at_most(blocks_per_second(4)),
        per_peer: at_most(blocks_per_second(2)),
    };
    let mut client = Client::with_rates(rates, (1, 20));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(a), client.requests(a, 0..2));
    assert_eq!(client.unchoke(b), client.requests(b, 2..4));
    assert_eq!(client.unchoke(c), []);
}

#[test]
fn block_that_takes_longer_than_a_second_is_requested_too() {
    for rates in [total(block_every(4)), per_peer(block_every(4))] {
        let mut client = Client::with_rates(rates, (1, 20));
        let a = client.connect(&[0]);
        assert_eq!(client.unchoke(a), client.requests(a, 0..1));
        for index in 0..10 {
            assert_eq!(client.deliver(a, (0, index)), []);
            assert_eq!(client.wait(3), []);
            assert_eq!(client.wait(1), client.requests(a, index + 1..index + 2));
        }
    }
}

#[test]
fn others_get_what_a_peer_that_stops_serving_us_was_asked_for_despite_the_limit() {
    let endings: [fn(&mut Client, SessionId) -> Vec<Command>; 3] =
        [Client::choke, Client::disconnect, |client, id| {
            let mut stall = client.wait(30);
            assert_eq!(stall.remove(0), client.cancel(id, (0, 0)));
            stall
        }];
    for ending in endings {
        // Nobody has piece 1, so there is no end game
        let mut client = Client::with_rates(total(block_every(60)), (2, 3));
        let [a, b] = [client.connect(&[0]), client.connect(&[0])];
        assert_eq!(client.unchoke(a), client.requests(a, 0..1));
        assert_eq!(client.unchoke(b), []);
        assert_eq!(ending(&mut client, a), client.requests(b, 0..1));
        assert_eq!(client.wait(29), []);
    }
}

#[test]
fn peer_that_did_not_deliver_can_be_asked_again_despite_its_limit() {
    let mut client = Client::with_rates(per_peer(block_every(60)), (1, 3));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    client.choke(a);
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(
        client.wait(30),
        [client.cancel(a, (0, 0)), client.request(a, (0, 0))]
    );
}

#[test]
fn copies_use_up_the_limits_until_they_are_cancelled() {
    // `a` has room for so many blocks, and `b` is asked for the rest
    for (rates, room) in [
        (total(blocks_per_second(4)), 3),
        (per_peer(blocks_per_second(2)), 2),
    ] {
        let mut client = Client::with_rates(rates, (1, 3));
        let [a, b] = [client.connect(&[0]), client.connect(&[0])];
        assert_eq!(client.unchoke(a), client.requests(a, 0..room));
        // There is no room for a second copy
        let mut rest = client.requests(b, room..3);
        rest.push(client.request(b, (0, 0)));
        assert_eq!(client.unchoke(b), rest);
        assert_eq!(
            client.deliver(a, (0, 0)),
            [client.cancel(b, (0, 0)), client.request(b, (0, 1))]
        );
    }
}

#[test]
fn block_that_we_do_not_wait_for_uses_up_the_limits() {
    for rates in [total(blocks_per_second(2)), per_peer(blocks_per_second(2))] {
        let mut client = Client::with_rates(rates, (1, 20));
        let a = client.connect(&[0]);
        assert_eq!(client.unchoke(a), client.requests(a, 0..2));
        client.choke(a);
        // It was already on the way
        assert_eq!(client.deliver(a, (0, 0)), []);
        assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    }
}

#[test]
fn a_choke_does_not_make_room_in_the_limit_of_the_peer() {
    let mut client = Client::with_rates(per_peer(blocks_per_second(2)), (1, 20));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), client.requests(a, 0..2));
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.deliver(a, (0, 1)), []);
    client.choke(a);
    assert_eq!(client.unchoke(a), []);
    assert_eq!(client.wait(1), client.requests(a, 2..4));
}

// Waking up

/// A peer that serves us, with a limit of one block per second that the first two requests
/// used up. Returns when there is room again.
fn held_back() -> (Client, SessionId, Instant) {
    let mut client = Client::without_ticks(total(blocks_per_second(1)), (1, 20));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(client.wake_up(), client.requests(a, 1..2));
    let at = client.swarm.next_wakeup();
    (client, a, at)
}

#[test]
fn a_limited_download_goes_on_at_the_wake_up() {
    let mut client = Client::without_ticks(total(blocks_per_second(1)), (1, 20));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(client.wake_up_once(), client.requests(a, 1..2));
    assert_eq!(client.wake_up_once(), client.requests(a, 2..3));
}

#[test]
fn any_event_after_the_wake_up_time_does_its_work() {
    let (mut client, a, at) = held_back();
    let b = client.connect(&[0]);
    client.now = at + Duration::from_millis(1);
    assert_eq!(client.interested(b), client.requests(a, 2..3));
}

#[test]
fn a_wake_up_that_was_missed_stays_due() {
    let (mut client, _, at) = held_back();
    let b = client.connect(&[0]);
    client.now = at - Duration::from_millis(1);
    assert_eq!(client.interested(b), []);
    assert_eq!(client.swarm.next_wakeup(), at);
}

#[test]
fn what_is_given_back_goes_to_whoever_was_held_back() {
    let mut client = Client::without_ticks(total(blocks_per_second(1)), (1, 20));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.choke(a), client.requests(b, 0..1));
}

/// A delivery refills only the peers that had the block
#[test]
fn what_a_cancelled_copy_gives_back_goes_to_whoever_was_held_back() {
    let mut client = Client::without_ticks(total(blocks_per_second(1)), (2, 1));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    let [c, d] = [client.connect(&[1]), client.connect(&[1])];
    assert_eq!(client.unchoke(a), client.requests(a, 0..1));
    assert_eq!(client.unchoke(d), []);
    assert_eq!(client.wake_up(), [client.request(d, (1, 0))]);
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.unchoke(c), []);
    assert_eq!(client.wake_up(), [client.request(b, (0, 0))]);
    assert_eq!(
        client.deliver(a, (0, 0)),
        [
            client.cancel(b, (0, 0)),
            client.store(0),
            client.request(c, (1, 0)),
        ]
    );
}

#[test]
fn a_tick_is_due_one_interval_after_the_last() {
    let mut client = Client::with_default_config((1, 1));
    let started = client.now;
    let moment = Duration::from_millis(1);

    client.wake_after(SECOND - moment);
    assert_eq!(client.published, []);
    assert_eq!(client.swarm.next_wakeup(), started + SECOND);
    client.wake_after(moment);
    assert_eq!(client.published.len(), 1);
    assert_eq!(client.swarm.next_wakeup(), started + 2 * SECOND);

    // Those that were missed are not made up for
    client.wake_after(10 * SECOND + moment);
    assert_eq!(client.published.len(), 2);
    assert_eq!(client.swarm.next_wakeup(), client.now + SECOND);
}

#[test]
fn only_a_wake_up_is_a_tick() {
    let mut client = Client::with_default_config((1, 1));
    let due = client.now + SECOND;
    client.now += 5 * SECOND;
    client.connect(&[]);
    assert_eq!(client.published, []);
    assert_eq!(client.swarm.next_wakeup(), due);
}

#[test]
fn ticks_come_in_time_while_a_limit_wakes_us_up() {
    let mut client = Client::with_rates(total(blocks_per_second(4)), (1, 100));
    let a = client.connect(&[0]);
    let end = client.now + 10 * SECOND;
    let mut requests = client.unchoke(a).len();
    while client.swarm.next_wakeup() <= end {
        requests += client.wake_up_once().len();
    }
    assert_eq!(client.published.len(), 10);
    // A second's worth at once, and a block more
    assert!((44..=45).contains(&requests), "{requests} requests");
}

#[test]
fn without_a_limit_only_ticks_wake_us() {
    let mut client = Client::with_default_config((1, 100));
    let started = client.now;
    let a = client.connect(&[0]);
    client.unchoke(a);
    client.deliver(a, (0, 0));
    assert_eq!(client.swarm.next_wakeup(), started + SECOND);
    client.wait(1);
    assert_eq!(client.swarm.next_wakeup(), started + 2 * SECOND);
}

// Both directions

#[test]
fn each_direction_goes_on_at_its_own_time() {
    let config = SwarmConfig {
        downloading: DownloadConfig {
            rates: total(blocks_per_second(1)),
            ..patient().downloading
        },
        uploading: UploadConfig {
            rates: total(block_every(3)),
            ..patient().uploading
        },
        // Rare enough that the limits have to wake us up
        tick_interval: non_zero_duration(10 * SECOND),
        ..patient()
    };
    let mut client = Client::new((2, 20), &[1], config);
    let leecher = client.connect(&[]);
    client.interested(leecher);
    assert_eq!(client.wait(10), [unchoke(leecher)]);
    client.all_sent(leecher);
    let seeder = client.connect(&[0]);

    let started = client.now;
    let mut commands = VecDeque::from(client.unchoke(seeder));
    for index in 0..8 {
        let range = WireRange::new(1, index * BLOCK_SIZE, BLOCK_SIZE);
        commands.extend(client.ask(leecher, range));
    }
    let (mut requests, mut reads) = (Vec::new(), Vec::new());
    loop {
        let seconds = (client.now - started).as_secs();
        match commands.pop_front() {
            Some(Command::Send(_, ToPeer::Request(_))) => requests.push(seconds),
            Some(Command::Read { to, range }) => {
                reads.push(seconds);
                let length = range.length() as u32;
                let range = WireRange::new(range.piece().into(), range.offset(), length);
                commands.extend(client.was_read(to, range));
            }
            Some(Command::Send(to, ToPeer::Block { .. })) => commands.extend(client.sent(to, 1)),
            Some(other) => panic!("unexpected {other:?}"),
            None if client.swarm.next_wakeup() <= started + 12 * SECOND => {
                commands.extend(client.wake_up_once());
            }
            None => break,
        }
    }

    // A second's worth at once, and a block more
    let every_second: Vec<_> = std::iter::once(0).chain(0..12).collect();
    assert_eq!(requests, every_second);
    assert_eq!(reads, [0, 2, 5, 8, 11]);
}
