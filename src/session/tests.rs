use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};
use std::time::Duration;

use bit_set::BitSet;
use futures::{FutureExt, SinkExt};
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufStream, DuplexStream, ReadBuf, duplex,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_stream::StreamExt;
use tokio_util::bytes::Bytes;
use tokio_util::codec::Framed;

use super::handshake::{initiate, respond};
use super::*;
use crate::core::PeerId;
use crate::fixtures::test_metainfo;
use crate::geometry::tests::pieces_at;
use crate::geometry::{BlockId, ByteRange, PieceIndex};
use crate::message::{Handshake, MessageCodec, WireRange};
use crate::swarm::event::{FromPeer, SessionIds};

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_mins(1);

/// Longer than any test lets a session run
const FOREVER: Duration = Duration::from_mins(100);

/// Room for everything a test sends
const ROOMY: usize = 1024 * 1024;

/// The default of the client
const READ_BUFFER_SIZE: usize = 256 * 1024;

/// A session for the Alice torrent: 6 pieces of 2 blocks, but the last one is
/// a single block of 6757 bytes. The test plays both the peer and the swarm.
struct Session {
    id: SessionId,
    geometry: Arc<Geometry>,
    /// The peer's end of the connection
    peer: Framed<DuplexStream, MessageCodec>,
    /// The client's ends of the channels
    to_peer: UnboundedSender<ToPeer>,
    hang_up: CancellationToken,
    events: mpsc::Receiver<Event>,
    end: JoinHandle<SessionEnd>,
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

    async fn over<S: Stream>(ours: S, theirs: DuplexStream, events: usize) -> Self {
        Self::with_read_buffer(ours, theirs, events, READ_BUFFER_SIZE).await
    }

    async fn with_read_buffer<S: Stream>(
        ours: S,
        theirs: DuplexStream,
        events: usize,
        read_buffer_size: usize,
    ) -> Self {
        let info = test_metainfo().info;
        let geometry = Arc::new(Geometry::new(&info).unwrap());
        let context = SessionContext {
            geometry: Arc::clone(&geometry),
            read_buffer_size,
        };

        let handshake = || Handshake::new(info.info_hash.clone(), PeerId::random());
        let (us, them) = (handshake(), handshake());
        let (ours, theirs) = tokio::join!(initiate(ours, &us), respond(theirs, &them));
        let theirs = theirs.unwrap().into_stream();

        let id = SessionIds::default().next_id();
        let (to_peer, to_peer_rx) = mpsc::unbounded_channel();
        let hang_up = CancellationToken::new();
        let (events_tx, events) = mpsc::channel(events);
        let end = tokio::spawn(run(
            id,
            ours.unwrap(),
            to_peer_rx,
            hang_up.clone(),
            events_tx,
            context,
        ));
        Self {
            id,
            peer: Framed::new(theirs, MessageCodec::new(64 * 1024)),
            geometry,
            to_peer,
            hang_up,
            events,
            end,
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

    /// The next event for the swarm
    async fn event(&mut self) -> Event {
        let event = timeout(FOREVER, self.events.recv()).await;
        let event = event.expect("nothing happens");
        event.expect("the session ended")
    }

    /// The next message that reaches the swarm. Skips what the swarm hears of its own.
    async fn received(&mut self) -> FromPeer {
        loop {
            match self.event().await {
                Event::Received(id, message) => {
                    assert_eq!(id, self.id);
                    return message;
                }
                Event::Sent(id, _) => assert_eq!(id, self.id),
                other => panic!("unexpected {other:?}"),
            }
        }
    }

    /// How many messages each report since the last one says are sent. Nothing else
    /// happened.
    async fn reports(&mut self) -> Vec<usize> {
        // Until all is quiet
        sleep(SECOND).await;
        let mut reports = Vec::new();
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Sent(id, messages) => {
                    assert_eq!(id, self.id);
                    reports.push(messages);
                }
                other => panic!("unexpected {other:?}"),
            }
            // Room for the next
            sleep(SECOND).await;
        }
        reports
    }

    fn range(&self, range: WireRange) -> ByteRange {
        self.geometry.check_range(range).unwrap()
    }

    /// The swarm sends the block at `range`
    fn send_block(&self, range: WireRange) {
        let data = vec![0; range.length].into();
        let range = self.range(range);
        self.send(ToPeer::Block { range, data });
    }

    /// How the session ends. It doesn't take long.
    async fn end(&mut self) -> SessionEnd {
        let end = timeout(SECOND, &mut self.end).await;
        end.expect("the session goes on").unwrap()
    }
}

/// This many different ranges of 100 bytes
fn small_ranges(count: usize) -> Vec<WireRange> {
    (0..count)
        .map(|index| WireRange::new(index % 5, index, 100))
        .collect()
}

/// A block message with zeros
fn block_message(piece: usize, offset: usize, length: usize) -> Message {
    Message::Block {
        piece,
        offset,
        data: vec![0; length].into(),
    }
}

#[tokio::test(start_paused = true)]
async fn passes_on_what_the_peer_sends() {
    let mut session = Session::start(ROOMY).await;
    let data = Bytes::from(vec![7; 6757]);
    let bitfield = BitSet::from_bytes(&[0b1010_0100]);
    // Not a block of ours
    let range = WireRange::new(4, 100, 20_000);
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
        Message::Request(range),
        Message::Cancel(range),
        Message::KeepAlive,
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
        FromPeer::Request(session.range(range)),
        FromPeer::Cancel(session.range(range)),
        FromPeer::KeepAlive,
        FromPeer::Choke,
    ] {
        assert_eq!(session.received().await, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn what_we_have_no_use_for_shows_that_the_peer_is_there() {
    let mut session = Session::start(ROOMY).await;
    for message in [
        Message::KeepAlive,
        Message::Port(6881),
        // Not in the torrent
        Message::Request(WireRange::new(6, 0, 1)),
        Message::Request(WireRange::new(0, 0, 0)),
        Message::Request(WireRange::new(0, 32_767, 2)),
        Message::Request(WireRange::new(
            u32::MAX as usize,
            u32::MAX as usize,
            u32::MAX as usize,
        )),
        Message::Cancel(WireRange::new(6, 0, 1)),
        Message::Cancel(WireRange::new(0, 32_768, 1)),
    ] {
        session.peer_sends(message.clone()).await;
        assert_eq!(session.received().await, FromPeer::KeepAlive, "{message:?}");
    }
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
    session.send(ToPeer::KeepAlive);
    session.send(ToPeer::Block {
        range: session.range(WireRange::new(3, 5, 4)),
        data: vec![1, 2, 3, 4].into(),
    });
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
        Message::KeepAlive,
        Message::Block {
            piece: 3,
            offset: 5,
            data: vec![1, 2, 3, 4].into(),
        },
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

#[tokio::test(start_paused = true)]
async fn our_messages_go_out_during_a_flood() {
    const FLOOD: usize = 10_000;
    let request = [&[0, 0, 0, 13, 6][..], &[0; 11], &[1]].concat();
    let keep_alive = vec![0; 4];
    for message in [request, keep_alive] {
        let mut session = Session::start(ROOMY).await;
        let peer = session.peer.get_mut();
        peer.write_all(&message.repeat(FLOOD)).await.unwrap();

        for _ in 0..FLOOD / 200 {
            session.send(ToPeer::Interested);
            let mut events = 0;
            let sent = loop {
                if let Some(sent) = session.peer.next().now_or_never() {
                    break sent;
                }
                assert!(events < 200, "our message has to wait");
                session.event().await;
                events += 1;
            };
            assert_eq!(sent.unwrap().unwrap(), Message::Interested);
        }
    }
}

/// What the swarm hears of our messages doesn't have to wait either
#[tokio::test(start_paused = true)]
async fn a_flood_does_not_hold_up_what_the_swarm_hears_of_our_messages() {
    let mut session = Session::with_events(ROOMY, 1).await;
    // Fills the queue, so that the report has to wait for room in it
    let keep_alives = vec![0; 100_000 * 4];
    let peer = session.peer.get_mut();
    peer.write_all(&keep_alives).await.unwrap();
    sleep(SECOND).await;
    session.send(ToPeer::Interested);
    assert_eq!(session.sent().await, Message::Interested);

    let sent = Event::Sent(session.id, 1);
    for _ in 0..3 {
        if session.event().await == sent {
            return;
        }
    }
    panic!("the flood holds it up");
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

/// Otherwise a peer that is only slow looks like one that doesn't read
#[tokio::test(start_paused = true)]
async fn says_of_each_message_when_it_is_sent() {
    let mut session = Session::start(64).await;
    for _ in 0..20 {
        session.send(ToPeer::Request(session.block(0, 0)));
    }
    let mut reported: usize = session.reports().await.iter().sum();
    // 17 bytes each, and the peer takes one every 3 minutes
    for _ in 0..20 {
        sleep(3 * MINUTE).await;
        let mut request = [0; 17];
        let peer = session.peer.get_mut();
        peer.read_exact(&mut request).await.unwrap();
        assert_eq!(request[..5], [0, 0, 0, 13, 6]);

        let reports = session.reports().await;
        assert!(reported == 20 || !reports.is_empty(), "after {reported}");
        reported += reports.iter().sum::<usize>();
    }
    assert_eq!(reported, 20);
}

#[tokio::test(start_paused = true)]
async fn a_block_counts_only_when_its_last_byte_is_written() {
    let mut session = Session::start(64).await;
    for range in small_ranges(2) {
        session.send_block(range);
    }
    assert!(session.reports().await.is_empty());
    // Each has 113 bytes with its header. The last of the first one waits.
    let mut part = [0; 113 - 64 - 1];
    let peer = session.peer.get_mut();
    peer.read_exact(&mut part).await.unwrap();
    assert!(session.reports().await.is_empty());

    session.peer.get_mut().read_u8().await.unwrap();
    assert_eq!(session.reports().await, [1]);
}

/// A peer usually leaves as soon as it has all it wants
#[tokio::test(start_paused = true)]
async fn all_that_was_sent_is_reported_after_the_peer_left() {
    // The client takes nothing until the peer is gone. It has room to hear of no block,
    // of some, or of all of them.
    for room in [1, 100, 1000] {
        let mut session = Session::with_events(ROOMY, room).await;
        session.peer_sends(Message::Have(0)).await;
        sleep(SECOND).await;
        for range in small_ranges(250) {
            session.send_block(range);
            let message = block_message(range.piece, range.offset, range.length);
            assert_eq!(session.sent().await, message);
        }
        session.peer.get_mut().shutdown().await.unwrap();
        sleep(SECOND).await;

        assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));
        let reports = session.reports().await;
        assert_eq!(reports.iter().sum::<usize>(), 250, "room for {room}");
        assert!(reports.iter().all(|messages| *messages > 0), "{reports:?}");
        let end = session.end().await;
        assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_report_that_nobody_can_hear_does_not_hold_up_the_end() {
    let start = async || {
        let mut session = Session::with_events(ROOMY, 1).await;
        // Fills the queue
        session.peer_sends(Message::Have(0)).await;
        sleep(SECOND).await;
        session.send(ToPeer::Interested);
        assert_eq!(session.sent().await, Message::Interested);
        session
    };
    // The client leaves first
    let session = start().await;
    drop(session.events);
    let end = timeout(SECOND, session.end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::ClientGone), "{end:?}");

    // The peer leaves first, and the session waits for room to tell the swarm
    let mut session = start().await;
    session.peer.get_mut().shutdown().await.unwrap();
    sleep(SECOND).await;
    assert!(!session.end.is_finished(), "the report is lost");
    let hung_up = timeout(SECOND, session.peer.next()).await;
    assert!(hung_up.expect("the peer has to wait too").is_none());
    drop(session.events);
    let end = timeout(SECOND, session.end).await.unwrap().unwrap();
    assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");
}

#[tokio::test(start_paused = true)]
async fn a_peer_that_hangs_up_is_closed() {
    let mut session = Session::start(ROOMY).await;
    session.peer.get_mut().shutdown().await.unwrap();
    let end = session.end().await;
    assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");

    // Halfway through a block
    let mut session = Session::start(ROOMY).await;
    let part = [0, 0, 0x40, 9, 7, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 3];
    session.peer.get_mut().write_all(&part).await.unwrap();
    session.peer.get_mut().shutdown().await.unwrap();
    let end = session.end().await;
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
            SessionEnd::Invalid(invalid) => assert_eq!(invalid, message),
            other => panic!("{message:?} ends in {other:?}"),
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
        let end = session.end().await;
        assert!(matches!(end, SessionEnd::Io(_)), "{bytes:?}: {end:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn the_session_ends_when_the_client_is_done_with_it() {
    // Again and again, because `select!` can get the order right by chance
    for _ in 0..50 {
        let mut session = Session::start(ROOMY).await;
        session.send(ToPeer::Have(session.piece(0)));
        session.hang_up.cancel();
        let end = session.end().await;
        assert!(matches!(end, SessionEnd::ClientGone), "{end:?}");
        // The peer has room for what was sent before
        let last = session.peer.next().await.expect("the last message is lost");
        assert_eq!(last.unwrap(), Message::Have(0));
        assert!(session.peer.next().await.is_none());
    }
}

#[tokio::test(start_paused = true)]
async fn the_last_messages_go_out_even_if_the_client_is_busy() {
    let mut session = Session::with_events(ROOMY, 1).await;
    session.peer_sends(Message::Have(0)).await;
    session.send(ToPeer::Interested);
    // Until the report waits for room
    sleep(SECOND).await;
    session.send(ToPeer::NotInterested);
    session.hang_up.cancel();
    for expected in [Message::Interested, Message::NotInterested] {
        assert_eq!(session.sent().await, expected);
    }
}

#[tokio::test(start_paused = true)]
async fn a_stuck_write_does_not_hide_that_the_client_is_done() {
    let mut session = Session::start(64).await;
    for _ in 0..100 {
        session.send(ToPeer::Request(session.block(0, 0)));
    }
    sleep(SECOND).await;
    session.hang_up.cancel();
    let end = session.end().await;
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
        let session = Session::with_read_buffer(recorder, theirs, 100, read_buffer_size);
        let mut session = session.await;

        let keep_alives = vec![0; 100_000 * 4];
        let peer = session.peer.get_mut();
        peer.write_all(&keep_alives).await.unwrap();
        session.peer_sends(Message::Have(0)).await;
        for _ in 0..100_000 {
            assert_eq!(session.received().await, FromPeer::KeepAlive);
        }
        assert_eq!(session.received().await, FromPeer::Have(session.piece(0)));

        assert_eq!(reads.lock().unwrap().iter().max(), Some(&read_buffer_size));
    }
}

#[tokio::test(start_paused = true)]
async fn a_message_may_be_longer_than_the_read_buffer() {
    let (ours, theirs) = duplex(ROOMY);
    let mut session = Session::with_read_buffer(ours, theirs, 100, 0).await;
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
async fn the_session_goes_on_reading_when_it_cannot_write() {
    let mut session = failed_to_write().await;
    for index in 0..5 {
        // The swarm doesn't know
        let _ = session.to_peer.send(ToPeer::Interested);
        session.peer_sends(Message::Have(index)).await;
        let piece = session.piece(index);
        assert_eq!(session.received().await, FromPeer::Have(piece));
        // When it ends is not up to the session
        sleep(MINUTE).await;
    }
    for range in small_ranges(300) {
        session.peer_sends(Message::Request(range)).await;
        let range = session.range(range);
        assert_eq!(session.received().await, FromPeer::Request(range));
    }
    session.peer.get_mut().shutdown().await.unwrap();
    let end = session.end().await;
    assert!(matches!(end, SessionEnd::PeerClosed), "{end:?}");
}

#[tokio::test(start_paused = true)]
async fn a_hang_up_ends_a_session_that_cannot_write() {
    let mut session = failed_to_write().await;
    session.hang_up.cancel();
    let end = session.end().await;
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
