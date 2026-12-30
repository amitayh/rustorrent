use std::num::NonZeroUsize;

use super::*;
use crate::core::TransferRate;

impl Session {
    /// A session that serves the peer, with the upload limit of all sessions and the
    /// rate of this one
    async fn serving_within(total: &RateLimit, rate: MaxRate) -> Self {
        let (ours, theirs) = duplex(ROOMY);
        let config = SessionConfig::default();
        let session = Self::over_with_limits(ours, theirs, 100, config, total.clone(), rate);
        let mut session = session.await;
        session.serve().await;
        session
    }

    /// A session that sends at most `rate` bytes of blocks per second
    async fn serving_at(rate: u64) -> Self {
        let no_limit = RateLimit::new(MaxRate::Unlimited);
        Self::serving_within(&no_limit, bytes_per_second(rate)).await
    }

    /// The swarm announces all pieces and unchokes the peer, which knows it
    async fn serve(&mut self) {
        let all: Vec<_> = self.geometry.pieces().map(usize::from).collect();
        self.send(ToPeer::Bitfield(pieces_at(&self.geometry, &all)));
        self.send(ToPeer::Unchoke);
        assert!(matches!(self.sent().await, Message::Bitfield(_)));
        assert_eq!(self.sent().await, Message::Unchoke);
    }

    /// The peer sends a request for each of `ranges`
    async fn peer_requests(&mut self, ranges: &[WireRange]) {
        for range in ranges {
            self.peer_sends(Message::Request(*range)).await;
        }
    }

    /// The next messages that reach the peer are the blocks at `ranges`
    async fn assert_blocks_sent(&mut self, ranges: &[WireRange]) {
        for range in ranges {
            assert_eq!(self.sent().await, block_at(*range));
        }
    }

    /// The next messages are the blocks at `ranges`. Returns when each of them reached
    /// the peer.
    async fn arrivals(&mut self, ranges: &[WireRange]) -> Vec<Duration> {
        let mut times = Vec::new();
        for range in ranges {
            self.assert_blocks_sent(&[*range]).await;
            times.push(self.started.elapsed());
        }
        times
    }

    /// Nothing that was sent before still has to reach the peer
    async fn assert_nothing_else_sent(&mut self) {
        // Until all is quiet
        sleep(SECOND).await;
        self.send(ToPeer::Interested);
        assert_eq!(self.sent().await, Message::Interested);
    }

    /// The session handles all that the peer sent, for when time isn't paused
    async fn settle(&mut self) {
        self.peer_sends(Message::Have(0)).await;
        assert_eq!(self.received().await, FromPeer::Have(self.piece(0)));
        // The writer may still have to handle it
        for _ in 0..10 {
            yield_now().await;
        }
    }

    /// The sizes of the uploads that the swarm was told about so far. Nothing else
    /// happened.
    async fn uploaded(&mut self) -> Vec<usize> {
        // Until all is quiet
        sleep(SECOND).await;
        let mut uploaded = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Uploaded { to, bytes } => {
                    assert_eq!(to, self.id);
                    uploaded.push(bytes);
                }
                other => panic!("unexpected {other:?}"),
            }
            // Room for the next
            sleep(SECOND).await;
        }
        uploaded
    }
}

fn bytes_per_second(bytes: u64) -> MaxRate {
    MaxRate::AtMost(TransferRate::from_bytes_per_second(bytes))
}

/// The answer to a request for `range`
fn block_at(range: WireRange) -> Message {
    let start = range.piece * 32_768 + range.offset;
    Message::Block {
        piece: range.piece,
        offset: range.offset,
        data: Bytes::copy_from_slice(&alice()[start..start + range.length]),
    }
}

/// This many different ranges of 100 bytes, more than fits in a buffer of 64
fn small_ranges(count: usize) -> Vec<WireRange> {
    (0..count)
        .map(|index| WireRange::new(index % 5, index, 100))
        .collect()
}

/// A session that serves `ranges`, and is stuck in the middle of the first. The
/// next 4 are read from disk, and the others wait.
async fn stuck_uploading(ranges: &[WireRange]) -> Session {
    let mut session = Session::start(64).await;
    session.serve().await;
    session.peer_requests(ranges).await;
    sleep(SECOND).await;
    session
}

#[tokio::test(start_paused = true)]
async fn uploads_what_the_peer_asks_for_in_that_order() {
    let mut session = Session::start(ROOMY).await;
    session.serve().await;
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
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges).await;

    // It may ask again for what it got
    session.peer_requests(&ranges[..1]).await;
    session.assert_blocks_sent(&ranges[..1]).await;
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn ignores_upload_requests_that_make_no_sense() {
    let mut session = Session::start(ROOMY).await;
    session.serve().await;
    let good = WireRange::new(0, 0, 8);
    session
        .peer_requests(&[
            WireRange::new(6, 0, 1),
            WireRange::new(0, 0, 0),
            WireRange::new(0, 32_767, 2),
            WireRange::new(u32::MAX as usize, u32::MAX as usize, u32::MAX as usize),
            good,
        ])
        .await;
    session.assert_blocks_sent(&[good]).await;
    session.assert_nothing_else_sent().await;
}

/// The session starts out choking the peer
#[tokio::test(start_paused = true)]
async fn an_upload_request_made_while_choked_is_ignored_for_good() {
    let range = WireRange::new(0, 0, 8);
    let mut session = Session::start(ROOMY).await;
    session.send(ToPeer::Have(session.piece(0)));
    assert_eq!(session.sent().await, Message::Have(0));
    session.peer_requests(&[range]).await;
    sleep(SECOND).await;
    session.send(ToPeer::Unchoke);
    assert_eq!(session.sent().await, Message::Unchoke);
    session.assert_nothing_else_sent().await;

    session.send(ToPeer::Choke);
    assert_eq!(session.sent().await, Message::Choke);
    session.peer_requests(&[range]).await;
    // Its turn comes after the session read the request, and before the writer
    // looks at that
    let to_peer = session.to_peer.clone();
    tokio::spawn(async move { to_peer.send(ToPeer::Unchoke).unwrap() });
    assert_eq!(session.sent().await, Message::Unchoke);
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn uploads_only_pieces_that_we_announced() {
    let mut session = Session::start(ROOMY).await;
    session.send(ToPeer::Bitfield(pieces_at(&session.geometry, &[1])));
    session.send(ToPeer::Unchoke);
    session.sent().await;
    session.sent().await;
    let ranges = [0, 1, 2].map(|piece| WireRange::new(piece, 0, 8));
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges[1..2]).await;
    session.assert_nothing_else_sent().await;

    session.send(ToPeer::Have(session.piece(2)));
    assert_eq!(session.sent().await, Message::Have(2));
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges[1..]).await;
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn a_repeated_upload_request_is_served_once() {
    let ranges = small_ranges(8);
    let mut session = stuck_uploading(&ranges).await;
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges).await;
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_upload_request_is_not_served() {
    let ranges = small_ranges(8);
    let mut session = stuck_uploading(&ranges).await;
    // Too late for the first. The others are one that is read, and one that waits.
    for index in [0, 2, 6] {
        session.peer_sends(Message::Cancel(ranges[index])).await;
    }
    // Not requested, or not in the torrent
    for range in [WireRange::new(0, 0, 101), WireRange::new(6, 0, 1)] {
        session.peer_sends(Message::Cancel(range)).await;
    }
    sleep(SECOND).await;

    for index in [0, 1, 3, 4, 5, 7] {
        session.assert_blocks_sent(&ranges[index..=index]).await;
    }
    session.assert_nothing_else_sent().await;

    // It may change its mind
    session.peer_requests(&ranges[2..3]).await;
    session.assert_blocks_sent(&ranges[2..3]).await;
}

/// While the peer has room for all that we send, nothing makes the writer wait
#[tokio::test(start_paused = true)]
async fn a_cancel_is_heard_while_blocks_go_out() {
    let mut session = Session::start(20_000).await;
    session.serve().await;
    let ranges = small_ranges(4);
    session.peer_requests(&[WireRange::new(0, 0, 32_768)]).await;
    session.peer_requests(&ranges).await;
    // The first block is stuck, and the others are read
    sleep(SECOND).await;

    // Before the session has its next turn, there is room for all blocks
    let mut first = vec![0; 13 + 32_768];
    let peer = session.peer.get_mut();
    peer.read_exact(&mut first[..20_000]).await.unwrap();
    for range in ranges {
        session.peer_sends(Message::Cancel(range)).await;
    }

    let peer = session.peer.get_mut();
    peer.read_exact(&mut first[20_000..]).await.unwrap();
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn a_choke_drops_the_upload_requests() {
    let ranges = small_ranges(8);
    let mut session = stuck_uploading(&ranges).await;
    session.send(ToPeer::Choke);
    session.assert_blocks_sent(&ranges[..1]).await;
    assert_eq!(session.sent().await, Message::Choke);
    session.assert_nothing_else_sent().await;

    session.send(ToPeer::Unchoke);
    assert_eq!(session.sent().await, Message::Unchoke);
    session.assert_nothing_else_sent().await;
    session.peer_requests(&ranges[3..5]).await;
    session.assert_blocks_sent(&ranges[3..5]).await;
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn a_second_unchoke_changes_nothing() {
    let ranges = small_ranges(8);
    let mut session = stuck_uploading(&ranges).await;
    session.send(ToPeer::Unchoke);
    session.assert_blocks_sent(&ranges[..1]).await;
    assert_eq!(session.sent().await, Message::Unchoke);
    session.assert_blocks_sent(&ranges[1..]).await;
}

/// The writer takes both at once
#[tokio::test(start_paused = true)]
async fn a_choke_that_is_over_at_once_still_drops_the_upload_requests() {
    let ranges = small_ranges(8);
    let mut session = stuck_uploading(&ranges).await;
    session.send(ToPeer::Choke);
    session.send(ToPeer::Unchoke);
    session.assert_blocks_sent(&ranges[..1]).await;
    assert_eq!(session.sent().await, Message::Choke);
    assert_eq!(session.sent().await, Message::Unchoke);
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn at_most_250_upload_requests_wait() {
    let ranges = small_ranges(300);
    let mut session = stuck_uploading(&ranges[..5]).await;
    session.peer_requests(&ranges[5..]).await;
    sleep(SECOND).await;
    // One was being sent, 4 were read, and 250 waited
    session.assert_blocks_sent(&ranges[..255]).await;
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn without_a_limit_any_number_of_upload_requests_wait() {
    let config = SessionConfig {
        max_upload_requests: NonZeroUsize::MAX,
        ..SessionConfig::default()
    };
    let ranges = small_ranges(300);
    // With room for 64 bytes, the first block is stuck, and the others have to wait
    let mut session = Session::with_config(64, config).await;
    session.serve().await;
    session.peer_requests(&ranges).await;
    sleep(SECOND).await;
    session.assert_blocks_sent(&ranges).await;
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn a_cancel_makes_room_for_another_upload_request() {
    let ranges = small_ranges(257);
    let mut session = stuck_uploading(&ranges[..5]).await;
    // As many as can wait
    session.peer_requests(&ranges[5..255]).await;
    session.peer_sends(Message::Cancel(ranges[100])).await;
    // There is room for the first of these
    session.peer_requests(&ranges[255..]).await;
    sleep(SECOND).await;

    session.assert_blocks_sent(&ranges[..100]).await;
    session.assert_blocks_sent(&ranges[101..256]).await;
    session.assert_nothing_else_sent().await;
}

/// Also when it asks for all of it at once
#[tokio::test(start_paused = true)]
async fn a_peer_that_asks_for_250_blocks_gets_them() {
    let ranges = small_ranges(250);
    let mut session = Session::start(ROOMY).await;
    session.serve().await;
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges).await;
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn a_flood_of_upload_requests_holds_nothing_up() {
    let mut session = Session::start(64).await;
    session.serve().await;
    let data = Bytes::from(vec![7; 6757]);
    for index in 0..10_000 {
        let range = WireRange::new(index % 5, index, 16_384);
        session.peer_sends(Message::Request(range)).await;
    }
    session
        .peer_sends(Message::Block {
            piece: 5,
            offset: 0,
            data: data.clone(),
        })
        .await;

    let block = session.block(5, 0);
    assert_eq!(session.received().await, FromPeer::Block { block, data });
}

#[tokio::test(start_paused = true)]
async fn the_swarm_hears_of_a_block_once_it_is_sent() {
    let ranges = small_ranges(2);
    let mut session = stuck_uploading(&ranges).await;
    assert!(session.uploaded().await.is_empty(), "too early");
    session.assert_blocks_sent(&ranges[..1]).await;
    assert_eq!(session.uploaded().await, [100]);
    session.assert_blocks_sent(&ranges[1..]).await;
    assert_eq!(session.uploaded().await, [100]);
}

#[tokio::test(start_paused = true)]
async fn a_client_that_is_busy_does_not_hold_up_the_uploads() {
    let ranges = small_ranges(50);
    let mut session = Session::with_events(ROOMY, 1).await;
    session.serve().await;
    // Fills the queue
    session.peer_sends(Message::Have(0)).await;
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges).await;
    session.send(ToPeer::Choke);
    assert_eq!(session.sent().await, Message::Choke);

    assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
    let uploaded = session.uploaded().await;
    assert_eq!(uploaded.iter().sum::<usize>(), 50 * 100);
    assert!(uploaded.len() <= 50, "{} events", uploaded.len());
}

/// A peer usually leaves as soon as it has all it wants
#[tokio::test(start_paused = true)]
async fn the_swarm_hears_of_all_uploads_to_a_peer_that_hangs_up() {
    // The client takes nothing until the peer is gone. It has room to hear of no
    // block, of some, or of all of them.
    for room in [1, 100, 1000] {
        let ranges = small_ranges(250);
        let mut session = Session::with_events(ROOMY, room).await;
        session.serve().await;
        session.peer_sends(Message::Have(0)).await;
        session.peer_requests(&ranges).await;
        session.assert_blocks_sent(&ranges).await;
        session.peer.get_mut().shutdown().await.unwrap();
        sleep(SECOND).await;

        assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
        let uploaded = session.uploaded().await;
        assert_eq!(uploaded.iter().sum::<usize>(), 250 * 100, "room for {room}");
        assert!(uploaded.iter().all(|bytes| *bytes > 0), "{uploaded:?}");
        let (end, _) = session.end().await;
        assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn uploads_that_nobody_can_hear_of_do_not_hold_up_the_end() {
    let ranges = small_ranges(50);
    let mut session = Session::with_events(ROOMY, 1).await;
    session.serve().await;
    session.peer_sends(Message::Have(0)).await;
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges).await;
    // The client leaves first
    drop(session.events);
    let end = timeout(SECOND, session.end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::ClientGone), "{end:?}");

    let mut session = Session::with_events(ROOMY, 1).await;
    session.serve().await;
    session.peer_sends(Message::Have(0)).await;
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges).await;
    // The peer leaves first, and the session waits for room to tell the swarm
    session.peer.get_mut().shutdown().await.unwrap();
    sleep(SECOND).await;
    assert!(!session.end.is_finished(), "the uploads are lost");
    let hung_up = timeout(SECOND, session.peer.next()).await;
    assert!(hung_up.expect("the peer has to wait too").is_none());
    drop(session.events);
    let end = timeout(SECOND, session.end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");
}

#[tokio::test(start_paused = true)]
async fn a_flood_does_not_hold_up_what_the_swarm_hears_of_uploads() {
    let range = WireRange::new(0, 0, 100);
    let mut session = Session::with_events(ROOMY, 1).await;
    session.serve().await;
    // Fills the queue, so that the upload has to wait for room in it
    session.peer_sends(Message::Have(0)).await;
    session.peer_requests(&[range]).await;
    session.assert_blocks_sent(&[range]).await;
    let keep_alives = vec![0; 100_000 * 4];
    let peer = session.peer.get_mut();
    peer.write_all(&keep_alives).await.unwrap();

    assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
    // Far fewer turns than it takes to read the flood
    for _ in 0..10 {
        yield_now().await;
    }
    let uploaded = Event::Uploaded {
        to: session.id,
        bytes: 100,
    };
    assert_eq!(session.events.try_recv(), Ok(uploaded));
}

/// The limit is for what the swarm sends, however much the peer asks for
#[tokio::test(start_paused = true)]
async fn a_block_on_its_way_takes_no_room_from_the_swarm() {
    for (length, taken) in [(32_768, 0), (32_768, 20_000), (100, 0)] {
        let mut session = stuck_uploading(&[WireRange::new(0, 0, length)]).await;
        let mut part = vec![0; taken];
        let peer = session.peer.get_mut();
        peer.read_exact(&mut part).await.unwrap();

        // As much as may wait, see `too_much_waiting_for_the_peer_ends_the_session`
        for _ in 0..(1024 * 1024 + 2 * 9) / 17 {
            session.send(ToPeer::Request(session.block(0, 0)));
        }
        for index in 0..4 {
            session.send(ToPeer::Have(session.piece(index)));
        }
        sleep(SECOND).await;
        session.peer_sends(Message::Have(0)).await;
        assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));

        session.send(ToPeer::Choke);
        let end = timeout(SECOND, session.end()).await;
        let (end, _) = end.expect("the session goes on");
        assert!(matches!(end, SessionEnd::NotReading), "{end:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_block_that_cannot_be_read_is_skipped() {
    let mut session = Session::start(ROOMY).await;
    session.serve().await;
    // Somebody cuts the file off after the first piece
    let path = session.folder.path().join(ALICE);
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_len(32_768).unwrap();

    // More than are read at once
    let mut ranges: Vec<_> = (0..10).map(|i| WireRange::new(1, i, 100)).collect();
    ranges.push(WireRange::new(0, 0, 100));
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges[10..]).await;
    session.assert_nothing_else_sent().await;
    assert_eq!(session.uploaded().await, [100]);
}

/// A read can't be stopped. If the ones that nobody waits for didn't count, a peer
/// could start any number of them.
#[test]
fn at_most_4_reads_go_on_even_if_they_are_cancelled() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let mut session = Session::start(ROOMY).await;
        session.serve().await;
        // The disk is stuck
        let (unblock, blocked) = std::sync::mpsc::channel::<()>();
        let disk = tokio::task::spawn_blocking(move || blocked.recv());
        // Every read holds on to the store
        let idle = Arc::strong_count(&session.store);

        let ranges = small_ranges(100);
        session.peer_requests(&ranges[..10]).await;
        session.settle().await;
        assert_eq!(Arc::strong_count(&session.store) - idle, 4);

        for range in &ranges[..10] {
            session.peer_sends(Message::Cancel(*range)).await;
        }
        for range in &ranges[10..] {
            session.peer_sends(Message::Request(*range)).await;
            session.settle().await;
            session.peer_sends(Message::Cancel(*range)).await;
        }
        session.settle().await;
        assert_eq!(Arc::strong_count(&session.store) - idle, 4);

        drop(unblock);
        disk.await.unwrap().unwrap_err();
        session.peer_requests(&ranges[..10]).await;
        let sent = session.assert_blocks_sent(&ranges[..10]);
        timeout(10 * SECOND, sent).await.expect("no read is left");
    });
}

#[test]
fn without_a_limit_any_number_of_blocks_are_read_ahead() {
    with_one_blocking_thread(async {
        let config = SessionConfig {
            reads_ahead: NonZeroUsize::MAX,
            ..SessionConfig::default()
        };
        let mut session = Session::with_config(ROOMY, config).await;
        session.serve().await;
        let disk = SlowDisk::occupy().await;
        // Every read holds on to the store
        let idle = Arc::strong_count(&session.store);

        let ranges = small_ranges(100);
        session.peer_requests(&ranges).await;
        session.settle().await;
        assert_eq!(Arc::strong_count(&session.store) - idle, 100);

        drop(disk);
        let sent = session.assert_blocks_sent(&ranges);
        timeout(10 * SECOND, sent).await.expect("they are not sent");
    });
}

#[tokio::test(start_paused = true)]
async fn a_peer_we_cannot_write_to_may_still_ask_for_uploads() {
    let mut session = failed_to_write().await;
    session.peer_requests(&small_ranges(300)).await;
    session.peer_sends(Message::Have(0)).await;
    assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
}

#[tokio::test(start_paused = true)]
async fn blocks_go_out_no_faster_than_the_limit_of_the_peer() {
    let ranges: Vec<_> = (0..5)
        .map(|piece| WireRange::new(piece, 0, 16_384))
        .collect();
    // A block is a second's worth, or two
    for (rate, seconds) in [(16_384, [0, 0, 1, 2, 3]), (8192, [0, 1, 3, 5, 7])] {
        let mut session = Session::serving_at(rate).await;
        session.peer_requests(&ranges).await;
        let arrivals = session.arrivals(&ranges).await;
        for (arrival, seconds) in arrivals.into_iter().zip(seconds) {
            assert_time(arrival, seconds * SECOND);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn sessions_share_the_total_limit() {
    let ranges = small_ranges(8);
    // A block per second
    let total = RateLimit::new(bytes_per_second(100));
    let mut one = Session::serving_within(&total, MaxRate::Unlimited).await;
    let mut other = Session::serving_within(&total, MaxRate::Unlimited).await;
    one.peer_requests(&ranges).await;
    other.peer_requests(&ranges).await;
    let (one, other) = tokio::join!(one.arrivals(&ranges), other.arrivals(&ranges));

    // One alone would take 6 seconds
    assert_time(one[7].max(other[7]), 14 * SECOND);
    for arrivals in [one, other] {
        assert!(arrivals[3] < 8 * SECOND, "{arrivals:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_peer_at_its_own_limit_takes_nothing_from_the_others() {
    let ranges = small_ranges(8);
    // A block per second
    let total = RateLimit::new(bytes_per_second(100));
    let mut slow = Session::serving_within(&total, bytes_per_second(1)).await;
    let mut fast = Session::serving_within(&total, MaxRate::Unlimited).await;
    slow.peer_requests(&ranges).await;
    fast.peer_requests(&ranges).await;
    // The first block of the slow one goes too, but no other
    assert_time(fast.arrivals(&ranges).await[7], 7 * SECOND);
}

#[tokio::test(start_paused = true)]
async fn other_messages_go_out_while_a_block_waits() {
    let mut session = Session::serving_at(1).await;
    let ranges = [WireRange::new(0, 0, 201), WireRange::new(1, 0, 201)];
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges[..1]).await;
    sleep(SECOND).await;

    session.send(ToPeer::Interested);
    assert_eq!(session.sent().await, Message::Interested);
    assert_time(session.started.elapsed(), SECOND);
    assert_eq!(session.sent().await, Message::KeepAlive);
    assert_time(session.started.elapsed(), SECOND + 2 * MINUTE);
    assert_time(session.arrivals(&ranges[1..]).await[0], 200 * SECOND);
}

#[tokio::test(start_paused = true)]
async fn a_block_that_is_cancelled_while_it_waits_leaves_its_turn_to_the_next() {
    let ranges = small_ranges(4);
    let mut session = Session::serving_at(100).await;
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges[..2]).await;
    sleep(SECOND / 2).await;
    session.peer_sends(Message::Cancel(ranges[2])).await;

    assert_time(session.arrivals(&ranges[3..]).await[0], SECOND);
    session.assert_nothing_else_sent().await;
}

#[tokio::test(start_paused = true)]
async fn a_choke_drops_the_blocks_that_wait_for_the_limit() {
    let ranges = small_ranges(8);
    let mut session = Session::serving_at(100).await;
    session.peer_requests(&ranges).await;
    session.assert_blocks_sent(&ranges[..2]).await;
    session.send(ToPeer::Choke);
    assert_eq!(session.sent().await, Message::Choke);
    // They would all be sent by now
    sleep(MINUTE).await;
    session.assert_nothing_else_sent().await;
}
