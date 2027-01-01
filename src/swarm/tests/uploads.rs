use std::iter;

use log::Level;

use super::*;
use crate::fixtures::Log;

/// A block that is read, and after how many seconds
type Upload = (u64, SessionId, WireRange);

impl Client {
    /// Has all but the last of the six pieces, and serves up to 4 peers in the first round.
    /// Every tick is a round, and only a limit wakes it up in between.
    fn seeding(uploading: UploadConfig) -> Self {
        let config = SwarmConfig {
            tick_interval: non_zero_duration(10 * SECOND),
            uploading: UploadConfig {
                slots: non_zero(4),
                ..uploading
            },
            ..patient()
        };
        Self::with_geometry(six_pieces(), &[0, 1, 2, 3, 4], config)
    }

    /// Uploads no faster than `rates`
    fn seeding_at(rates: Rates) -> Self {
        Self::seeding(UploadConfig {
            rates,
            ..UploadConfig::default()
        })
    }

    /// Peers that we serve
    fn serve<const N: usize>(&mut self) -> [SessionId; N] {
        let peers = [(); N].map(|()| self.connect(&[]));
        for id in peers {
            self.interested(id);
        }
        assert_eq!(self.wait(10), peers.map(unchoke));
        for id in peers {
            self.all_sent(id);
        }
        peers
    }

    fn ask_all(&mut self, from: SessionId, ranges: &[WireRange]) -> Vec<Command> {
        let asked = ranges.iter().flat_map(|range| self.ask(from, *range));
        asked.collect()
    }

    fn fail_read(&mut self, to: SessionId, range: WireRange, reason: &str) -> Vec<Command> {
        let (range, reason) = (self.range(range), reason.to_string());
        self.handle(Event::ReadFailed { to, range, reason })
    }

    /// Goes on from `commands` for so much `time`. The disk and the sessions take none, so
    /// only the limits hold anything up.
    fn uploads(&mut self, commands: Vec<Command>, time: Duration) -> Vec<Upload> {
        let started = self.now;
        let mut commands = VecDeque::from(commands);
        let mut uploads = Vec::new();
        loop {
            match commands.pop_front() {
                Some(Command::Read { to, range }) => {
                    let length = range.length() as u32;
                    let range = WireRange::new(range.piece().into(), range.offset(), length);
                    uploads.push(((self.now - started).as_secs(), to, range));
                    commands.extend(self.was_read(to, range));
                }
                Some(Command::Send(to, ToPeer::Block { .. })) => commands.extend(self.sent(to, 1)),
                Some(other) => panic!("unexpected {other:?}"),
                None if self.swarm.next_wakeup() <= started + time => {
                    commands.extend(self.wake_up_once());
                }
                None => return uploads,
            }
        }
    }

    /// Fails unless exactly the blocks at `ranges` go out to `to` at once, in this order.
    fn assert_uploads(&mut self, commands: Vec<Command>, to: SessionId, ranges: &[WireRange]) {
        let uploads = self.uploads(commands, Duration::ZERO).into_iter();
        let uploads: Vec<_> = uploads.map(|(_, to, range)| (to, range)).collect();
        let expected: Vec<_> = ranges.iter().map(|range| (to, *range)).collect();
        assert_eq!(uploads, expected);
    }
}

/// Pieces of 32 KiB, and a last one of 6757 bytes
fn six_pieces() -> Geometry {
    geometry(32_768, 6, &[170_597])
}

fn bytes_per_second(bytes: u64) -> TransferRate {
    TransferRate::from_bytes_per_second(bytes)
}

/// This many different ranges of 100 bytes
fn small_ranges(count: u32) -> Vec<WireRange> {
    (0..count)
        .map(|index| WireRange::new(index % 5, index, 100))
        .collect()
}

fn seconds(uploads: &[Upload]) -> Vec<u64> {
    uploads.iter().map(|(seconds, _, _)| *seconds).collect()
}

#[test]
fn an_upload_goes_from_the_request_to_the_statistics() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let range = WireRange::new(1, 5, 1000);
    assert_eq!(client.ask(a, range), [client.read(a, range)]);
    assert_eq!(client.was_read(a, range), [client.block_at(a, range)]);
    assert_eq!(client.wait(10), []);
    assert_eq!(client.last_stats().upload.bytes, 0);
    assert_eq!(client.sent(a, 1), []);
    assert_eq!(client.wait(10), []);
    assert_eq!(client.last_stats().upload.bytes, 1000);
}

#[test]
fn uploads_what_the_peer_asks_for_in_that_order() {
    let mut client = Client::with_geometry(six_pieces(), &[0, 1, 2, 3, 4, 5], patient());
    let [a] = client.serve();
    let ranges = [
        WireRange::new(3, 16_384, 16_384),
        WireRange::new(0, 0, 16_384),
        // Not a block of ours
        WireRange::new(1, 5, 1),
        WireRange::new(2, 0, 32_768),
        WireRange::new(5, 0, 6757),
        WireRange::new(5, 6756, 1),
        WireRange::new(4, 100, 20_000),
        WireRange::new(0, 16_384, 16_384),
        WireRange::new(1, 5, 2),
        WireRange::new(1, 4, 2),
    ];
    let asked = client.ask_all(a, &ranges);
    client.assert_uploads(asked, a, &ranges);

    // It may ask again for what it got
    let asked = client.ask(a, ranges[0]);
    client.assert_uploads(asked, a, &ranges[..1]);
}

#[test]
fn a_block_waits_for_the_ones_that_were_asked_before() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(3);
    client.ask_all(a, &ranges);
    assert_eq!(client.was_read(a, ranges[1]), []);
    assert_eq!(client.was_read(a, ranges[2]), []);
    assert_eq!(
        client.was_read(a, ranges[0]),
        [0, 1, 2].map(|index| client.block_at(a, ranges[index]))
    );
}

#[test]
fn uploads_only_pieces_that_we_have() {
    let config = SwarmConfig {
        uploading: UploadConfig {
            choking_interval: Duration::from_secs(10),
            ..patient().uploading
        },
        ..patient()
    };
    // Nobody has piece 0
    let mut client = Client::new((3, 1), &[1], config);
    let a = client.connect(&[2]);
    client.interested(a);
    client.wait(10);
    client.all_sent(a);
    let ranges = [0, 1, 2].map(|piece| WireRange::new(piece, 0, 8));
    let asked = client.ask_all(a, &ranges);
    client.assert_uploads(asked, a, &ranges[1..2]);

    client.unchoke(a);
    client.deliver(a, (2, 0));
    assert_eq!(client.ask(a, ranges[2]), [], "it is not on disk yet");
    client.stored(2);
    client.all_sent(a);
    let asked = client.ask_all(a, &ranges);
    client.assert_uploads(asked, a, &ranges[1..]);
}

/// We choke every peer at first
#[test]
fn an_upload_request_made_while_choked_is_ignored_for_good() {
    let mut client = Client::seeding(UploadConfig::default());
    let range = WireRange::new(0, 0, 8);
    let a = client.connect(&[]);
    client.interested(a);
    assert_eq!(client.ask(a, range), []);
    assert_eq!(client.wait(10), [unchoke(a)]);
    assert_eq!(client.all_sent(a), []);

    client.not_interested(a);
    assert_eq!(client.wait(10), [choke(a)]);
    assert_eq!(client.ask(a, range), []);
    client.interested(a);
    assert_eq!(client.wait(10), [unchoke(a)]);
    assert_eq!(client.all_sent(a), []);
}

#[test]
fn a_repeated_upload_request_is_served_once() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(8);
    let asked = client.ask_all(a, &ranges);
    assert_eq!(client.ask_all(a, &ranges), []);
    client.assert_uploads(asked, a, &ranges);
}

/// Asks for eight blocks. The session has the first, the next three are being read, and
/// the others wait. Returns the reads that the disk has not answered.
fn uploading(client: &mut Client, a: SessionId, ranges: &[WireRange]) -> Vec<Command> {
    let mut reads = client.ask_all(a, ranges);
    assert_eq!(
        reads,
        [0, 1, 2, 3].map(|index| client.read(a, ranges[index]))
    );
    let first = client.block_at(a, ranges[0]);
    assert_eq!(client.was_read(a, ranges[0]), [first]);
    reads.remove(0);
    reads
}

#[test]
fn a_cancelled_upload_request_is_not_served() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(8);
    let mut commands = uploading(&mut client, a, &ranges);
    // Too late for the first. The others are one that is read, and one that waits.
    for index in [0, 2, 6] {
        assert_eq!(client.cancel_upload(a, ranges[index]), []);
    }
    // Not requested
    assert_eq!(client.cancel_upload(a, WireRange::new(0, 0, 101)), []);

    // The disk goes on with it, and the block goes nowhere
    commands.remove(1);
    commands.extend(client.was_read(a, ranges[2]));
    commands.extend(client.sent(a, 1));
    client.assert_uploads(commands, a, &[1, 3, 4, 5, 7].map(|index| ranges[index]));

    // It may change its mind
    let asked = client.ask(a, ranges[2]);
    client.assert_uploads(asked, a, &ranges[2..3]);
}

#[test]
fn a_cancelled_block_lets_the_next_one_go_at_once() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(2);
    client.ask_all(a, &ranges);
    assert_eq!(client.was_read(a, ranges[1]), []);
    let next = client.block_at(a, ranges[1]);
    assert_eq!(client.cancel_upload(a, ranges[0]), [next]);
}

#[test]
fn a_choke_drops_the_upload_requests() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(8);
    uploading(&mut client, a, &ranges);
    client.not_interested(a);
    assert_eq!(client.wait(10), [choke(a)]);
    for range in &ranges[1..4] {
        assert_eq!(client.was_read(a, *range), []);
    }
    assert_eq!(client.all_sent(a), []);

    client.interested(a);
    assert_eq!(client.wait(10), [unchoke(a)]);
    assert_eq!(client.all_sent(a), []);
    let asked = client.ask_all(a, &ranges[3..5]);
    client.assert_uploads(asked, a, &ranges[3..5]);
}

#[test]
fn a_choke_that_is_over_at_once_still_drops_the_upload_requests() {
    let mut client = Client::new((5, 2), &[0, 1, 2, 3, 4], choking_at_every_tick());
    let a = client.connect(&[]);
    client.interested(a);
    assert_eq!(client.wake_after(NANOSECOND), [unchoke(a)]);
    client.all_sent(a);
    let ranges = small_ranges(8);
    uploading(&mut client, a, &ranges);

    client.not_interested(a);
    assert_eq!(client.wake_after(NANOSECOND), [choke(a)]);
    client.interested(a);
    assert_eq!(client.wake_after(NANOSECOND), [unchoke(a)]);
    for range in &ranges[1..4] {
        assert_eq!(client.was_read(a, *range), []);
    }
    assert_eq!(client.all_sent(a), []);
}

#[test]
fn a_round_that_goes_on_serving_a_peer_changes_nothing() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(8);
    let mut commands = uploading(&mut client, a, &ranges);
    assert_eq!(client.wait(10), []);
    commands.extend(client.sent(a, 1));
    client.assert_uploads(commands, a, &ranges[1..]);
}

#[test]
fn at_most_250_upload_requests_wait() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(10_000);
    let asked = client.ask_all(a, &ranges);
    // 4 are being read
    client.assert_uploads(asked, a, &ranges[..254]);
}

/// Also when it asks for all of it at once
#[test]
fn a_peer_that_asks_for_250_blocks_gets_them() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(250);
    let asked = client.ask_all(a, &ranges);
    client.assert_uploads(asked, a, &ranges);
}

#[test]
fn without_a_limit_any_number_of_upload_requests_wait() {
    let mut client = Client::seeding(UploadConfig {
        max_requests: NonZeroUsize::MAX,
        ..UploadConfig::default()
    });
    let [a] = client.serve();
    let ranges = small_ranges(300);
    let asked = client.ask_all(a, &ranges);
    client.assert_uploads(asked, a, &ranges);
}

#[test]
fn without_a_limit_any_number_of_blocks_are_read_ahead() {
    let mut client = Client::seeding(UploadConfig {
        reads_ahead: NonZeroUsize::MAX,
        ..UploadConfig::default()
    });
    let [a] = client.serve();
    let ranges = small_ranges(100);
    let reads: Vec<_> = ranges.iter().map(|range| client.read(a, *range)).collect();
    assert_eq!(client.ask_all(a, &ranges), reads);
}

/// A read can't be stopped. If the ones that nobody waits for didn't count, a peer
/// could start any number of them.
#[test]
fn at_most_4_reads_go_on_even_if_they_are_cancelled() {
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(100);
    assert_eq!(client.ask_all(a, &ranges[..10]).len(), 4);
    for range in &ranges[..10] {
        assert_eq!(client.cancel_upload(a, *range), []);
    }
    for range in &ranges[10..] {
        assert_eq!(client.ask(a, *range), []);
        assert_eq!(client.cancel_upload(a, *range), []);
    }

    for range in &ranges[..4] {
        assert_eq!(client.was_read(a, *range), []);
    }
    let asked = client.ask_all(a, &ranges[..10]);
    client.assert_uploads(asked, a, &ranges[..10]);
}

#[test]
fn late_answers_of_the_disk_do_nothing() {
    let log = Log::start();
    let reason = "this read that nobody waits for";
    let mut client = Client::seeding(UploadConfig::default());
    let [a, b] = client.serve();
    let ranges = small_ranges(8);
    client.ask_all(a, &ranges[..4]);
    client.not_interested(a);
    assert_eq!(client.wait(10), [choke(a)]);
    for range in &ranges[..2] {
        assert_eq!(client.was_read(a, *range), []);
    }
    for range in &ranges[2..4] {
        assert_eq!(client.fail_read(a, *range, reason), []);
    }
    client.interested(a);
    assert_eq!(client.wait(10), [unchoke(a)]);
    let reads = client.ask_all(a, &ranges);
    assert_eq!(reads.len(), 4, "some of the old ones still count");

    client.ask_all(b, &ranges[..2]);
    client.disconnect(b);
    assert_eq!(client.was_read(b, ranges[0]), []);
    assert_eq!(client.fail_read(b, ranges[1], reason), []);
    assert!(log.levels_of(reason).is_empty());
}

#[test]
fn a_read_that_fails_is_skipped() {
    let log = Log::start();
    let reason = "this file of the test is gone";
    let mut client = Client::seeding(UploadConfig::default());
    let [a] = client.serve();
    let ranges = small_ranges(6);
    client.ask_all(a, &ranges);
    assert_eq!(client.was_read(a, ranges[2]), []);

    // Each makes room for another read
    let next = client.read(a, ranges[4]);
    assert_eq!(client.fail_read(a, ranges[0], reason), [next]);
    let next = [client.block_at(a, ranges[2]), client.read(a, ranges[5])];
    assert_eq!(client.fail_read(a, ranges[1], reason), next);

    // Only the first is a warning
    let first = client.range(ranges[0]);
    let warning = format!("{a:?} can't upload {first:?}: {reason}");
    assert_eq!(log.levels_of(&warning), [Level::Warn]);
    assert_eq!(log.levels_of(reason), [Level::Warn]);
}

// Limits

#[test]
fn blocks_go_out_no_faster_than_the_limit_of_the_peer() {
    let ranges = [0, 1, 2, 3, 4].map(|piece| WireRange::new(piece, 0, 16_384));
    // A block is a second's worth, or two
    for (rate, times) in [(16_384, [0, 0, 1, 2, 3]), (8192, [0, 1, 3, 5, 7])] {
        let mut client = Client::seeding_at(per_peer(bytes_per_second(rate)));
        let [a] = client.serve();
        let asked = client.ask_all(a, &ranges);
        assert_eq!(seconds(&client.uploads(asked, MINUTE)), times);
    }
}

#[test]
fn peers_share_the_total_limit() {
    // A block per second
    let mut client = Client::seeding_at(total(bytes_per_second(100)));
    let [a, b] = client.serve();
    let ranges = small_ranges(8);
    let mut asked = client.ask_all(a, &ranges);
    asked.extend(client.ask_all(b, &ranges));
    let uploads = client.uploads(asked, MINUTE);

    // One alone would take 6 seconds
    let last = uploads.iter().map(|(seconds, _, _)| *seconds).max();
    assert_eq!((uploads.len(), last), (16, Some(14)));
    for id in [a, b] {
        let its = uploads.iter().filter(|(_, to, _)| *to == id);
        let its: Vec<_> = its.copied().collect();
        assert!(its[3].0 < 8, "{its:?}");
    }
}

#[test]
fn a_peer_at_its_own_limit_takes_nothing_from_the_others() {
    let mut client = Client::seeding_at(Rates {
        total: at_most(bytes_per_second(1000)),
        per_peer: at_most(bytes_per_second(100)),
    });
    let [slow, fast] = client.serve();
    let ranges = small_ranges(8);
    client.upload(fast, 0, 1);
    // So the last block of `slow` is the longest ago, but it has to wait for 9 seconds
    let mut asked = client.ask(slow, WireRange::new(0, 0, 1000));
    asked.extend(client.ask_all(slow, &ranges));
    client.wake_after(10 * SECOND / 1000);
    asked.extend(client.ask_all(fast, &ranges));
    let uploads = client.uploads(asked, MINUTE).into_iter();
    let to_fast: Vec<_> = uploads.filter(|(_, to, _)| *to == fast).collect();
    assert_eq!(seconds(&to_fast), [0, 0, 1, 2, 3, 4, 5, 6]);
}

#[test]
fn an_upload_limit_wakes_us_up() {
    let mut client = Client::seeding_at(total(blocks_per_second(1)));
    let [a, other] = client.serve();
    let next_tick = client.now + 10 * SECOND;
    let ranges = [0, 1, 2, 3].map(|piece| WireRange::new(piece, 0, 16_384));
    assert_eq!(client.ask_all(a, &ranges), [client.read(a, ranges[0])]);
    assert_eq!(client.wake_up(), [client.read(a, ranges[1])]);
    let at = client.swarm.next_wakeup();

    client.now = at - Duration::from_millis(1);
    assert_eq!(client.interested(other), []);
    assert_eq!(client.swarm.next_wakeup(), at);
    client.now = at;
    assert_eq!(client.handle(Event::WakeUp), [client.read(a, ranges[2])]);

    let at = client.swarm.next_wakeup();
    client.now = at + Duration::from_millis(1);
    assert_eq!(client.interested(other), [client.read(a, ranges[3])]);
    assert_eq!(client.swarm.next_wakeup(), next_tick);
}

#[test]
fn asking_and_cancelling_does_not_get_around_the_limit() {
    let mut client = Client::seeding_at(total(blocks_per_second(1)));
    let [a] = client.serve();
    let end = client.now + 10 * SECOND;
    let ranges = [0, 1, 2, 3, 4].map(|piece| WireRange::new(piece, 0, 16_384));
    let mut reads = 0;
    let mut asking = ranges.iter().cycle();
    while client.now < end {
        let range = *asking.next().unwrap();
        let mut commands = client.ask(a, range);
        client.now += Duration::from_millis(10);
        commands.extend(client.cancel_upload(a, range));
        for command in commands {
            assert_eq!(command, client.read(a, range));
            reads += 1;
            assert_eq!(client.was_read(a, range), []);
        }
    }
    assert!((10..=12).contains(&reads), "{reads} reads");
}

#[test]
fn the_peer_whose_last_block_is_longest_ago_goes_first() {
    let mut client = Client::seeding_at(total(blocks_per_second(1)));
    let [a, b, c, late] = client.serve();
    let ranges = [0, 1, 2, 3, 4].map(|piece| WireRange::new(piece, 0, 16_384));
    let mut commands = Vec::new();
    for id in [a, b, c] {
        commands.extend(client.ask_all(id, &ranges));
    }
    let mut turns = vec![reader(&commands)];
    for _ in 0..5 {
        turns.push(reader(&client.wake_up()));
    }
    assert_eq!(turns, [a, b, c, a, b, c]);

    assert_eq!(client.ask_all(late, &ranges), []);
    let next: Vec<_> = iter::from_fn(|| Some(reader(&client.wake_up())))
        .take(5)
        .collect();
    assert_eq!(next, [late, a, b, c, late]);
}

/// Whom the only one of `commands` reads for
fn reader(commands: &[Command]) -> SessionId {
    match commands {
        [Command::Read { to, range: _ }] => *to,
        other => panic!("{other:?} is not a read"),
    }
}

#[test]
fn other_messages_go_out_while_a_block_waits() {
    let config = SwarmConfig {
        uploading: UploadConfig {
            rates: per_peer(bytes_per_second(1)),
            ..UploadConfig::default()
        },
        ..SwarmConfig::default()
    };
    let mut client = Client::with_geometry(six_pieces(), &[0, 1, 2, 3, 4], config);
    let [a] = client.serve();
    let ranges = [WireRange::new(0, 0, 201), WireRange::new(1, 0, 201)];
    let started = client.now;
    client.upload(a, 0, 201);
    assert_eq!(client.ask(a, ranges[1]), []);

    client.now += SECOND;
    assert_eq!(client.have(a, 5), [interested(a)]);
    client.all_sent(a);
    assert_eq!(client.wait(119), []);
    assert_eq!(client.wait(1), [Command::Send(a, ToPeer::KeepAlive)]);
    client.all_sent(a);
    assert_eq!(client.wake_up(), [client.read(a, ranges[1])]);
    assert_eq!((client.now - started).as_secs(), 200);
}

#[test]
fn a_block_that_is_cancelled_while_it_waits_leaves_its_turn_to_the_next() {
    let mut client = Client::seeding_at(per_peer(bytes_per_second(100)));
    let [a] = client.serve();
    let ranges = small_ranges(4);
    let started = client.now;
    assert_eq!(client.ask_all(a, &ranges), [client.read(a, ranges[0])]);
    assert_eq!(client.wake_up(), [client.read(a, ranges[1])]);
    client.now += SECOND / 2;
    assert_eq!(client.cancel_upload(a, ranges[2]), []);

    assert_eq!(client.wake_up(), [client.read(a, ranges[3])]);
    assert_eq!((client.now - started).as_secs(), 1);
}

#[test]
fn a_choke_drops_the_blocks_that_wait_for_the_limit() {
    let mut client = Client::seeding_at(per_peer(bytes_per_second(100)));
    let [a] = client.serve();
    let ranges = small_ranges(8);
    client.ask_all(a, &ranges);
    assert_eq!(client.wake_up(), [client.read(a, ranges[1])]);
    client.not_interested(a);
    let commands = client.wait(10);
    assert_eq!(commands.last(), Some(&choke(a)));
    // They would all be read by now
    assert_eq!(client.wait(60), []);
}
