use std::collections::HashMap;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::sync::Arc;

use crate::peer::transport::{BoxedStream, PeerConnector};
use anyhow::anyhow;
use futures::{FutureExt, SinkExt};
use log::{debug, info, warn};
use size::Size;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinSet;
use tokio::time::{Instant, timeout};
use tokio_stream::StreamExt;
use tokio_util::codec::Framed;
use tokio_util::sync::CancellationToken;

use crate::client::TorrentContext;
use crate::core::{AsyncDecoder, AsyncEncoder, TransferRate, TransportMessage};
use crate::event::Event;
use crate::message::{Handshake, Message, MessageCodec, WireRange};
use crate::peer::stats::PeerTraffic;
use crate::storage::FileReader;

/// Room for several blocks, so one read from the socket takes many at once
/// rather than a block in several reads
const READ_BUFFER_SIZE: usize = 256 * 1024;

/// The most blocks read from disk ahead of uploading them, per peer. Enough
/// to keep the socket busy while the next block is read.
const UPLOAD_READ_AHEAD: usize = 4;

/// Handle to the task that owns one peer, from connecting and the handshake
/// until it reports `Event::Disconnected`.
pub struct PeerSession {
    tx: Sender<Message>,
    /// Requests the handler approved for upload. Unbounded, but it holds at
    /// most one block for each request the session reported.
    uploads: UnboundedSender<WireRange>,
    cancellation_token: CancellationToken,
    join_handle: tokio::task::JoinHandle<()>,
    addr: SocketAddr,
}

impl PeerSession {
    pub fn spawn<C: PeerConnector>(
        addr: SocketAddr,
        socket: Option<BoxedStream>,
        connector: Arc<C>,
        events_tx: Sender<Event>,
        context: Arc<TorrentContext>,
        reader: FileReader,
        cancellation_token: CancellationToken,
    ) -> Self {
        let (tx, rx) = mpsc::channel(context.config.channel_buffer);
        let (uploads, uploads_rx) = mpsc::unbounded_channel();
        let token = cancellation_token.clone();
        let join_handle = tokio::spawn(async move {
            // Cancelling ends the session wherever it is: connecting, in the
            // handshake, or blocked on a read, a write or a full event queue.
            // A panic is caught too, so even a bug can't skip the report below.
            let run = AssertUnwindSafe(run(
                addr,
                socket,
                connector,
                events_tx.clone(),
                Outgoing {
                    messages: rx,
                    uploads: uploads_rx,
                },
                reader,
                &context,
            ));
            let result = tokio::select! {
                result = run.catch_unwind() => result.unwrap_or_else(|_| Err(anyhow!("peer task panicked"))),
                _ = token.cancelled() => Ok(()),
            };
            if let Err(err) = result {
                warn!("[{}] error encountered during run: {}", addr, err);
            }
            info!("peer {} disconnected", addr);
            // Always the session's last event. The channel is only closed
            // when the client is shutting down, so nobody is left to tell.
            if events_tx.send(Event::Disconnected(addr)).await.is_err() {
                debug!("[{}] event loop is gone, not reporting disconnect", addr);
            }
        });
        Self {
            tx,
            uploads,
            cancellation_token,
            join_handle,
            addr,
        }
    }

    pub fn send(&self, message: Message) {
        if self.cancellation_token.is_cancelled() {
            // Closing: nothing more goes out
            return;
        }
        match self.tx.try_send(message) {
            Ok(_) => (),
            Err(TrySendError::Full(_)) => {
                warn!("[{}] peer unresponsive, shutting down", &self.addr);
                self.close();
            }
            Err(TrySendError::Closed(_)) => {
                warn!("[{}] sending message to disconnected peer", &self.addr);
            }
        }
    }

    /// Upload `block`, which the peer requested, unless the peer cancels the
    /// request or we choke it before the block is read from disk and sent.
    ///
    /// The session reads the block itself, a few at a time, and writes it
    /// straight to the socket: uploads never take room in the message queue.
    pub fn upload(&self, block: WireRange) {
        if self.cancellation_token.is_cancelled() {
            return;
        }
        // A closed channel means the session is gone: nobody to upload to
        let _ = self.uploads.send(block);
    }

    /// Ask the session to close. The task stops whatever it is doing and
    /// sends `Event::Disconnected` as its last event.
    pub fn close(&self) {
        self.cancellation_token.cancel();
    }

    pub async fn join(self) -> Result<(), tokio::task::JoinError> {
        self.join_handle.await
    }
}

/// The blocks the peer asked us for and still waits for. A request opens with
/// the peer's `Request`, if we are not choking it, and closes with its
/// `Cancel`, with our `Choke` (which discards every request) or when the block
/// goes out. The session sees all of these in the order they cross the wire,
/// so a `Block` is sent only if its request is still open.
///
/// An open request is uploaded once the handler approves it. Approved
/// requests start reading in the order they were approved.
///
/// Only so many requests may be open at once. Past that, and for a block
/// already requested, a `Request` is ignored: not even reported to the handler.
struct OpenRequests {
    /// Whether we are choking the peer. Every connection starts out choked.
    choking: bool,
    /// The most requests open at once
    max_open: usize,
    /// Each open request, and how far its upload got
    blocks: HashMap<WireRange, Upload>,
    /// Numbers the approved uploads, to read them in order
    next_ticket: u64,
}

/// How far the upload of an open request got.
enum Upload {
    /// The handler has not approved it yet
    Requested,
    /// Approved, waiting to be read; the lowest ticket is read first
    Approved(u64),
    /// Being read from disk
    Reading,
}

impl OpenRequests {
    fn new(max_open: usize) -> Self {
        Self {
            choking: true,
            max_open,
            blocks: HashMap::new(),
            next_ticket: 0,
        }
    }

    /// The peer sent `message`. Returns false if it is to be ignored: a
    /// `Request` already open, or one past the limit.
    fn received(&mut self, message: &Message) -> bool {
        match message {
            Message::Request(block) if !self.choking => {
                if self.blocks.contains_key(block) || self.blocks.len() >= self.max_open {
                    return false;
                }
                self.blocks.insert(*block, Upload::Requested);
            }
            Message::Cancel(block) => {
                self.blocks.remove(block);
            }
            _ => (),
        }
        true
    }

    /// The handler approved uploading `block`. Ignored if the request has
    /// closed since.
    fn approved(&mut self, block: WireRange) {
        if let Some(upload @ Upload::Requested) = self.blocks.get_mut(&block) {
            *upload = Upload::Approved(self.next_ticket);
            self.next_ticket += 1;
        }
    }

    /// The approved request to read next, if any. It is marked as being read.
    fn next_to_read(&mut self) -> Option<WireRange> {
        let (block, upload) = self
            .blocks
            .iter_mut()
            .filter_map(|(block, upload)| match upload {
                Upload::Approved(ticket) => Some((*ticket, block, upload)),
                _ => None,
            })
            .min_by_key(|(ticket, _, _)| *ticket)
            .map(|(_, block, upload)| (*block, upload))?;
        *upload = Upload::Reading;
        Some(block)
    }

    /// Reading `block` failed: the peer won't get it.
    fn read_failed(&mut self, block: &WireRange) {
        self.blocks.remove(block);
    }

    /// We are about to send `message`. Returns false if it is not to be sent:
    /// a `Block` whose request is no longer open.
    fn sending(&mut self, message: &Message) -> bool {
        match message {
            Message::Choke => {
                self.choking = true;
                self.blocks.clear();
            }
            Message::Unchoke => self.choking = false,
            Message::Block {
                piece,
                offset,
                data,
            } => {
                let block = WireRange::new(*piece, *offset, data.len());
                return self.blocks.remove(&block).is_some();
            }
            _ => (),
        }
        true
    }
}

type Messages = Framed<BoxedStream, MessageCodec>;

/// Send `message` to the peer, unless it is a `Block` no longer requested.
/// Returns the bytes sent.
async fn send(
    messages: &mut Messages,
    requests: &mut OpenRequests,
    addr: &SocketAddr,
    message: Message,
) -> anyhow::Result<usize> {
    if !requests.sending(&message) {
        debug!("[{}] not sending {:?}: no longer requested", addr, &message);
        return Ok(0);
    }
    debug!("[{}] > sending {:?}", addr, &message);
    let bytes = message.transport_bytes();
    messages.send(message).await?;
    Ok(bytes)
}

/// What the handler gives the session to send to the peer.
struct Outgoing {
    messages: Receiver<Message>,
    /// Requests approved for upload
    uploads: UnboundedReceiver<WireRange>,
}

async fn run<C: PeerConnector>(
    addr: SocketAddr,
    socket: Option<BoxedStream>,
    connector: Arc<C>,
    events_tx: Sender<Event>,
    mut outgoing: Outgoing,
    reader: FileReader,
    context: &TorrentContext,
) -> anyhow::Result<()> {
    let handshake = Handshake::new(
        context.metainfo.info.info_hash.clone(),
        context.config.client_id.clone(),
    );
    // The largest message we should accept is a `Block` message, which should
    // always have size of `config.block_size` + 9
    let config = &context.config;
    let max_size = (config.block_size.bytes() as usize) + 9;
    // A peer gets one deadline to connect and complete the handshake: until it
    // sends a message, the watchdog doesn't know it is idle.
    let socket = timeout(
        config.connect_timeout,
        establish_connection(addr, socket, connector.as_ref(), handshake),
    )
    .await
    .map_err(|_| anyhow!("no handshake within {:?}", config.connect_timeout))??;
    let mut messages = Framed::with_capacity(socket, MessageCodec::new(max_size), READ_BUFFER_SIZE);
    let mut update_stats = tokio::time::interval(config.update_stats_interval);
    // Bytes transferred since the last stats report
    let mut uploaded = 0;
    let mut downloaded = 0;
    let mut last_report = Instant::now();
    let mut requests = OpenRequests::new(config.max_requests_from_peer);
    // Blocks being read from disk, each with its result
    let mut reads = JoinSet::new();

    loop {
        while reads.len() < UPLOAD_READ_AHEAD {
            let Some(block) = requests.next_to_read() else {
                break;
            };
            let reader = reader.clone();
            reads.spawn(async move { (block, reader.read(block).await) });
        }

        tokio::select! {
            Some(message) = outgoing.messages.recv() => {
                uploaded += send(&mut messages, &mut requests, &addr, message).await?;
            },
            Some(block) = outgoing.uploads.recv() => requests.approved(block),
            Some(read) = reads.join_next() => match read {
                Ok((_, Ok(data))) => {
                    uploaded += send(&mut messages, &mut requests, &addr, data.into()).await?;
                }
                Ok((block, Err(err))) => {
                    warn!("[{}] failed uploading {:?}: {}", &addr, block, err);
                    requests.read_failed(&block);
                }
                Err(err) => warn!("[{}] upload task failed: {}", &addr, err),
            },
            message = messages.next() => match message {
                None => {
                    info!("[{}] socket closed, shutting down...", &addr);
                    break;
                }
                Some(Ok(message)) => {
                    debug!("[{}] < got {:?}", &addr, message);
                    downloaded += message.transport_bytes();
                    if !requests.received(&message) {
                        debug!("[{}] ignoring {:?}: already open, or too many open", &addr, message);
                        continue;
                    }
                    let event = Event::MessageReceived(addr, message);
                    events_tx.send(event).await?;
                }
                Some(Err(err)) => {
                    // The codec can't skip a message it failed to decode, so the
                    // stream can't be resynced: drop the peer.
                    warn!("[{}] failed to decode message, disconnecting: {}", &addr, err);
                    break;
                }
            },
            _ = update_stats.tick() => {
                // Use the actual time rather than the tick's scheduled instant: if the
                // loop was blocked, delayed ticks fire late and in a burst.
                let now = Instant::now();
                let elapsed = now - last_report;
                last_report = now;
                let stats = PeerTraffic {
                    upload: TransferRate(Size::from_bytes(std::mem::take(&mut uploaded)), elapsed),
                    download: TransferRate(Size::from_bytes(std::mem::take(&mut downloaded)), elapsed),
                };
                events_tx.send(Event::StatsUpdated(addr, stats)).await?;
            },
        }
    }

    messages.flush().await?;
    Ok(())
}

/// Establish connection with a peer and exchange handshakes.
async fn establish_connection<C: PeerConnector>(
    addr: SocketAddr,
    socket: Option<BoxedStream>,
    connector: &C,
    handshake: Handshake,
) -> anyhow::Result<BoxedStream> {
    let (socket, handshake_got) = match socket {
        Some(mut socket) => {
            info!("accepted connection from {}", &addr);
            // Wait for handshake from peer
            let handshake_got = Handshake::decode(&mut socket).await?;
            // Send handshake second
            handshake.encode(&mut socket).await?;
            (socket, handshake_got)
        }
        None => {
            info!("connecting to {}...", &addr);
            let mut socket = connector.connect(addr).await?;
            // Send handshake first
            handshake.encode(&mut socket).await?;
            // Wait for handshake from peer
            let handshake_got = Handshake::decode(&mut socket).await?;
            info!("connected to {}", &addr);
            (socket, handshake_got)
        }
    };
    if handshake.info_hash != handshake_got.info_hash {
        return Err(anyhow!("info hash mismatch"));
    }
    Ok(socket)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use tokio::io::{AsyncWriteExt, DuplexStream};

    use super::*;
    use crate::client::tests::create_context;
    use crate::peer::transport::TcpConnector;
    use crate::storage::TorrentFiles;

    const ADDR: &str = "127.0.0.1:6881";

    /// Reads the test torrent's file, which is in the assets folder
    fn test_reader(context: &TorrentContext) -> FileReader {
        let info = &context.metainfo.info;
        let storage = TorrentFiles::open(info, Path::new("assets")).unwrap();
        FileReader::new(Arc::new(storage), info.piece_length)
    }

    fn spawn(
        socket: DuplexStream,
        token: CancellationToken,
    ) -> (PeerSession, Receiver<Event>, Arc<TorrentContext>) {
        spawn_with(
            create_context(),
            Some(Box::new(socket)),
            TcpConnector,
            token,
        )
    }

    fn spawn_with<C: PeerConnector>(
        context: TorrentContext,
        socket: Option<BoxedStream>,
        connector: C,
        token: CancellationToken,
    ) -> (PeerSession, Receiver<Event>, Arc<TorrentContext>) {
        let context = Arc::new(context);
        let (events_tx, events_rx) = mpsc::channel(16);
        let session = PeerSession::spawn(
            ADDR.parse().unwrap(),
            socket,
            Arc::new(connector),
            events_tx,
            Arc::clone(&context),
            test_reader(&context),
            token,
        );
        (session, events_rx, context)
    }

    /// Complete the handshake from the peer's side
    async fn handshake(theirs: &mut DuplexStream, context: &TorrentContext) {
        let handshake = Handshake::new(
            context.metainfo.info.info_hash.clone(),
            context.config.client_id.clone(),
        );
        handshake.encode(theirs).await.unwrap();
        Handshake::decode(theirs).await.unwrap();
    }

    #[tokio::test]
    async fn peer_that_never_completes_the_handshake_is_disconnected() {
        let mut context = create_context();
        context.config.connect_timeout = Duration::from_millis(100);
        let (ours, _theirs) = tokio::io::duplex(1024);
        let (_session, mut events, _) = spawn_with(
            context,
            Some(Box::new(ours)),
            TcpConnector,
            CancellationToken::new(),
        );

        disconnected(&mut events).await;
    }

    struct PanickingConnector;

    impl PeerConnector for PanickingConnector {
        async fn connect(&self, _addr: SocketAddr) -> std::io::Result<BoxedStream> {
            panic!("connector blew up")
        }
    }

    #[tokio::test]
    async fn panicking_session_still_reports_disconnected() {
        let (_session, mut events, _) = spawn_with(
            create_context(),
            None,
            PanickingConnector,
            CancellationToken::new(),
        );

        disconnected(&mut events).await;
    }

    #[tokio::test]
    async fn undecodable_message_ends_the_session() {
        let (ours, mut theirs) = tokio::io::duplex(1024);
        let (_session, mut events, context) = spawn(ours, CancellationToken::new());
        handshake(&mut theirs, &context).await;

        // A message far larger than any block: the stream can't be resynced
        theirs
            .write_all(&[0xff, 0xff, 0xff, 0xff, 7])
            .await
            .unwrap();

        disconnected(&mut events).await;
    }

    type Peer = Framed<DuplexStream, MessageCodec>;

    /// A session past the handshake, and the peer's end of the connection
    async fn connected() -> (PeerSession, Receiver<Event>, Peer) {
        connected_with_buffer(64 * 1024).await
    }

    async fn connected_with_buffer(buffer: usize) -> (PeerSession, Receiver<Event>, Peer) {
        let (ours, mut theirs) = tokio::io::duplex(buffer);
        let (session, events, context) = spawn(ours, CancellationToken::new());
        handshake(&mut theirs, &context).await;
        (
            session,
            events,
            Framed::new(theirs, MessageCodec::new(64 * 1024)),
        )
    }

    /// The next message the peer gets from us
    async fn next_message(peer: &mut Peer) -> Message {
        timeout(Duration::from_secs(2), peer.next())
            .await
            .expect("no message from the session")
            .expect("connection closed")
            .unwrap()
    }

    /// The peer sends `message`; returns once the session has handled it
    async fn peer_sends(peer: &mut Peer, events: &mut Receiver<Event>, message: Message) {
        peer.send(message.clone()).await.unwrap();
        let wait = async {
            loop {
                match events.recv().await {
                    Some(Event::MessageReceived(_, got)) if got == message => return,
                    Some(_) => continue,
                    None => panic!("session ended"),
                }
            }
        };
        timeout(Duration::from_secs(2), wait)
            .await
            .expect("session did not receive the message");
    }

    /// The peer is unchoked and has requested `block`
    async fn requested(block: WireRange) -> (PeerSession, Receiver<Event>, Peer) {
        requested_with_buffer(64 * 1024, block).await
    }

    async fn requested_with_buffer(
        buffer: usize,
        block: WireRange,
    ) -> (PeerSession, Receiver<Event>, Peer) {
        let (session, mut events, mut peer) = connected_with_buffer(buffer).await;
        session.send(Message::Unchoke);
        assert_eq!(next_message(&mut peer).await, Message::Unchoke);
        peer_sends(&mut peer, &mut events, Message::Request(block)).await;
        (session, events, peer)
    }

    #[tokio::test]
    async fn requested_block_is_uploaded() {
        let block = WireRange::new(0, 0, 8);
        let (session, _events, mut peer) = requested(block).await;

        session.upload(block);

        let alice = std::fs::read("assets/alice_in_wonderland.txt").unwrap();
        assert_eq!(
            next_message(&mut peer).await,
            Message::Block {
                piece: 0,
                offset: 0,
                data: alice[..8].to_vec().into(),
            }
        );
    }

    #[tokio::test]
    async fn block_cancelled_by_the_peer_is_not_uploaded() {
        let block = WireRange::new(0, 0, 8);
        let (session, mut events, mut peer) = requested(block).await;

        peer_sends(&mut peer, &mut events, Message::Cancel(block)).await;
        session.upload(block);
        session.send(Message::Have(0));

        assert_eq!(next_message(&mut peer).await, Message::Have(0));
    }

    #[tokio::test]
    async fn choking_the_peer_drops_its_requests() {
        let block = WireRange::new(0, 0, 8);
        let (session, _events, mut peer) = requested(block).await;

        session.send(Message::Choke);
        assert_eq!(next_message(&mut peer).await, Message::Choke);
        session.upload(block);
        session.send(Message::Have(0));

        assert_eq!(next_message(&mut peer).await, Message::Have(0));
    }

    #[tokio::test]
    async fn request_while_choked_is_not_uploaded() {
        let block = WireRange::new(0, 0, 8);
        let (session, mut events, mut peer) = connected().await;

        // A session starts out choking the peer
        peer_sends(&mut peer, &mut events, Message::Request(block)).await;
        session.upload(block);
        session.send(Message::Have(0));

        assert_eq!(next_message(&mut peer).await, Message::Have(0));
    }

    #[tokio::test]
    async fn uploads_leave_the_message_queue_to_other_messages() {
        let mut context = create_context();
        context.config.channel_buffer = 2;
        // Smaller than a block: every upload waits for the peer to read
        let (ours, mut theirs) = tokio::io::duplex(64);
        let (session, mut events, context) = spawn_with(
            context,
            Some(Box::new(ours)),
            TcpConnector,
            CancellationToken::new(),
        );
        handshake(&mut theirs, &context).await;
        let mut peer = Framed::new(theirs, MessageCodec::new(64 * 1024));
        session.send(Message::Unchoke);
        assert_eq!(next_message(&mut peer).await, Message::Unchoke);
        let blocks: Vec<WireRange> = (0..4)
            .map(|i| WireRange::new(i / 2, (i % 2) * 16384, 16384))
            .collect();
        for block in &blocks {
            peer_sends(&mut peer, &mut events, Message::Request(*block)).await;
        }

        for block in &blocks {
            session.upload(*block);
        }
        // Let the blocks be read while the peer is not reading
        tokio::time::sleep(Duration::from_millis(200)).await;
        session.send(Message::Have(0));

        let mut uploaded = Vec::new();
        let mut have = false;
        for _ in 0..=blocks.len() {
            match next_message(&mut peer).await {
                Message::Block {
                    piece,
                    offset,
                    data,
                } => uploaded.push(WireRange::new(piece, offset, data.len())),
                Message::Have(0) => have = true,
                other => panic!("unexpected {:?}", other),
            }
        }
        // Blocks are read in parallel, so they can go out in any order
        uploaded.sort_by_key(|block| (block.piece, block.offset));
        assert_eq!(uploaded, blocks);
        assert!(have);
    }

    /// The next message the session reports from the peer
    async fn next_received(events: &mut Receiver<Event>) -> Message {
        let wait = async {
            loop {
                match events.recv().await {
                    Some(Event::MessageReceived(_, message)) => return message,
                    Some(_) => continue,
                    None => panic!("session ended"),
                }
            }
        };
        timeout(Duration::from_secs(2), wait)
            .await
            .expect("session reported no message")
    }

    /// A session past the handshake that unchoked the peer, which may have
    /// `max_requests` requests open
    async fn unchoked(max_requests: usize) -> (PeerSession, Receiver<Event>, Peer) {
        let mut context = create_context();
        context.config.max_requests_from_peer = max_requests;
        let (ours, mut theirs) = tokio::io::duplex(64 * 1024);
        let (session, events, context) = spawn_with(
            context,
            Some(Box::new(ours)),
            TcpConnector,
            CancellationToken::new(),
        );
        handshake(&mut theirs, &context).await;
        let mut peer = Framed::new(theirs, MessageCodec::new(64 * 1024));
        session.send(Message::Unchoke);
        assert_eq!(next_message(&mut peer).await, Message::Unchoke);
        (session, events, peer)
    }

    #[tokio::test]
    async fn requests_past_the_limit_are_ignored() {
        let (_session, mut events, mut peer) = unchoked(2).await;
        let blocks: Vec<WireRange> = (0..3).map(|i| WireRange::new(0, i * 8, 8)).collect();

        for block in &blocks {
            peer.send(Message::Request(*block)).await.unwrap();
        }
        peer.send(Message::KeepAlive).await.unwrap();

        assert_eq!(
            next_received(&mut events).await,
            Message::Request(blocks[0])
        );
        assert_eq!(
            next_received(&mut events).await,
            Message::Request(blocks[1])
        );
        assert_eq!(next_received(&mut events).await, Message::KeepAlive);
    }

    #[tokio::test]
    async fn cancelling_a_request_makes_room_for_another() {
        let (_session, mut events, mut peer) = unchoked(1).await;
        let first = WireRange::new(0, 0, 8);
        let second = WireRange::new(0, 8, 8);

        peer.send(Message::Request(first)).await.unwrap();
        peer.send(Message::Cancel(first)).await.unwrap();
        peer.send(Message::Request(second)).await.unwrap();

        assert_eq!(next_received(&mut events).await, Message::Request(first));
        assert_eq!(next_received(&mut events).await, Message::Cancel(first));
        assert_eq!(next_received(&mut events).await, Message::Request(second));
    }

    #[tokio::test]
    async fn repeated_request_is_reported_once() {
        let (_session, mut events, mut peer) = unchoked(250).await;
        let block = WireRange::new(0, 0, 8);

        peer.send(Message::Request(block)).await.unwrap();
        peer.send(Message::Request(block)).await.unwrap();
        peer.send(Message::KeepAlive).await.unwrap();

        assert_eq!(next_received(&mut events).await, Message::Request(block));
        assert_eq!(next_received(&mut events).await, Message::KeepAlive);
    }

    /// Wait for the session's `Disconnected`, skipping its stats reports
    async fn disconnected(events: &mut Receiver<Event>) {
        let wait = async {
            loop {
                match events.recv().await {
                    Some(Event::Disconnected(addr)) => return addr,
                    Some(_) => continue,
                    None => panic!("session ended without reporting Disconnected"),
                }
            }
        };
        let addr = timeout(Duration::from_secs(2), wait)
            .await
            .expect("session did not report Disconnected");
        assert_eq!(addr, ADDR.parse().unwrap());
    }

    #[tokio::test]
    async fn closing_during_the_handshake_reports_disconnected() {
        // The peer never sends its handshake
        let (ours, _theirs) = tokio::io::duplex(1024);
        let token = CancellationToken::new();
        let (_session, mut events, _) = spawn(ours, token.clone());

        token.cancel();

        disconnected(&mut events).await;
    }

    #[tokio::test]
    async fn peer_hanging_up_reports_disconnected() {
        let (ours, mut theirs) = tokio::io::duplex(1024);
        let (_session, mut events, context) = spawn(ours, CancellationToken::new());
        let handshake = Handshake::new(
            context.metainfo.info.info_hash.clone(),
            context.config.client_id.clone(),
        );
        handshake.encode(&mut theirs).await.unwrap();
        Handshake::decode(&mut theirs).await.unwrap();

        drop(theirs);

        disconnected(&mut events).await;
    }

    #[tokio::test]
    async fn closing_while_blocked_on_a_write_reports_disconnected() {
        let block = WireRange::new(0, 0, 16384);
        let (session, mut events, _peer) = requested_with_buffer(64, block).await;

        // The peer stops reading, so writing a 16 KiB block blocks
        session.upload(block);
        tokio::time::sleep(Duration::from_millis(50)).await;
        session.close();

        disconnected(&mut events).await;
    }
}
