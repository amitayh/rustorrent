use super::*;
use crate::swarm::event::{StoreError, TrackerToken};

impl Client {
    /// Has none of the `pieces`, which have one block each, and room for so many `stores`
    /// at once. A peer that has them all sends us each of `complete`.
    fn with_complete_pieces(
        pieces: usize,
        stores: usize,
        complete: &[usize],
        sources: PeerSources,
    ) -> (Self, SessionId) {
        let config = SwarmConfig {
            downloading: DownloadConfig {
                max_concurrent_stores: non_zero(stores),
                ..patient().downloading
            },
            ..patient()
        };
        let mut client = Self::with_sources(full_blocks((pieces, 1)), &[], config, sources);
        client.start();
        let peer = client.connect(&Vec::from_iter(0..pieces));
        client.unchoke(peer);
        for &piece in complete {
            client.deliver(peer, (piece, 0));
        }
        (client, peer)
    }

    fn stop(&mut self) -> Vec<Command> {
        self.handle(Event::Stop)
    }

    fn fail_store(&mut self, piece: usize) -> Vec<Command> {
        self.handle(Event::StoreFailed(self.store_error(piece)))
    }

    fn store_error(&self, piece: usize) -> StoreError {
        StoreError {
            piece: self.piece(piece),
            reason: format!("no space for {piece}"),
        }
    }
}

/// What `tracker` hears in the end
fn last_announce(tracker: TrackerId, token: Option<TrackerToken>, progress: Progress) -> Command {
    Command::Announce(Announce {
        tracker,
        event: Some(AnnounceEvent::Stopped),
        progress,
        token,
        timeout: Duration::from_secs(5),
    })
}

fn no_sources() -> PeerSources {
    private(Vec::new())
}

fn private(tracker_groups: Vec<Vec<TrackerId>>) -> PeerSources {
    PeerSources {
        tracker_groups,
        visibility: Visibility::Private,
    }
}

fn finish() -> Command {
    Command::Finish(Ok(()))
}

// The disk

#[test]
fn only_so_many_pieces_are_at_the_disk_at_once() {
    let (mut client, a) = Client::with_complete_pieces(4, 1, &[], no_sources());
    assert_eq!(client.deliver(a, (0, 0)), [client.store(0)]);
    assert_eq!(client.deliver(a, (1, 0)), []);
    assert_eq!(client.deliver(a, (2, 0)), []);

    assert_eq!(client.stored(0), [client.announce(a, 0), client.store(1)]);
    let commands = client.corrupt(1);
    assert_eq!(commands, [client.store(2), client.request(a, (1, 0))]);
    assert_eq!(client.stored(2), [client.announce(a, 2)]);
}

// Stopping

#[test]
fn an_idle_client_finishes_at_once() {
    let mut client = Client::with_default_config((1, 1));
    assert_eq!(client.stop(), [Command::StopDiscovery, finish()]);
}

#[test]
fn the_last_stats_come_right_before_the_end() {
    let (mut client, a) = Client::with_complete_pieces(2, 1, &[0], no_sources());
    client.stop();
    client.disconnect(a);
    let stored = Event::PieceStored(client.piece(0));
    let commands = client.swarm.handle(client.now, stored);
    let stats = Stats {
        total_pieces: 2,
        completed_pieces: 1,
        connected_peers: 0,
        left: BLOCK_SIZE.into(),
        download: Traffic {
            bytes: data((0, 0)).len() as u64,
            rate: TransferRate::EMPTY,
        },
        upload: Traffic::EMPTY,
    };
    assert_eq!(commands, [Command::Publish(stats), finish()]);
    client.now += Duration::from_hours(1);
    assert_eq!(client.swarm.handle(client.now, Event::WakeUp), []);
}

#[test]
fn nothing_comes_after_the_end() {
    let mut client = Client::with_default_config((1, 1));
    client.stop();
    assert_eq!(client.incoming(ADDR), []);
}

#[test]
fn stopping_goes_step_by_step() {
    let token = Some(TrackerToken(b"abc".to_vec()));
    // Each of the three things that have to end is the last one once
    for last in 0..3 {
        let [tracker] = trackers();
        let sources = PeerSources {
            tracker_groups: vec![vec![tracker]],
            visibility: Visibility::Public,
        };
        let (mut client, peer) = Client::with_complete_pieces(3, 1, &[0, 1], sources);
        client.handle(Event::Announced {
            tracker,
            interval: Duration::from_hours(1),
            token: token.clone(),
            peers: vec![OTHER_ADDR],
        });
        let dial = client.dials[&OTHER_ADDR];

        assert_eq!(
            client.stop(),
            [hang_up(dial), hang_up(peer), Command::StopDiscovery]
        );
        let mut ends = [
            Event::Disconnected(peer),
            Event::ConnectFailed(dial),
            Event::SearchEnded,
        ];
        ends.rotate_left(last);
        for end in ends {
            assert_eq!(client.handle(end), []);
        }

        assert_eq!(client.stored(0), [client.store(1)]);
        let progress = Progress {
            uploaded: 0,
            downloaded: 2 * data((0, 0)).len() as u64,
            left: BLOCK_SIZE.into(),
        };
        let told = last_announce(tracker, token.clone(), progress);
        assert_eq!(client.stored(1), [told]);
        assert_eq!(client.wait(60), []);
        assert_eq!(client.answer_announce(tracker, 60), [finish()]);
    }
}

#[test]
fn a_search_has_to_end_too() {
    let mut client = Client::with_dht(&[]);
    client.start();
    assert_eq!(client.stop(), [Command::StopDiscovery]);
    assert_eq!(client.wait(60 * 60), []);
    assert_eq!(client.end_search(), [finish()]);
}

#[test]
fn a_block_that_had_arrived_still_completes_its_piece() {
    let (mut client, a) = Client::with_complete_pieces(1, 1, &[], no_sources());
    client.stop();
    assert_eq!(client.deliver(a, (0, 0)), [client.store(0)]);
    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.stored(0), [finish()]);
}

/// It hears nothing from us, and we hang up only once.
#[test]
fn a_connection_that_gets_ready_after_the_stop_has_to_end_too() {
    let config = SwarmConfig {
        connecting: ConnectConfig::default(),
        ..patient()
    };
    let mut client = Client::new((2, 1), &[0], config);
    let a = client.is_let_in(ADDR);
    assert_eq!(client.stop(), [hang_up(a), Command::StopDiscovery]);

    assert_eq!(client.handle(Event::Connected(a)), []);
    assert_eq!(client.bitfield(a, &[1]), []);
    assert_eq!(client.unchoke(a), []);
    assert_eq!(client.wait(60 * 60), []);
    assert_eq!(client.disconnect(a), [finish()]);
}

#[test]
fn a_peer_that_we_hung_up_on_before_the_stop_still_has_to_end() {
    let mut client = Client::new((1, 1), &[0], patient());
    let a = client.connect(&[]);
    // It is a seeder, as we are
    assert_eq!(client.have(a, 0), [hang_up(a)]);
    assert_eq!(client.stop(), [Command::StopDiscovery]);
    assert_eq!(client.disconnect(a), [finish()]);
}

#[test]
fn nothing_new_starts_after_the_stop() {
    let [a, b, c] = trackers();
    let config = SwarmConfig {
        connecting: ConnectConfig {
            max_peers: non_zero(1),
            ..choking_at_every_tick().connecting
        },
        ..choking_at_every_tick()
    };
    let sources = PeerSources {
        tracker_groups: vec![vec![a, b], vec![c]],
        visibility: Visibility::Public,
    };
    let mut client = Client::with_sources(full_blocks((2, 1)), &[0], config, sources);
    client.start();
    client.find(ADDR);
    let peer = client.connect_dial(ADDR, &[]);
    client.interested(peer);
    assert_eq!(client.wait(1), [unchoke(peer)]);
    let [waiting, found, found_by_tracker] = addrs();
    client.find(waiting);
    assert_eq!(client.stop(), [hang_up(peer), Command::StopDiscovery]);

    assert_eq!(client.find(found), []);
    assert_eq!(client.incoming(OTHER_ADDR), [Command::Refuse(OTHER_ADDR)]);
    assert_eq!(client.ask(peer, WireRange::new(0, 0, 100)), []);
    assert_eq!(client.fail_announce(a), []);
    let interval = Duration::from_secs(60);
    assert_eq!(client.announced(c, interval, &[found_by_tracker]), []);
    assert_eq!(client.end_search(), []);
    assert_eq!(client.wait(60 * 60), []);

    // This makes room for others
    let commands = client.disconnect(peer);
    assert_eq!(commands, [last_announce(c, None, ONE_BLOCK_LEFT)]);
    assert_eq!(client.find(found), []);
    assert_eq!(client.incoming(OTHER_ADDR), [Command::Refuse(OTHER_ADDR)]);
    assert_eq!(client.wait(60 * 60), []);
    assert_eq!(client.fail_announce(c), [finish()]);
    assert_eq!(client.wait(60 * 60), []);
}

// Telling the trackers

#[test]
fn a_tracker_whose_answer_comes_after_the_stop_hears_it_too() {
    let [a] = trackers();
    let mut client = Client::with_trackers(vec![vec![a]], (1, 1));
    client.start();
    assert_eq!(client.stop(), [Command::StopDiscovery]);
    let commands = client.answer_announce(a, 60);
    assert_eq!(commands, [last_announce(a, None, ONE_BLOCK_LEFT)]);
    assert_eq!(client.answer_announce(a, 60), [finish()]);
}

#[test]
fn a_late_answer_does_not_pass_for_the_last_one() {
    let [a] = trackers();
    let mut client = Client::with_trackers(vec![vec![a]], (1, 1));
    client.start();
    client.answer_announce(a, 60);
    assert_eq!(client.wait(60), [next_announce(a)]);

    assert_eq!(client.stop(), [Command::StopDiscovery]);
    let commands = client.answer_announce(a, 60);
    assert_eq!(commands, [last_announce(a, None, ONE_BLOCK_LEFT)]);
    assert_eq!(client.wait(60), []);
    assert_eq!(client.fail_announce(a), [finish()]);
}

#[test]
fn a_tracker_that_never_answered_hears_nothing() {
    let [a, b] = trackers();
    let mut client = Client::with_trackers(vec![vec![a, b]], (1, 1));
    client.start();
    client.fail_announce(a);
    assert_eq!(client.stop(), [Command::StopDiscovery]);
    assert_eq!(client.fail_announce(b), [finish()]);
}

#[test]
fn all_trackers_are_told_at_once() {
    let [a, b, c] = trackers();
    let mut client = Client::with_trackers(vec![vec![a, b], vec![c]], (1, 1));
    client.start();
    client.answer_announce(a, 60);
    client.answer_announce(c, 60 * 60);
    assert_eq!(client.wait(60), [next_announce(a)]);
    assert_eq!(client.fail_announce(a), [first_announce(b)]);
    // Now it goes before `a`
    client.answer_announce(b, 60);

    let told = [b, a, c].map(|tracker| last_announce(tracker, None, ONE_BLOCK_LEFT));
    let commands = client.stop();
    assert_eq!(commands[0], Command::StopDiscovery);
    assert_eq!(commands[1..], told);
    assert_eq!(client.answer_announce(c, 60), []);
    assert_eq!(client.fail_announce(a), []);
    assert_eq!(client.answer_announce(b, 60), [finish()]);
}

// Failed stores

#[test]
fn a_failed_store_after_the_stop_is_the_result() {
    let (mut client, a) = Client::with_complete_pieces(3, 1, &[0, 1, 2], no_sources());
    assert_eq!(client.stop(), [hang_up(a), Command::StopDiscovery]);
    assert_eq!(client.disconnect(a), []);

    assert_eq!(client.fail_store(0), [client.store(1)]);
    assert_eq!(client.fail_store(1), [client.store(2)]);
    let error = client.store_error(0);
    assert_eq!(client.stored(2), [Command::Finish(Err(error))]);
}

#[test]
fn a_failed_store_ends_the_client_without_waiting_for_the_disk() {
    let [tracker] = trackers();
    let sources = private(vec![vec![tracker]]);
    let (mut client, a) = Client::with_complete_pieces(4, 2, &[0, 1, 2], sources);
    client.answer_announce(tracker, 60);

    // Although there is room for piece 2
    assert_eq!(client.fail_store(0), [hang_up(a), Command::StopDiscovery]);
    assert_eq!(client.deliver(a, (3, 0)), []);
    let progress = Progress {
        uploaded: 0,
        downloaded: 4 * data((0, 0)).len() as u64,
        left: 4 * u64::from(BLOCK_SIZE),
    };
    let told = last_announce(tracker, None, progress);
    assert_eq!(client.disconnect(a), [told]);
    let commands = client.answer_announce(tracker, 60);
    assert_eq!(commands, [Command::Finish(Err(client.store_error(0)))]);
    assert_eq!(client.stored(1), []);
}

#[test]
fn a_failed_store_while_a_connection_ends_is_the_result_too() {
    let (mut client, a) = Client::with_complete_pieces(2, 1, &[0, 1], no_sources());
    assert_eq!(client.stop(), [hang_up(a), Command::StopDiscovery]);

    assert_eq!(client.fail_store(0), [client.store(1)]);
    assert_eq!(client.disconnect(a), []);
    let error = client.store_error(0);
    assert_eq!(client.stored(1), [Command::Finish(Err(error))]);
}

#[test]
fn a_stop_during_a_failure_changes_nothing() {
    let (mut client, a) = Client::with_complete_pieces(3, 1, &[0, 1], no_sources());
    assert_eq!(client.fail_store(0), [hang_up(a), Command::StopDiscovery]);
    assert_eq!(client.stop(), []);
    assert_eq!(client.deliver(a, (2, 0)), []);
    let error = client.store_error(0);
    assert_eq!(client.disconnect(a), [Command::Finish(Err(error))]);
    assert_eq!(client.stop(), []);
}
