use super::*;

#[test]
fn round_only_tells_the_peers_for_whom_it_changes_something() {
    let mut client = Client::with_default_config((1, 1));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[]));
    assert_eq!(client.interested(b), []);
    assert_eq!(client.interested(c), []);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.wait(1), [unchoke(b), unchoke(c)]);

    client.interested(a);
    client.not_interested(c);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.wait(1), [unchoke(a), choke(c)]);
    assert_eq!(client.wait(100), []);
}

#[test]
fn peer_keeps_its_slot_until_the_round_after_it_lost_interest() {
    let mut client = Client::with_default_config((1, 1));
    let a = client.connect(&[]);
    client.interested(a);
    assert_eq!(client.wait(10), [unchoke(a)]);

    // It changes its mind before the round, so it keeps the slot
    assert_eq!(client.not_interested(a), []);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.interested(a), []);
    assert_eq!(client.wait(1), []);

    assert_eq!(client.not_interested(a), []);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.wait(1), [choke(a)]);
}

#[test]
fn rounds_go_by_the_time_and_not_by_the_number_of_ticks() {
    let config = SwarmConfig {
        tick_interval: non_zero_duration(NANOSECOND),
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);
    let a = client.connect(&[]);
    client.interested(a);
    for _ in 0..100 {
        assert_eq!(client.wake_after(NANOSECOND), []);
    }
    assert_eq!(client.wake_after(Duration::from_secs(13)), [unchoke(a)]);

    // That tick was late, but the next round still is 20 seconds after the start
    client.not_interested(a);
    assert_eq!(client.wait(6), []);
    assert_eq!(client.wait(1), [choke(a)]);

    // The rounds of a long pause are not made up for
    client.interested(a);
    assert_eq!(client.wake_after(Duration::from_secs(95)), [unchoke(a)]);
    client.not_interested(a);
    assert_eq!(client.wait(9), []);
    assert_eq!(client.wait(1), [choke(a)]);
}

#[test]
fn three_peers_are_served_and_from_the_third_round_one_more() {
    let mut client = Client::with_default_config((1, 1));
    let [a, b, c, d] = [(); 4].map(|()| client.connect(&[]));
    for id in [a, b, c, d] {
        client.interested(id);
    }
    assert_eq!(client.wait(10), [unchoke(a), unchoke(b), unchoke(c)]);
    assert_eq!(client.wait(10), []);
    assert_eq!(client.wait(10), [unchoke(d)]);
}

#[test]
fn slots_go_by_download_rate_and_while_seeding_by_upload_rate() {
    let config = SwarmConfig {
        uploading: UploadConfig {
            slots: non_zero(1),
            // No optimistic slot in this test
            rounds_per_rotation: NonZeroU32::MAX,
            ..patient().uploading
        },
        ..patient()
    };
    // Neither has every piece, so both stay when we seed
    let mut client = Client::new((2, 2), &[1], config);
    let [a, b] = [client.connect(&[]), client.connect(&[0])];
    client.interested(a);
    assert_eq!(client.wait(10), [unchoke(a)]);
    client.all_sent(a);
    let ranges = [WireRange::new(1, 0, 1000), WireRange::new(1, 1000, 1000)];
    for range in ranges {
        client.ask(a, range);
        assert_eq!(client.was_read(a, range), [client.block_at(a, range)]);
    }

    client.interested(b);
    client.unchoke(b);
    client.deliver(b, (0, 0));
    client.sent(a, 1);
    assert_eq!(client.wait(10), [choke(a), unchoke(b)]);

    client.deliver(b, (0, 1));
    client.stored(0);
    // It has the second block since before the choke
    client.sent(a, 1);
    assert_eq!(client.swarm.stats().upload.bytes, 2000);
    assert_eq!(client.wait(10), [unchoke(a), choke(b)]);
}

#[test]
fn optimistic_peer_that_loses_interest_is_choked() {
    let config = SwarmConfig {
        uploading: UploadConfig {
            slots: non_zero(1),
            rounds_per_rotation: NonZeroU32::new(2).unwrap(),
            ..patient().uploading
        },
        ..patient()
    };
    let mut client = Client::new((1, 1), &[], config);
    // Neither sends us anything, so the older session counts as the fastest
    let [fast, slow] = [client.connect(&[]), client.connect(&[])];
    client.interested(fast);
    client.interested(slow);
    assert_eq!(client.wait(10), [unchoke(fast)]);
    assert_eq!(client.wait(10), [unchoke(slow)]);

    client.not_interested(slow);
    assert_eq!(client.wait(10), [choke(slow)]);
    assert_eq!(client.wait(100), []);
}
