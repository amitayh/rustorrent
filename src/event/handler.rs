use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use crate::peer::transport::BoxedStream;
use bit_set::BitSet;
use log::{debug, error, info, warn};
use tokio::time::Instant;

use crate::client::{TorrentContext, TorrentStats};
use crate::command::Command;
use crate::core::{RollingRate, TransferRate};
use crate::event::Event;
use crate::event::watchdog::Watchdog;
use crate::message::{BlockData, Message, WireRange};
use crate::peer::choke::Choker;
use crate::peer::stats::PeerTraffic;
use crate::picker::{PiecePicker, Requests};

/// Handles events from peers and maintains the state of the download.
///
/// The `EventHandler` is responsible for:
/// - Managing peer choking/unchoking decisions through the `Choker`
/// - Picking pieces to download and tracking their availability via the `PiecePicker`
/// - Handling timeouts for idle peers and stalled block requests with the `Watchdog`
/// - Tracking global download statistics
/// - Maintaining the set of pieces this peer has
pub struct EventHandler {
    /// Manages peer choking/unchoking decisions
    choker: Choker,

    /// Schedules piece downloads and tracks piece availability
    picker: PiecePicker,

    /// Handles timeouts for idle peers and stalled block requests
    watchdog: Watchdog,

    /// Tracks global download statistics
    stats: TorrentStats,

    /// Every peer connection that has not yet reported `Event::Disconnected`.
    /// Peer events are checked against it before the choker, picker or
    /// watchdog see them, so they only ever hear about live peers.
    peers: HashMap<SocketAddr, Peer>,

    /// Set of pieces that this peer has
    has_pieces: BitSet,

    /// The torrent and the settings
    context: Arc<TorrentContext>,
}

impl EventHandler {
    pub fn new(context: Arc<TorrentContext>, has_pieces: BitSet) -> Self {
        let config = &context.config;
        let stats = TorrentStats::new(context.metainfo.info.piece_hashes.len(), has_pieces.len());
        let choker = Choker::new(config.optimistic_choking_cycle);
        let picker = PiecePicker::new(Arc::clone(&context), &has_pieces);
        let watchdog = Watchdog::new(config.idle_peer_timeout, config.block_timeout);
        Self {
            choker,
            picker,
            watchdog,
            stats,
            peers: HashMap::new(),
            has_pieces,
            context,
        }
    }

    pub fn handle(&mut self, event: Event) -> Vec<Command> {
        let now = Instant::now();
        match event {
            Event::KeepAliveTicked => vec![Command::Broadcast(Message::KeepAlive)],
            Event::StatsTicked => {
                self.update_global_rates();
                self.stats.connected_peers = self.connected_peers().count();
                vec![Command::UpdateStats(self.stats.clone())]
            }

            Event::ChokeTicked => {
                let decision = self.choker.run();
                let choke = decision
                    .peers_to_choke
                    .into_iter()
                    .map(|addr| Command::Send(addr, Message::Choke));
                let unchoke = decision
                    .peers_to_unchoke
                    .into_iter()
                    .map(|addr| Command::Send(addr, Message::Unchoke));
                choke.chain(unchoke).collect()
            }

            Event::WatchdogTicked(instant) => {
                let expired = self.watchdog.expired(instant);
                let mut commands = Vec::with_capacity(expired.peers.len());
                for addr in expired.peers {
                    warn!("peer {} has been idle for too long", &addr);
                    commands.extend(self.close(addr));
                }
                for (addr, block) in expired.blocks {
                    warn!("block request timed out: {} - {:?}", &addr, &block);
                    let requests = self.picker.block_timed_out(&addr, block);
                    self.apply(requests, now, &mut commands);
                }
                commands
            }

            Event::MessageReceived(addr, message) => {
                if self.connected_peer(&addr).is_none() {
                    debug!(
                        "ignoring {:?} from {}, which is not connected",
                        message, addr
                    );
                    return Vec::new();
                }
                self.watchdog.update_peer_activity(addr, now);
                self.handle_message(addr, message, now)
            }

            Event::StatsUpdated(addr, stats) => {
                let Some(rates) = self.connected_peer(&addr) else {
                    debug!("ignoring stats from {}, which is not connected", addr);
                    return Vec::new();
                };
                rates.record(&stats);
                let choking_rate = rates.choking_download.rate();
                self.choker.update_peer_transfer_rate(addr, choking_rate);
                Vec::new()
            }

            Event::PieceCompleted(piece) => {
                self.stats.completed_pieces += 1;
                self.has_pieces.insert(piece);
                self.stats.downloaded += self.context.metainfo.info.piece_size(piece);
                let mut commands = vec![Command::Broadcast(Message::Have(piece))];
                for not_interesting in self.picker.piece_completed(piece) {
                    commands.push(Command::Send(not_interesting, Message::NotInterested));
                }
                if self.stats.download_complete() {
                    commands.push(Command::DownloadComplete);
                }
                commands
            }

            Event::PieceVerificationFailed(piece) => {
                let requests = self.picker.piece_failed(piece);
                self.requested(requests, now)
            }

            Event::StorageFailed(piece, err) => {
                error!("failed storing piece {}: {}, shutting down", piece, err);
                vec![Command::Shutdown]
            }

            Event::ConnectionRequested(addr) => self.establish_connection(addr, None),
            Event::ConnectionAccepted(addr, socket) => {
                self.establish_connection(addr, Some(socket))
            }
            Event::Disconnected(addr) => self.disconnected(addr),
            Event::ShutdownRequested => vec![Command::Shutdown],
        }
    }

    fn establish_connection(
        &mut self,
        addr: SocketAddr,
        socket: Option<BoxedStream>,
    ) -> Vec<Command> {
        if self.peers.contains_key(&addr) {
            // Already connected, or still closing: wait for its `Disconnected`
            debug!("ignoring connection to {}, which already has one", addr);
            return Vec::new();
        }
        let config = &self.context.config;
        let rates = PeerRates::new(config.display_rate_window, config.choking_rate_window);
        self.peers.insert(addr, Peer::Connected(Box::new(rates)));
        let mut commands = Vec::with_capacity(2);
        commands.push(Command::EstablishConnection(addr, socket));
        if !self.has_pieces.is_empty() {
            let pieces = self.has_pieces.clone();
            commands.push(Command::Send(addr, Message::Bitfield(pieces)));
        }
        commands
    }

    /// Peers transfer in parallel, so the global rate is the sum of their rates.
    fn update_global_rates(&mut self) {
        let (upload, download) =
            self.connected_peers()
                .fold((0.0, 0.0), |(upload, download), rates| {
                    (
                        upload + rates.upload.rate().bps(),
                        download + rates.download.rate().bps(),
                    )
                });
        self.stats.upload_rate = TransferRate::from_bps(upload);
        self.stats.download_rate = TransferRate::from_bps(download);
    }

    /// Turn the picker's requests into messages, and let the watchdog time them.
    fn apply(&mut self, requests: Requests, now: Instant, commands: &mut Vec<Command>) {
        commands.reserve(requests.cancel.len() + requests.send.len());
        for (addr, block) in requests.cancel {
            self.watchdog.request_cancelled(addr, block);
            commands.push(Command::Send(addr, Message::Cancel(block)));
        }
        for (addr, block) in requests.send {
            self.watchdog.block_requested(addr, block, now);
            commands.push(Command::Send(addr, Message::Request(block)));
        }
    }

    fn requested(&mut self, requests: Requests, now: Instant) -> Vec<Command> {
        let mut commands = Vec::new();
        self.apply(requests, now, &mut commands);
        commands
    }

    /// The rates of a live peer, or `None` if its events should be ignored.
    fn connected_peer(&mut self, addr: &SocketAddr) -> Option<&mut PeerRates> {
        match self.peers.get_mut(addr) {
            Some(Peer::Connected(rates)) => Some(rates.as_mut()),
            Some(Peer::Closing) | None => None,
        }
    }

    fn connected_peers(&self) -> impl Iterator<Item = &PeerRates> {
        self.peers.values().filter_map(|peer| match peer {
            Peer::Connected(rates) => Some(rates.as_ref()),
            Peer::Closing => None,
        })
    }

    /// We decided to drop a peer. Its work goes to other peers right away, but
    /// the connection is only forgotten once it reports `Event::Disconnected`.
    fn close(&mut self, addr: SocketAddr) -> Option<Command> {
        self.connected_peer(&addr)?;
        self.peers.insert(addr, Peer::Closing);
        self.release(&addr);
        Some(Command::Disconnect(addr))
    }

    /// A connection ended. This is the last event it sends.
    fn disconnected(&mut self, addr: SocketAddr) -> Vec<Command> {
        match self.peers.remove(&addr) {
            Some(Peer::Connected(_)) => self.release(&addr),
            Some(Peer::Closing) => (),
            None => {
                debug!("ignoring disconnect of {}, which is not connected", addr);
                return Vec::new();
            }
        }
        vec![Command::RemovePeer(addr)]
    }

    /// Forget everything the decision makers know about a peer.
    fn release(&mut self, addr: &SocketAddr) {
        self.choker.peer_disconnected(addr);
        self.picker.peer_disconnected(addr);
        self.watchdog.peer_disconnected(addr);
    }

    fn have(&mut self, addr: SocketAddr, piece: usize, now: Instant) -> Vec<Command> {
        let have = self.picker.peer_has_piece(addr, piece);
        let mut commands = Vec::new();
        if have.express_interest {
            commands.push(Command::Send(addr, Message::Interested));
        }
        self.apply(have.requests, now, &mut commands);
        commands
    }

    fn handle_message(&mut self, addr: SocketAddr, message: Message, now: Instant) -> Vec<Command> {
        match message {
            Message::KeepAlive => Vec::new(),

            Message::Choke => {
                self.picker.peer_choked(addr);
                Vec::new()
            }

            Message::Unchoke => {
                let requests = self.picker.peer_unchoked(addr);
                self.requested(requests, now)
            }

            Message::Interested => {
                self.choker.peer_interested(addr);
                Vec::new()
            }

            Message::NotInterested => {
                self.choker.peer_not_interested(&addr);
                Vec::new()
            }

            Message::Have(piece) => self.have(addr, piece, now),

            Message::Bitfield(pieces) => pieces
                .iter()
                .flat_map(|piece| self.have(addr, piece, now))
                .collect(),

            Message::Request(block) => {
                if !self.choker.is_unchoked(&addr) {
                    warn!("{} requested block while being choked", addr);
                    return Vec::new();
                }
                if !self.has_pieces.contains(block.piece) {
                    warn!("{} requested block which is not available", addr);
                    return Vec::new();
                }
                let piece_size = self.context.metainfo.info.piece_size(block.piece);
                if !is_valid_request(&block, piece_size) {
                    warn!("{} sent an invalid request: {:?}", addr, block);
                    return Vec::new();
                }
                self.stats.uploaded += block.length;
                vec![Command::Upload(addr, block)]
            }

            Message::Block {
                piece,
                offset,
                data,
            } => {
                let block_data = BlockData {
                    piece,
                    offset,
                    data: data.into(),
                };
                let block = WireRange::from(&block_data);
                if !self.picker.block_in_flight(&addr, &block) {
                    // Expected in end game: another peer delivered it first, and
                    // this copy crossed our cancel
                    debug!(
                        "ignoring block {:?} from {}, which is not requested from it",
                        &block, &addr
                    );
                    return Vec::new();
                }
                self.watchdog.block_downloaded(addr, block);
                let mut commands = vec![Command::IntegrateBlock(block_data)];
                let requests = self.picker.block_downloaded(&addr, &block);
                self.apply(requests, now, &mut commands);
                commands
            }

            // The peer's session drops the upload itself, if it is not sent yet
            Message::Cancel(_) => Vec::new(),

            Message::Port(port) => {
                info!("peer {} advertised DHT port {}", addr, port);
                Vec::new()
            }
        }
    }
}

/// The longest block a peer may request. Clients normally ask for 16 KiB.
const MAX_REQUEST_LENGTH: usize = 128 * 1024;

/// Whether a requested block is of a sensible length and within its piece. The
/// numbers come from the peer, and we allocate `length` bytes to serve it.
fn is_valid_request(block: &WireRange, piece_size: usize) -> bool {
    (1..=MAX_REQUEST_LENGTH).contains(&block.length)
        && block
            .offset
            .checked_add(block.length)
            .is_some_and(|end| end <= piece_size)
}

/// A peer connection, as the handler sees it.
enum Peer {
    /// Live: its events are handled
    Connected(Box<PeerRates>),
    /// We asked it to close: its events are ignored until it reports `Disconnected`
    Closing,
}

/// Rolling transfer rates of a single peer.
struct PeerRates {
    /// Short window, for reporting
    upload: RollingRate,
    download: RollingRate,
    /// Longer window, for choking decisions
    choking_download: RollingRate,
}

impl PeerRates {
    fn new(display_window: std::time::Duration, choking_window: std::time::Duration) -> Self {
        Self {
            upload: RollingRate::new(display_window),
            download: RollingRate::new(display_window),
            choking_download: RollingRate::new(choking_window),
        }
    }

    fn record(&mut self, stats: &PeerTraffic) {
        self.upload.record(stats.upload);
        self.download.record(stats.download);
        self.choking_download.record(stats.download);
    }
}

#[cfg(test)]
mod tests {
    use crate::client::tests::create_context;

    use super::*;

    #[test]
    fn keep_alive() {
        let mut event_handler = create_event_handler();

        assert_eq!(
            event_handler.handle(Event::KeepAliveTicked),
            vec![Command::Broadcast(Message::KeepAlive)]
        );
    }

    #[test]
    fn sequence() {
        let _ = env_logger::try_init();

        let mut handler = create_event_handler();

        let addr = "127.0.0.1:6881".parse().unwrap();

        assert_eq!(
            handler.handle(Event::ConnectionRequested(addr)),
            vec![Command::EstablishConnection(addr, None)]
        );

        assert_eq!(
            handler.handle(Event::MessageReceived(addr, Message::Have(0))),
            vec![Command::Send(addr, Message::Interested)]
        );

        assert_eq!(
            handler.handle(Event::MessageReceived(addr, Message::Unchoke)),
            vec![
                Command::Send(addr, Message::Request(WireRange::new(0, 0, 16384))),
                Command::Send(addr, Message::Request(WireRange::new(0, 16384, 16384))),
            ]
        );

        let block_data = BlockData {
            piece: 0,
            offset: 0,
            data: vec![0; 16384],
        };
        assert_eq!(
            handler.handle(Event::MessageReceived(
                addr,
                Message::from(block_data.clone())
            )),
            vec![Command::IntegrateBlock(block_data)]
        );

        #[rustfmt::skip]
        assert_eq!(
            handler.handle(Event::MessageReceived(addr, Message::Have(5))),
            vec![Command::Send(addr, Message::Request(WireRange::new(5, 0, 6757)))]
        );

        assert_eq!(
            handler.handle(Event::Disconnected(addr)),
            vec![Command::RemovePeer(addr)]
        );
    }

    fn peer_traffic(download_kbps: i32, upload_kbps: i32) -> PeerTraffic {
        PeerTraffic {
            download: TransferRate::kbps(download_kbps),
            upload: TransferRate::kbps(upload_kbps),
        }
    }

    fn reported_stats(handler: &mut EventHandler) -> TorrentStats {
        match handler.handle(Event::StatsTicked).as_slice() {
            [Command::UpdateStats(stats)] => stats.clone(),
            other => panic!("unexpected commands: {:?}", other),
        }
    }

    #[test]
    fn global_rate_is_the_sum_of_peer_rates() {
        let mut handler = create_event_handler();
        let peer1 = "127.0.0.1:6881".parse().unwrap();
        let peer2 = "127.0.0.2:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer1));
        handler.handle(Event::ConnectionRequested(peer2));

        handler.handle(Event::StatsUpdated(peer1, peer_traffic(10, 1)));
        handler.handle(Event::StatsUpdated(peer2, peer_traffic(10, 3)));

        let stats = reported_stats(&mut handler);
        assert_eq!(stats.download_rate, TransferRate::kbps(20));
        assert_eq!(stats.upload_rate, TransferRate::kbps(4));
    }

    #[test]
    fn disconnected_peer_no_longer_counts_towards_rate() {
        let mut handler = create_event_handler();
        let peer1 = "127.0.0.1:6881".parse().unwrap();
        let peer2 = "127.0.0.2:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer1));
        handler.handle(Event::ConnectionRequested(peer2));
        handler.handle(Event::StatsUpdated(peer1, peer_traffic(10, 0)));
        handler.handle(Event::StatsUpdated(peer2, peer_traffic(10, 0)));

        handler.handle(Event::Disconnected(peer2));

        assert_eq!(
            reported_stats(&mut handler).download_rate,
            TransferRate::kbps(10)
        );
    }

    #[test]
    fn rate_reflects_recent_traffic_not_lifetime_average() {
        let mut handler = create_event_handler();
        let peer = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer));
        let window = handler.context.config.display_rate_window.as_secs();

        // A long fast stretch, then the peer slows down
        for _ in 0..60 {
            handler.handle(Event::StatsUpdated(peer, peer_traffic(1000, 0)));
        }
        for _ in 0..window {
            handler.handle(Event::StatsUpdated(peer, peer_traffic(10, 0)));
        }
        assert_eq!(
            reported_stats(&mut handler).download_rate,
            TransferRate::kbps(10)
        );

        // The peer goes idle
        for _ in 0..window {
            handler.handle(Event::StatsUpdated(peer, peer_traffic(0, 0)));
        }
        assert_eq!(
            reported_stats(&mut handler).download_rate,
            TransferRate::kbps(0)
        );
    }

    #[test]
    fn download_complete_is_reported_once_when_the_last_piece_completes() {
        let mut handler = create_event_handler();
        let total_pieces = handler.context.metainfo.info.total_pieces();
        // A seeder unchokes us and delivers every block (completed pieces always were active)
        let seeder = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(seeder));
        let all_pieces = BitSet::from_iter(0..total_pieces);
        handler.handle(Event::MessageReceived(
            seeder,
            Message::Bitfield(all_pieces),
        ));
        let mut requested =
            requested_blocks(handler.handle(Event::MessageReceived(seeder, Message::Unchoke)));
        while let Some(block) = requested.pop() {
            let data = BlockData {
                piece: block.piece,
                offset: block.offset,
                data: vec![0; block.length],
            };
            let commands = handler.handle(Event::MessageReceived(seeder, Message::from(data)));
            requested.extend(requested_blocks(commands));
        }

        for piece in 0..total_pieces - 1 {
            let commands = handler.handle(Event::PieceCompleted(piece));
            assert!(
                !commands.contains(&Command::DownloadComplete),
                "piece {}",
                piece
            );
        }

        let commands = handler.handle(Event::PieceCompleted(total_pieces - 1));
        assert_eq!(
            commands
                .iter()
                .filter(|c| **c == Command::DownloadComplete)
                .count(),
            1
        );

        // Stats keep flowing while seeding
        let stats = reported_stats(&mut handler);
        assert!(stats.download_complete());
    }

    #[test]
    fn last_missing_piece_is_requested_again_when_it_fails_verification() {
        let mut handler = create_event_handler();
        let info = &handler.context.metainfo.info;
        let last = info.total_pieces() - 1;
        let piece_size = info.piece_size(last);
        handler = EventHandler::new(Arc::clone(&handler.context), BitSet::from_iter(0..last));
        let seeder = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(seeder));
        handler.handle(Event::MessageReceived(seeder, Message::Have(last)));
        let requested =
            requested_blocks(handler.handle(Event::MessageReceived(seeder, Message::Unchoke)));
        assert_eq!(
            requested.iter().map(|b| b.length).sum::<usize>(),
            piece_size
        );
        for block in &requested {
            let data = BlockData {
                piece: block.piece,
                offset: block.offset,
                data: vec![0; block.length],
            };
            handler.handle(Event::MessageReceived(seeder, Message::from(data)));
        }

        // Nothing is in flight, so no later event would request it
        let commands = handler.handle(Event::PieceVerificationFailed(last));

        assert_eq!(requested_blocks(commands), requested);
    }

    #[test]
    fn only_requests_within_a_piece_and_of_sensible_length_are_valid() {
        let piece_size = 2 * MAX_REQUEST_LENGTH;
        let valid =
            |offset, length| is_valid_request(&WireRange::new(0, offset, length), piece_size);

        assert!(valid(0, 16384));
        assert!(valid(piece_size - 16384, 16384));
        assert!(valid(0, MAX_REQUEST_LENGTH));

        assert!(!valid(0, 0));
        assert!(!valid(0, MAX_REQUEST_LENGTH + 1));
        assert!(!valid(piece_size - 16384, 16385));
        assert!(!valid(usize::MAX, 1));
    }

    #[test]
    fn invalid_request_from_an_unchoked_peer_is_not_uploaded() {
        let context = Arc::new(create_context());
        let mut handler = EventHandler::new(context, BitSet::from_iter([0]));
        let peer = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer));
        handler.handle(Event::MessageReceived(peer, Message::Interested));
        assert!(
            handler
                .handle(Event::ChokeTicked)
                .contains(&Command::Send(peer, Message::Unchoke))
        );

        let oversized = WireRange::new(0, 0, u32::MAX as usize);
        assert_eq!(
            handler.handle(Event::MessageReceived(peer, Message::Request(oversized))),
            vec![]
        );
        assert_eq!(reported_stats(&mut handler).uploaded, 0);

        let block = WireRange::new(0, 0, 16384);
        assert_eq!(
            handler.handle(Event::MessageReceived(peer, Message::Request(block))),
            vec![Command::Upload(peer, block)]
        );
    }

    fn requested_blocks(commands: Vec<Command>) -> Vec<WireRange> {
        commands
            .into_iter()
            .filter_map(|command| match command {
                Command::Send(_, Message::Request(block)) => Some(block),
                _ => None,
            })
            .collect()
    }

    /// Let the peer go quiet past the idle timeout, then let the watchdog check
    fn expire_idle(handler: &mut EventHandler, addr: SocketAddr) -> Vec<Command> {
        handler.handle(Event::MessageReceived(addr, Message::KeepAlive));
        let timeout = handler.context.config.idle_peer_timeout;
        let later = Instant::now() + timeout + std::time::Duration::from_secs(1);
        handler.handle(Event::WatchdogTicked(later))
    }

    fn block_data(piece: usize) -> BlockData {
        BlockData {
            piece,
            offset: 0,
            data: vec![0; 16384],
        }
    }

    #[test]
    fn idle_peer_is_closed_then_removed_once_disconnected() {
        let mut handler = create_event_handler();
        let peer = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer));

        assert_eq!(
            expire_idle(&mut handler, peer),
            vec![Command::Disconnect(peer)]
        );
        assert_eq!(reported_stats(&mut handler).connected_peers, 0);

        assert_eq!(
            handler.handle(Event::Disconnected(peer)),
            vec![Command::RemovePeer(peer)]
        );
        assert_eq!(handler.handle(Event::Disconnected(peer)), vec![]);
        assert_eq!(reported_stats(&mut handler).connected_peers, 0);
    }

    #[test]
    fn late_events_from_a_closed_peer_are_ignored() {
        let mut handler = create_event_handler();
        let peer = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer));
        handler.handle(Event::StatsUpdated(peer, peer_traffic(10, 10)));
        expire_idle(&mut handler, peer);

        // Events the peer had queued before its connection closed
        let total_pieces = handler.context.metainfo.info.total_pieces();
        let late_events = vec![
            Event::StatsUpdated(peer, peer_traffic(10, 10)),
            Event::MessageReceived(peer, Message::Have(0)),
            Event::MessageReceived(peer, Message::Bitfield(BitSet::from_iter(0..total_pieces))),
            Event::MessageReceived(peer, Message::Unchoke),
            Event::MessageReceived(peer, Message::Interested),
            Event::MessageReceived(peer, Message::from(block_data(0))),
        ];
        for event in late_events {
            let description = format!("{:?}", event);
            assert_eq!(handler.handle(event), vec![], "{}", description);
        }
        // Had the late `Interested` reached the choker, it would unchoke the peer
        assert_eq!(handler.handle(Event::ChokeTicked), vec![]);

        let stats = reported_stats(&mut handler);
        assert_eq!(stats.download_rate, TransferRate::kbps(0));
        assert_eq!(stats.upload_rate, TransferRate::kbps(0));
    }

    #[test]
    fn events_from_unknown_peers_are_ignored() {
        let mut handler = create_event_handler();
        let stranger = "127.0.0.9:6881".parse().unwrap();

        assert_eq!(
            handler.handle(Event::MessageReceived(stranger, Message::Have(0))),
            vec![]
        );
        assert_eq!(
            handler.handle(Event::StatsUpdated(stranger, peer_traffic(10, 0))),
            vec![]
        );
        assert_eq!(handler.handle(Event::Disconnected(stranger)), vec![]);
        assert_eq!(
            reported_stats(&mut handler).download_rate,
            TransferRate::kbps(0)
        );
    }

    #[test]
    fn piece_from_a_peer_that_never_unchoked_us_is_ignored() {
        let mut handler = create_event_handler();
        let peer = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer));

        assert_eq!(
            handler.handle(Event::MessageReceived(peer, Message::from(block_data(0)))),
            vec![]
        );
    }

    #[test]
    fn repeated_connection_requests_connect_once() {
        let mut handler = create_event_handler();
        let peer = "127.0.0.1:6881".parse().unwrap();

        assert_eq!(
            handler.handle(Event::ConnectionRequested(peer)),
            vec![Command::EstablishConnection(peer, None)]
        );
        assert_eq!(handler.handle(Event::ConnectionRequested(peer)), vec![]);
        let (socket, _) = tokio::io::duplex(64);
        assert_eq!(
            handler.handle(Event::ConnectionAccepted(peer, Box::new(socket))),
            vec![]
        );
        assert_eq!(reported_stats(&mut handler).connected_peers, 1);
    }

    #[test]
    fn closing_peer_can_reconnect_only_after_it_disconnected() {
        let mut handler = create_event_handler();
        let peer = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer));
        expire_idle(&mut handler, peer);

        assert_eq!(handler.handle(Event::ConnectionRequested(peer)), vec![]);
        handler.handle(Event::Disconnected(peer));
        assert_eq!(
            handler.handle(Event::ConnectionRequested(peer)),
            vec![Command::EstablishConnection(peer, None)]
        );
        assert_eq!(reported_stats(&mut handler).connected_peers, 1);
    }

    #[test]
    fn in_end_game_the_first_copy_of_a_block_wins_and_the_others_are_cancelled() {
        let mut handler = create_event_handler();
        let total_pieces = handler.context.metainfo.info.total_pieces();
        let seeder = "127.0.0.1:6881".parse().unwrap();
        let other = "127.0.0.2:6881".parse().unwrap();
        let block = WireRange::new(0, 0, 16384);

        // The seeder is asked for every block, which starts end game
        handler.handle(Event::ConnectionRequested(seeder));
        handler.handle(Event::MessageReceived(
            seeder,
            Message::Bitfield(BitSet::from_iter(0..total_pieces)),
        ));
        let requested =
            requested_blocks(handler.handle(Event::MessageReceived(seeder, Message::Unchoke)));
        assert!(requested.contains(&block));

        // Another peer with piece #0 is asked for copies of its blocks
        handler.handle(Event::ConnectionRequested(other));
        handler.handle(Event::MessageReceived(other, Message::Have(0)));
        let requested =
            requested_blocks(handler.handle(Event::MessageReceived(other, Message::Unchoke)));
        assert!(requested.contains(&block));

        // The other peer delivers first: the seeder's request is cancelled
        assert_eq!(
            handler.handle(Event::MessageReceived(other, Message::from(block_data(0)))),
            vec![
                Command::IntegrateBlock(block_data(0)),
                Command::Send(seeder, Message::Cancel(block)),
            ]
        );

        // The seeder's copy crossed the cancel, and is not integrated again
        assert_eq!(
            handler.handle(Event::MessageReceived(seeder, Message::from(block_data(0)))),
            vec![]
        );
    }

    fn create_event_handler() -> EventHandler {
        EventHandler::new(Arc::new(create_context()), BitSet::new())
    }
}
