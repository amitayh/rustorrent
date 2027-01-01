use super::*;

impl Client {
    /// Has none of the two pieces, which have one block each
    fn with_timeouts(connecting: ConnectConfig) -> Self {
        let config = SwarmConfig {
            connecting,
            downloading: DownloadConfig {
                // A choke and an unchoke of the peer make us send one message
                requests_per_peer: non_zero(1),
                ..DownloadConfig::default()
            },
            ..SwarmConfig::default()
        };
        Self::new((2, 1), &[], config)
    }

    /// Whom we hang up on, and at which of the next `seconds`. There is a tick after each.
    fn hang_ups(&mut self, seconds: u64) -> Vec<(u64, SessionId)> {
        let mut hang_ups = Vec::new();
        for second in 1..=seconds {
            let ids = hung_up(&self.wait(1)).into_iter();
            hang_ups.extend(ids.map(|id| (second, id)));
        }
        hang_ups
    }

    /// The peer chokes and unchokes us, so there is one more message for it.
    fn ask_again(&mut self, id: SessionId) -> Vec<Command> {
        assert_eq!(self.choke(id), []);
        self.unchoke(id)
    }
}

/// Whom `commands` hang up on
fn hung_up(commands: &[Command]) -> Vec<SessionId> {
    let mut ids = Vec::new();
    for command in commands {
        if let Command::HangUp(id) = command {
            ids.push(*id);
        }
    }
    ids
}

#[test]
fn a_silent_peer_is_hung_up_on() {
    let mut client = Client::with_timeouts(ConnectConfig::default());
    let a = client.connect(&[]);
    assert_eq!(client.hang_ups(300), [(241, a)]);

    let b = client.connect(&[]);
    assert_eq!(client.hang_ups(200), []);
    client.keep_alive(b);
    // The keep-alive that it got from us
    client.all_sent(b);
    assert_eq!(client.hang_ups(300), [(241, b)]);
}

#[test]
fn a_peer_that_was_silent_is_dialed_again() {
    let mut client = Client::with_timeouts(ConnectConfig::default());
    client.find(ADDR);
    let a = client.connect_dial(ADDR, &[]);
    assert_eq!(client.hang_ups(300), [(241, a)]);
    assert_eq!(client.disconnect(a), []);
    client.redials_after(1);
}

#[test]
fn the_config_says_how_long_a_peer_may_be_silent() {
    let config = ConnectConfig {
        idle_timeout: 5 * SECOND,
        ..ConnectConfig::default()
    };
    let mut client = Client::with_timeouts(config);
    let a = client.connect(&[]);
    assert_eq!(client.hang_ups(100), [(6, a)]);
}

#[test]
fn without_the_timeouts_a_peer_may_do_nothing_for_ever() {
    let config = ConnectConfig {
        idle_timeout: Duration::MAX,
        keep_alive_interval: Duration::MAX,
        ..ConnectConfig::default()
    };
    let mut client = Client::with_timeouts(config);
    client.connect(&[]);
    // We tell this one that we are interested, and it doesn't read that
    client.connect(&[0]);
    assert_eq!(client.wait(100_000), []);
}

#[test]
fn a_peer_that_does_not_read_is_hung_up_on() {
    let mut client = Client::with_timeouts(ConnectConfig::default());
    // We tell it that we are interested
    let a = client.connect(&[0]);
    assert_eq!(client.hang_ups(200), []);
    // More messages give it no more time
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.hang_ups(40), []);
    client.keep_alive(a);
    assert_eq!(client.hang_ups(100), [(1, a)]);
    client.disconnect(a);

    let b = client.connect(&[0]);
    client.unchoke(b);
    assert_eq!(client.hang_ups(200), []);
    // One of the two does
    client.keep_alive(b);
    assert_eq!(client.sent(b, 1), []);
    assert_eq!(client.hang_ups(200), []);
    client.keep_alive(b);
    assert_eq!(client.hang_ups(100), [(41, b)]);
}

#[test]
fn a_keep_alive_goes_out_after_two_quiet_minutes() {
    let mut client = Client::with_timeouts(ConnectConfig::default());
    let a = client.connect(&[]);
    let keep_alive = || Command::Send(a, ToPeer::KeepAlive);
    for _ in 0..3 {
        client.keep_alive(a);
        assert_eq!(client.wait(119), []);
        assert_eq!(client.wait(1), [keep_alive()]);
        // It waits to be sent
        client.keep_alive(a);
        assert_eq!(client.wait(130), []);
        client.all_sent(a);
    }

    // Any other message will do
    client.keep_alive(a);
    client.wait(100);
    assert_eq!(client.have(a, 0), [interested(a)]);
    assert_eq!(client.wait(50), []);
    client.all_sent(a);
    client.keep_alive(a);
    assert_eq!(client.wait(119), []);
    assert_eq!(client.wait(1), [keep_alive()]);
}

#[test]
fn too_much_waiting_is_a_hang_up_at_once() {
    // And one for each of the two pieces
    let ten = ConnectConfig {
        max_unsent_messages: non_zero(10),
        ..ConnectConfig::default()
    };
    for (config, max_waiting) in [(ten, 12), (ConnectConfig::default(), 10_002)] {
        let mut client = Client::with_timeouts(config);
        let a = client.connect(&[0]);
        // After one that says that we are interested
        for _ in 1..max_waiting {
            assert_eq!(client.ask_again(a), [client.request(a, (0, 0))]);
        }
        // What is sent doesn't count
        client.sent(a, 5);
        for _ in 0..5 {
            assert_eq!(client.ask_again(a), [client.request(a, (0, 0))]);
        }
        let request = client.request(a, (0, 0));
        assert_eq!(client.ask_again(a), [request, Command::HangUp(a)]);
    }
}

#[test]
fn without_a_limit_any_number_of_messages_wait() {
    let config = ConnectConfig {
        max_unsent_messages: NonZeroUsize::MAX,
        ..ConnectConfig::default()
    };
    let mut client = Client::with_timeouts(config);
    let a = client.connect(&[0]);
    for _ in 0..100_000 {
        assert_eq!(client.ask_again(a), [client.request(a, (0, 0))]);
    }
}

/// After Ctrl-Z, and `fg` much later, no session had a chance to run yet
#[test]
fn a_pause_of_the_whole_process_blames_nobody() {
    let mut client = Client::with_timeouts(ConnectConfig::default());
    let [silent, heard] = [client.connect(&[]), client.connect(&[])];
    let [stuck, reads] = [client.connect(&[0]), client.connect(&[0])];
    client.wait(1);
    assert_eq!(hung_up(&client.wake_after(10 * MINUTE)), []);
    for id in [heard, stuck, reads] {
        client.keep_alive(id);
    }
    client.sent(reads, 1);
    assert_eq!(client.hang_ups(1), [(1, silent), (1, stuck)]);
}

/// For a torrent of three pieces. The sixth message that waits is too much.
fn five_unsent() -> SwarmConfig {
    SwarmConfig {
        connecting: ConnectConfig {
            max_unsent_messages: non_zero(2),
            ..ConnectConfig::default()
        },
        downloading: DownloadConfig {
            requests_per_peer: non_zero(3),
            ..DownloadConfig::default()
        },
        ..SwarmConfig::default()
    }
}

#[test]
fn a_peer_that_was_hung_up_on_gets_nothing_more() {
    let config = SwarmConfig {
        connecting: ConnectConfig {
            max_peers: non_zero(1),
            ..five_unsent().connecting
        },
        ..five_unsent()
    };
    let mut client = Client::new((3, 2), &[2], config);
    // It hears what we have, that we are interested, and that we serve it
    let a = client.connect(&[0, 1]);
    client.interested(a);
    assert_eq!(client.wait(10), [unchoke(a)]);
    let ranges = [0, 1, 2].map(|offset| WireRange::new(2, offset, 100));
    for range in &ranges[..2] {
        assert_eq!(client.ask(a, *range), [client.read(a, *range)]);
    }
    assert_eq!(client.was_read(a, ranges[1]), []);
    let mut commands = client.unchoke(a);
    assert_eq!(commands.pop(), Some(Command::HangUp(a)));
    assert_eq!(commands.len(), 3);

    assert_eq!(client.ask(a, ranges[2]), []);
    assert_eq!(client.cancel_upload(a, ranges[0]), []);
    assert_eq!(client.was_read(a, ranges[0]), []);
    assert_eq!(client.unchoke(a), []);
    assert_eq!(client.have(a, 2), []);
    assert_eq!(client.interested(a), []);
    // Rounds, stalls and timeouts
    assert_eq!(client.wait(600), []);

    // The blocks were on their way
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.deliver(a, (0, 1)), [client.store(0)]);
    assert_eq!(client.stored(0), []);
    assert_eq!(client.choke(a), []);
    assert_eq!(client.unchoke(a), []);

    assert_eq!(client.swarm.stats().connected_peers, 1);
    assert_eq!(client.find(OTHER_ADDR), []);
    assert_eq!(client.disconnect(a), [client.dial(OTHER_ADDR)]);
}

#[test]
fn others_go_on_without_a_peer_that_was_hung_up_on() {
    let config = SwarmConfig {
        uploading: UploadConfig {
            slots: non_zero(1),
            ..five_unsent().uploading
        },
        ..five_unsent()
    };
    let mut client = Client::new((3, 1), &[2], config);
    let a = client.connect(&[0, 1]);
    client.interested(a);
    client.unchoke(a);
    client.all_sent(a);
    for _ in 0..2 {
        client.ask_again(a);
    }
    assert_eq!(hung_up(&client.ask_again(a)), [a]);

    // The peer has both blocks, so these are copies
    let b = client.connect(&[0, 1]);
    let copies = client.unchoke(b);
    assert_eq!(
        copies,
        [client.request(b, (0, 0)), client.request(b, (1, 0))]
    );
    // No cancel for `a`
    assert_eq!(client.deliver(b, (0, 0)), [client.store(0)]);

    // Only one is served, and `a` is the fastest
    let block = client.deliver(a, (1, 0));
    assert_eq!(block, [client.cancel(b, (1, 0)), client.store(1)]);
    client.disconnect(b);
    let c = client.connect(&[]);
    client.interested(c);
    assert_eq!(client.wait(10), [unchoke(c)]);
}
