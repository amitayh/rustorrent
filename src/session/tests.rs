mod uploads;

use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::Duration;

use bit_set::BitSet;
use futures::{FutureExt, SinkExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufStream, DuplexStream, ReadBuf, duplex};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::{JoinHandle, yield_now};
use tokio::time::{Instant, sleep, timeout};
use tokio_stream::StreamExt;
use tokio_util::bytes::Bytes;
use tokio_util::codec::Framed;

use super::handshake::{initiate, respond};
use super::*;
use crate::core::PeerId;
use crate::fixtures::{ALICE, SlowDisk, TempDir, alice, test_metainfo, with_one_blocking_thread};
use crate::geometry::tests::pieces_at;
use crate::geometry::{BlockId, PieceIndex};
use crate::message::{Handshake, MessageCodec, WireRange};
use crate::storage::config::StorageConfig;
use crate::swarm::event::{FromPeer, SessionIds};

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_mins(1);

/// Longer than any test lets a session run
const FOREVER: Duration = Duration::from_mins(100);

/// Room for everything a test sends
const ROOMY: usize = 1024 * 1024;

/// A session for the Alice torrent: 6 pieces of 2 blocks, but the last one is
/// a single block of 6757 bytes. All of it is on disk. The test plays both the
/// peer and the swarm.
struct Session {
    id: SessionId,
    geometry: Arc<Geometry>,
    store: Arc<PieceStore>,
    /// The peer's end of the connection
    peer: Framed<DuplexStream, MessageCodec>,
    /// The client's ends of the channels
    to_peer: UnboundedSender<ToPeer>,
    events: mpsc::Receiver<Event>,
    end: JoinHandle<SessionEnd>,
    started: Instant,
    folder: TempDir,
}

impl Session {
    /// A session with room for `buffer` bytes on their way in each direction
    async fn start(buffer: usize) -> Self {
        Self::with_events(buffer, 100).await
    }

    /// The client has room for `events` events
    async fn with_events(buffer: usize, events: usize) -> Self {
        let (ours, theirs) = duplex(buffer);
        Self::over(ours, theirs, events).await
    }

    /// Like [`Self::start`], but not with the default config
    async fn with_config(buffer: usize, config: SessionConfig) -> Self {
        let (ours, theirs) = duplex(buffer);
        Self::over_with_config(ours, theirs, 100, config).await
    }

    async fn over<S>(ours: S, theirs: DuplexStream, events: usize) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::over_with_config(ours, theirs, events, SessionConfig::default()).await
    }

    async fn over_with_config<S>(
        ours: S,
        theirs: DuplexStream,
        events: usize,
        config: SessionConfig,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let no_limit = RateLimit::new(MaxRate::Unlimited);
        Self::over_with_limits(ours, theirs, events, config, no_limit, MaxRate::Unlimited).await
    }

    async fn over_with_limits<S>(
        ours: S,
        theirs: DuplexStream,
        events: usize,
        config: SessionConfig,
        upload_limit: RateLimit,
        upload_rate_per_peer: MaxRate,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let folder = TempDir::with_alice("session");
        let info = test_metainfo().info;
        let geometry = Arc::new(Geometry::new(&info).unwrap());
        let (store, _) = PieceStore::open(
            info.clone(),
            Arc::clone(&geometry),
            folder.path(),
            StorageConfig::default(),
        )
        .unwrap();
        let store = Arc::new(store);
        let context = SessionContext {
            geometry: Arc::clone(&geometry),
            store: Arc::clone(&store),
            config,
            upload_limit,
            upload_rate_per_peer,
        };

        let handshake = || Handshake::new(info.info_hash.clone(), PeerId::random());
        let (us, them) = (handshake(), handshake());
        let (ours, theirs) = tokio::join!(initiate(ours, &us), respond(theirs, &them));
        let theirs = theirs.unwrap().into_stream();

        let id = SessionIds::default().next_id();
        let (to_peer, to_peer_rx) = mpsc::unbounded_channel();
        let (events_tx, events) = mpsc::channel(events);
        let end = tokio::spawn(run(id, ours.unwrap(), to_peer_rx, events_tx, context));
        Self {
            id,
            // It may ask for more than a block at once
            peer: Framed::new(theirs, MessageCodec::new(64 * 1024)),
            geometry,
            store,
            to_peer,
            events,
            end,
            started: Instant::now(),
            folder,
        }
    }

    fn piece(&self, index: usize) -> PieceIndex {
        self.geometry.piece(index).unwrap()
    }

    fn block(&self, piece: usize, index: usize) -> BlockId {
        self.geometry.blocks(self.piece(piece)).nth(index).unwrap()
    }

    /// The swarm sends `message`
    fn send(&self, message: ToPeer) {
        self.to_peer.send(message).unwrap();
    }

    /// The peer sends `message`
    async fn peer_sends(&mut self, message: Message) {
        let sent = timeout(FOREVER, self.peer.send(message)).await;
        sent.expect("the session doesn't read").unwrap();
    }

    /// The next message that reaches the peer
    async fn sent(&mut self) -> Message {
        let message = timeout(FOREVER, self.peer.next()).await;
        let message = message.expect("nothing is sent");
        message.expect("the session hung up").unwrap()
    }

    /// The next message that reaches the swarm
    async fn received(&mut self) -> FromPeer {
        let event = timeout(FOREVER, self.events.recv()).await;
        let event = event.expect("nothing is received");
        match event.expect("the session ended") {
            Event::Received(id, message) => {
                assert_eq!(id, self.id);
                message
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    /// How the session ends, and after how long
    async fn end(&mut self) -> (SessionEnd, Duration) {
        let end = timeout(FOREVER, &mut self.end).await;
        let end = end.expect("the session goes on").unwrap();
        (end, self.started.elapsed())
    }
}

/// A block message with zeros
fn block_message(piece: usize, offset: usize, length: usize) -> Message {
    Message::Block {
        piece,
        offset,
        data: vec![0; length].into(),
    }
}

fn assert_idle_at((end, time): (SessionEnd, Duration), expected: Duration) {
    assert!(matches!(end, SessionEnd::Idle), "{end:?}");
    assert_time(time, expected);
}

/// The time is right, give or take the timer's precision
fn assert_time(time: Duration, expected: Duration) {
    assert!(
        time >= expected && time < expected + SECOND,
        "after {time:?} instead of {expected:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn passes_on_what_the_peer_sends() {
    let mut session = Session::start(ROOMY).await;
    let data = Bytes::from(vec![7; 6757]);
    let bitfield = BitSet::from_bytes(&[0b1010_0100]);
    for message in [
        Message::Bitfield(bitfield),
        Message::Interested,
        Message::NotInterested,
        Message::Unchoke,
        Message::Have(3),
        Message::Block {
            piece: 5,
            offset: 0,
            data: data.clone(),
        },
        Message::Choke,
    ] {
        session.peer_sends(message).await;
    }

    for expected in [
        FromPeer::Bitfield(pieces_at(&session.geometry, &[0, 2, 5])),
        FromPeer::Interested,
        FromPeer::NotInterested,
        FromPeer::Unchoke,
        FromPeer::Have(session.piece(3)),
        FromPeer::Block {
            block: session.block(5, 0),
            data,
        },
        FromPeer::Choke,
    ] {
        assert_eq!(session.received().await, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn ignores_messages_with_nothing_for_the_swarm() {
    let mut session = Session::start(ROOMY).await;
    for message in [
        Message::KeepAlive,
        Message::Port(6881),
        Message::Request(WireRange::new(0, 0, 16_384)),
        Message::Cancel(WireRange::new(0, 0, 16_384)),
        // Not in the torrent
        Message::Request(WireRange::new(6, 0, 1)),
        Message::Cancel(WireRange::new(0, 32_768, 1)),
        Message::Request(WireRange::new(0, 0, 0)),
        Message::Have(1),
    ] {
        session.peer_sends(message).await;
    }
    assert_eq!(session.received().await, FromPeer::Have(session.piece(1)));
}

#[tokio::test(start_paused = true)]
async fn sends_what_the_swarm_asks_for() {
    let mut session = Session::start(ROOMY).await;
    session.send(ToPeer::Bitfield(pieces_at(&session.geometry, &[0, 5])));
    session.send(ToPeer::Interested);
    session.send(ToPeer::Request(session.block(0, 1)));
    session.send(ToPeer::Request(session.block(5, 0)));
    session.send(ToPeer::Cancel(session.block(0, 1)));
    session.send(ToPeer::Have(session.piece(4)));
    session.send(ToPeer::NotInterested);
    session.send(ToPeer::Unchoke);
    session.send(ToPeer::Choke);

    for expected in [
        Message::Bitfield(BitSet::from_bytes(&[0b1000_0100])),
        Message::Interested,
        Message::Request(WireRange::new(0, 16_384, 16_384)),
        Message::Request(WireRange::new(5, 0, 6757)),
        Message::Cancel(WireRange::new(0, 16_384, 16_384)),
        Message::Have(4),
        Message::NotInterested,
        Message::Unchoke,
        Message::Choke,
    ] {
        assert_eq!(session.sent().await, expected);
    }
}

/// If a stuck write stopped the reading, two clients could wait for each
/// other to read, for ever
#[tokio::test(start_paused = true)]
async fn a_peer_that_never_reads_is_still_heard() {
    let mut session = Session::start(64).await;
    for _ in 0..100 {
        session.send(ToPeer::Request(session.block(0, 0)));
    }
    // Until the write is stuck
    sleep(SECOND).await;

    session.peer_sends(Message::Have(2)).await;
    assert_eq!(session.received().await, FromPeer::Have(session.piece(2)));
}

#[tokio::test(start_paused = true)]
async fn a_client_that_is_busy_still_reaches_the_peer() {
    let mut session = Session::with_events(64, 1).await;
    // One in the queue, and one that waits for room in it
    session.peer_sends(Message::Have(0)).await;
    session.peer_sends(Message::Have(1)).await;
    sleep(SECOND).await;

    session.send(ToPeer::Interested);
    assert_eq!(session.sent().await, Message::Interested);
    assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
    assert_eq!(session.received().await, FromPeer::Have(session.piece(1)));
}

#[tokio::test(start_paused = true)]
async fn a_client_that_is_busy_slows_the_peer_down() {
    let mut session = Session::with_events(64, 1).await;
    session.peer_sends(block_message(0, 0, 16_384)).await;
    session.peer_sends(block_message(0, 16_384, 16_384)).await;
    let third = session.peer.send(block_message(1, 0, 16_384));
    assert!(timeout(MINUTE, third).await.is_err());
}

/// Other tasks on the same thread have to get their turn, and so do our own
/// messages
#[tokio::test(start_paused = true)]
async fn a_flood_of_ignored_messages_holds_nothing_up() {
    let mut session = Session::start(ROOMY).await;
    let keep_alives = vec![0; 100_000 * 4];
    let peer = session.peer.get_mut();
    peer.write_all(&keep_alives).await.unwrap();
    session.peer_sends(Message::Have(0)).await;

    // The session has one turn each time that we yield
    for _ in 0..200 {
        session.send(ToPeer::Interested);
        yield_now().await;
        let sent = session.peer.next().now_or_never();
        let sent = sent.expect("our message has to wait").unwrap();
        assert_eq!(sent.unwrap(), Message::Interested);
    }
    assert!(session.events.is_empty(), "the flood took too few turns");
    assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
}

#[tokio::test(start_paused = true)]
async fn a_block_in_many_parts_survives_our_own_messages() {
    let mut session = Session::start(64).await;
    let data: Vec<u8> = (0..16_384).map(|i| i as u8).collect();
    let data = Bytes::from(data);
    let mut wire = Vec::new();
    wire.extend_from_slice(&(9 + 16_384u32).to_be_bytes());
    wire.push(7);
    wire.extend_from_slice(&[0; 8]);
    wire.extend_from_slice(&data);

    for (index, part) in wire.chunks(1000).enumerate() {
        session.peer.get_mut().write_all(part).await.unwrap();
        session.send(ToPeer::Have(session.piece(index % 6)));
        assert_eq!(session.sent().await, Message::Have(index % 6));
    }

    let block = session.block(0, 0);
    assert_eq!(session.received().await, FromPeer::Block { block, data });
}

/// The time must not start only at the peer's first message
#[tokio::test(start_paused = true)]
async fn a_peer_silent_since_the_handshake_is_idle() {
    let mut session = Session::start(ROOMY).await;
    assert_idle_at(session.end().await, 4 * MINUTE);
}

#[tokio::test(start_paused = true)]
async fn silence_counts_from_the_last_message() {
    let mut session = Session::start(ROOMY).await;
    // Also messages that the swarm doesn't get
    for message in [
        Message::KeepAlive,
        Message::Port(1),
        Message::Request(WireRange::new(0, 0, 1)),
    ] {
        sleep(3 * MINUTE).await;
        session.peer_sends(message).await;
    }
    assert_idle_at(session.end().await, 13 * MINUTE);
}

#[tokio::test(start_paused = true)]
async fn waiting_for_the_client_is_not_the_peers_silence() {
    let mut session = Session::with_events(ROOMY, 1).await;
    // One in the queue, and one that waits for room in it
    for index in 0..2 {
        session.peer_sends(Message::Have(index)).await;
    }
    sleep(10 * MINUTE).await;

    for index in 0..2 {
        let piece = session.piece(index);
        assert_eq!(session.received().await, FromPeer::Have(piece));
    }
    assert_idle_at(session.end().await, 14 * MINUTE);
}

#[tokio::test(start_paused = true)]
async fn without_an_idle_timeout_a_peer_may_do_nothing_for_ever() {
    let config = SessionConfig {
        idle_timeout: Duration::MAX,
        ..SessionConfig::default()
    };
    let mut session = Session::with_config(64, config).await;
    // It doesn't read either, so the write is stuck
    for _ in 0..100 {
        session.send(ToPeer::Request(session.block(0, 0)));
    }
    sleep(24 * 60 * MINUTE).await;

    session.peer_sends(Message::Have(0)).await;
    assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
}

#[tokio::test(start_paused = true)]
async fn a_keep_alive_goes_out_after_two_quiet_minutes() {
    let mut session = Session::start(ROOMY).await;
    assert_eq!(session.sent().await, Message::KeepAlive);
    assert_eq!(session.started.elapsed().as_secs(), 120);

    sleep(100 * SECOND).await;
    session.send(ToPeer::Interested);
    assert_eq!(session.sent().await, Message::Interested);
    for seconds in [220 + 120, 220 + 240] {
        // What the peer sends doesn't make us less quiet
        session.peer_sends(Message::KeepAlive).await;
        assert_eq!(session.sent().await, Message::KeepAlive);
        assert_eq!(session.started.elapsed().as_secs(), seconds);
    }
}

#[tokio::test(start_paused = true)]
async fn without_a_keep_alive_interval_none_goes_out() {
    let config = SessionConfig {
        keep_alive_interval: Duration::MAX,
        ..SessionConfig::default()
    };
    let mut session = Session::with_config(ROOMY, config).await;
    for _ in 0..10 {
        sleep(3 * MINUTE).await;
        session.peer_sends(Message::KeepAlive).await;
    }
    session.send(ToPeer::Interested);
    assert_eq!(session.sent().await, Message::Interested);
}

#[tokio::test(start_paused = true)]
async fn a_stuck_write_ends_the_session() {
    let mut session = Session::start(64).await;
    sleep(MINUTE).await;
    for minute in 0..5 {
        // The write is stuck from the first round. Neither more to send nor
        // a peer that is there makes a difference.
        for _ in 0..10 {
            session.send(ToPeer::Request(session.block(0, 0)));
        }
        if minute < 4 {
            session.peer_sends(Message::KeepAlive).await;
            sleep(MINUTE).await;
        }
    }
    let (end, time) = session.end().await;
    assert!(matches!(end, SessionEnd::NotReading), "{end:?}");
    assert_time(time, 5 * MINUTE);
}

/// The session ends when more than `max_unsent_bytes` wait, and 9 bytes for each of the
/// 6 pieces.
async fn only_so_much_waits_for_the_peer(config: SessionConfig, max_unsent_bytes: usize) {
    // The first 5 requests of 17 bytes fill the connection
    let mut session = Session::with_config(5 * 17, config).await;
    let request = || ToPeer::Request(session.block(0, 0));
    for _ in 0..5 {
        session.send(request());
    }
    sleep(SECOND).await;

    let limit = max_unsent_bytes + 6 * 9;
    let requests = (limit - 4 * 9) / 17;
    assert_eq!(requests * 17 + 4 * 9, limit);
    for _ in 0..requests {
        session.send(request());
    }
    for index in 0..4 {
        session.send(ToPeer::Have(session.piece(index)));
    }
    sleep(SECOND).await;
    session.peer_sends(Message::Have(0)).await;
    assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));

    session.send(ToPeer::Choke);
    let (end, time) = session.end().await;
    assert!(matches!(end, SessionEnd::NotReading), "{end:?}");
    assert_time(time, 2 * SECOND);
}

/// Such as one that chokes and unchokes us all the time, which makes the swarm send
/// it the same requests over and over
#[tokio::test(start_paused = true)]
async fn too_much_waiting_for_the_peer_ends_the_session() {
    only_so_much_waits_for_the_peer(SessionConfig::default(), 1024 * 1024).await;
}

#[tokio::test(start_paused = true)]
async fn the_config_says_how_much_may_wait_for_the_peer() {
    let config = SessionConfig {
        max_unsent_bytes: 1019,
        ..SessionConfig::default()
    };
    only_so_much_waits_for_the_peer(config, 1019).await;
}

#[tokio::test(start_paused = true)]
async fn without_a_limit_any_number_of_bytes_may_wait_for_the_peer() {
    let config = SessionConfig {
        max_unsent_bytes: usize::MAX,
        ..SessionConfig::default()
    };
    let mut session = Session::with_config(64, config).await;
    // 17 bytes each, so over the default limit
    for _ in 0..100_000 {
        session.send(ToPeer::Request(session.block(0, 0)));
    }
    sleep(SECOND).await;

    session.peer_sends(Message::Have(0)).await;
    assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
}

#[tokio::test(start_paused = true)]
async fn a_write_that_is_only_slow_goes_on() {
    let mut session = Session::start(64).await;
    for _ in 0..20 {
        session.send(ToPeer::Request(session.block(0, 0)));
    }
    // 17 bytes each, and the peer takes one every 3 minutes
    for _ in 0..20 {
        sleep(3 * MINUTE).await;
        session.peer_sends(Message::KeepAlive).await;
        let mut request = [0; 17];
        let peer = session.peer.get_mut();
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request[..5], [0, 0, 0, 13, 6]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_hangs_up_is_closed() {
    let mut session = Session::start(ROOMY).await;
    session.peer.get_mut().shutdown().await.unwrap();
    let (end, _) = session.end().await;
    assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");

    // Halfway through a block
    let mut session = Session::start(ROOMY).await;
    let part = [0, 0, 0x40, 9, 7, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3];
    session.peer.get_mut().write_all(&part).await.unwrap();
    session.peer.get_mut().shutdown().await.unwrap();
    let (end, _) = session.end().await;
    assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");
}

#[tokio::test(start_paused = true)]
async fn the_last_blocks_of_a_peer_that_hangs_up_arrive() {
    let Session {
        mut peer,
        to_peer,
        mut events,
        end,
        geometry,
        ..
    } = Session::with_events(ROOMY, 1).await;
    let blocks: Vec<_> = geometry
        .pieces()
        .flat_map(|piece| geometry.blocks(piece))
        .collect();
    for block in &blocks {
        let range = geometry.wire_range(*block);
        let message = block_message(range.piece, range.offset, range.length);
        peer.send(message).await.unwrap();
    }
    drop(peer);
    // Writing to it fails from here on, while most blocks are still to be read
    to_peer.send(ToPeer::Interested).unwrap();
    sleep(SECOND).await;

    for expected in blocks {
        match timeout(FOREVER, events.recv()).await {
            Ok(Some(Event::Received(_, FromPeer::Block { block, .. }))) => {
                assert_eq!(block, expected);
            }
            other => panic!("{expected:?} is lost, got {other:?}"),
        }
    }
    let end = timeout(FOREVER, end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");
}

#[tokio::test(start_paused = true)]
async fn a_message_that_cannot_be_about_the_torrent_ends_the_session() {
    for message in [
        Message::Have(6),
        Message::Have(u32::MAX as usize),
        // A spare bit, and a byte too many or too few
        Message::Bitfield(BitSet::from_bytes(&[0b0000_0010])),
        Message::Bitfield(BitSet::from_bytes(&[0, 0])),
        Message::Bitfield(BitSet::from_bytes(&[])),
        block_message(6, 0, 16_384),
        block_message(0, 1, 16_384),
        block_message(0, 32_768, 16_384),
        // Not the size of the block that is there
        block_message(0, 0, 16_383),
        block_message(0, 0, 0),
        block_message(5, 0, 16_384),
    ] {
        let mut session = Session::start(ROOMY).await;
        session.peer_sends(message.clone()).await;
        match session.end().await {
            (SessionEnd::Invalid(invalid), _) => assert_eq!(invalid, message),
            (other, _) => panic!("{message:?} ends in {other:?}"),
        }
        assert_eq!(session.events.recv().await, None, "{message:?} got through");
    }
}

#[tokio::test(start_paused = true)]
async fn bytes_that_are_no_message_end_the_session() {
    for bytes in [
        // No such message
        &[0, 0, 0, 1, 99][..],
        // A choke with a payload, and a have without one
        &[0, 0, 0, 2, 0, 0],
        &[0, 0, 0, 1, 4],
        // A block of 16 KiB and a byte. The rest doesn't have to arrive.
        &[0, 0, 0x40, 10, 7],
    ] {
        let mut session = Session::start(ROOMY).await;
        session.peer.get_mut().write_all(bytes).await.unwrap();
        let (end, time) = session.end().await;
        assert!(matches!(end, SessionEnd::Io(_)), "{bytes:?}: {end:?}");
        assert!(time < SECOND);
    }
}

#[tokio::test(start_paused = true)]
async fn the_session_ends_when_the_client_is_done_with_it() {
    // Again and again, because `select!` can get the order right by chance
    for _ in 0..50 {
        let mut session = Session::start(ROOMY).await;
        session.send(ToPeer::Have(session.piece(0)));
        drop(session.to_peer);
        let end = timeout(SECOND, session.end).await.unwrap().unwrap();
        assert!(matches!(end, SessionEnd::ClientGone), "{end:?}");
        // The peer has room for what was sent before
        let last = session.peer.next().await.expect("the last message is lost");
        assert_eq!(last.unwrap(), Message::Have(0));
        assert!(session.peer.next().await.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn a_stuck_write_does_not_hide_that_the_client_is_done() {
    let session = Session::start(64).await;
    for _ in 0..100 {
        session.send(ToPeer::Request(session.block(0, 0)));
    }
    sleep(SECOND).await;
    drop(session.to_peer);
    let end = timeout(SECOND, session.end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::ClientGone), "{end:?}");
}

#[tokio::test(start_paused = true)]
async fn the_session_ends_when_nobody_listens() {
    // The peer is silent
    let session = Session::start(ROOMY).await;
    drop(session.events);
    let end = timeout(SECOND, session.end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::ClientGone), "{end:?}");

    // A message waits for room
    let mut session = Session::with_events(ROOMY, 1).await;
    session.peer_sends(Message::Choke).await;
    session.peer_sends(Message::Choke).await;
    sleep(SECOND).await;
    drop(session.events);
    let end = timeout(SECOND, session.end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::ClientGone), "{end:?}");
}

/// Notes how many bytes each read and write carries, and can break for writing only
struct Recorder {
    stream: DuplexStream,
    reads: Arc<Mutex<Vec<usize>>>,
    writes: Arc<Mutex<Vec<usize>>>,
    /// After this many writes, all others fail
    max_writes: usize,
}

impl Recorder {
    fn new(stream: DuplexStream, max_writes: usize) -> Self {
        Self {
            stream,
            reads: Arc::default(),
            writes: Arc::default(),
            max_writes,
        }
    }
}

impl AsyncRead for Recorder {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let polled = Pin::new(&mut self.stream).poll_read(cx, buf);
        self.reads.lock().unwrap().push(buf.filled().len() - before);
        polled
    }
}

impl AsyncWrite for Recorder {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let mut writes = self.writes.lock().unwrap();
        if writes.len() == self.max_writes {
            return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
        }
        writes.push(buf.len());
        drop(writes);
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[tokio::test(start_paused = true)]
async fn messages_that_are_ready_together_go_out_in_one_write() {
    let (ours, theirs) = duplex(ROOMY);
    let recorder = Recorder::new(ours, usize::MAX);
    let writes = Arc::clone(&recorder.writes);
    let mut session = Session::over(recorder, theirs, 1).await;
    for _ in 0..64 {
        session.send(ToPeer::Request(session.block(0, 0)));
    }
    for _ in 0..64 {
        session.sent().await;
    }
    // The handshake, and the requests of 17 bytes each
    assert_eq!(*writes.lock().unwrap(), [68, 64 * 17]);
}

#[tokio::test(start_paused = true)]
async fn the_config_says_how_much_one_read_takes() {
    for read_buffer_size in [1000, 300_000] {
        let (ours, theirs) = duplex(ROOMY);
        let recorder = Recorder::new(ours, usize::MAX);
        let reads = Arc::clone(&recorder.reads);
        let config = SessionConfig {
            read_buffer_size,
            ..SessionConfig::default()
        };
        let mut session = Session::over_with_config(recorder, theirs, 1, config).await;

        let keep_alives = vec![0; 100_000 * 4];
        let peer = session.peer.get_mut();
        peer.write_all(&keep_alives).await.unwrap();
        session.peer_sends(Message::Have(0)).await;
        assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));

        assert_eq!(reads.lock().unwrap().iter().max(), Some(&read_buffer_size));
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_may_be_longer_than_the_read_buffer() {
    let config = SessionConfig {
        read_buffer_size: 0,
        ..SessionConfig::default()
    };
    let mut session = Session::with_config(ROOMY, config).await;
    for offset in [0, 16_384] {
        session.peer_sends(block_message(0, offset, 16_384)).await;
    }

    for index in 0..2 {
        let block = session.block(0, index);
        let data = vec![0; 16_384].into();
        assert_eq!(session.received().await, FromPeer::Block { block, data });
    }
}

/// A session that can write only its handshake, and has just failed to write more
async fn failed_to_write() -> Session {
    let (ours, theirs) = duplex(ROOMY);
    let session = Session::over(Recorder::new(ours, 1), theirs, 1).await;
    session.send(ToPeer::Interested);
    sleep(SECOND).await;
    session
}

#[tokio::test(start_paused = true)]
async fn a_peer_we_cannot_write_to_is_heard_for_four_minutes() {
    let mut session = failed_to_write().await;
    for _ in 0..4 {
        // More from the swarm and from the peer doesn't extend the time
        session.send(ToPeer::Interested);
        session.peer_sends(Message::Have(0)).await;
        assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
        sleep(59 * SECOND).await;
    }
    let (end, time) = session.end().await;
    let SessionEnd::Io(err) = end else {
        panic!("{end:?}");
    };
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);
    assert_time(time, 4 * MINUTE);
}

#[tokio::test(start_paused = true)]
async fn a_failed_write_does_not_hide_that_the_client_is_done() {
    let session = failed_to_write().await;
    drop(session.to_peer);
    let end = timeout(SECOND, session.end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::ClientGone), "{end:?}");
}

/// Such as an encrypted connection, which sends whole packets
#[tokio::test(start_paused = true)]
async fn nothing_stays_behind_in_a_stream_that_buffers() {
    let (ours, theirs) = duplex(ROOMY);
    let mut session = Session::over(BufStream::new(ours), theirs, 1).await;
    session.send(ToPeer::Interested);
    let sent = timeout(SECOND, session.sent()).await;
    assert_eq!(sent.unwrap(), Message::Interested);
}
