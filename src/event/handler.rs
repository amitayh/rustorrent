use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use bit_set::BitSet;
use log::{error, info, warn};
use crate::peer::transport::BoxedStream;
use tokio::time::Instant;

use crate::client::Download;
use crate::command::Command;
use crate::core::{RollingRate, TransferRate};
use crate::event::Event;
use crate::event::sweeper::Sweeper;
use crate::message::{Block, Message};
use crate::peer::choke::Choker;
use crate::peer::stats::{GlobalStats, PeerStats};
use crate::scheduler::PeerPieceResponse;
use crate::scheduler::Scheduler;

/// Handles events from peers and maintains the state of the download.
///
/// The `EventHandler` is responsible for:
/// - Managing peer choking/unchoking decisions through the `Choker`
/// - Scheduling piece downloads and tracking piece availability via the `Scheduler`
/// - Handling timeouts for idle peers and stalled block requests with the `Sweeper`
/// - Tracking global download statistics
/// - Maintaining the set of pieces this peer has
pub struct EventHandler {
    /// Manages peer choking/unchoking decisions
    choker: Choker,

    /// Schedules piece downloads and tracks piece availability
    scheduler: Scheduler,

    /// Handles timeouts for idle peers and stalled block requests
    sweeper: Sweeper,

    /// Tracks global download statistics
    stats: GlobalStats,

    /// Recent transfer rates of each connected peer
    peer_rates: HashMap<SocketAddr, PeerRates>,

    /// Set of pieces that this peer has
    has_pieces: BitSet,

    /// Download metadata and configuration
    download: Arc<Download>,
}

impl EventHandler {
    pub fn new(download: Arc<Download>, has_pieces: BitSet) -> Self {
        let config = &download.config;
        let stats = GlobalStats::new(download.torrent.info.pieces.len(), has_pieces.len());
        let choker = Choker::new(config.optimistic_choking_cycle);
        let scheduler = Scheduler::new(Arc::clone(&download), &has_pieces);
        let sweeper = Sweeper::new(config.idle_peer_timeout, config.block_timeout);
        Self {
            choker,
            scheduler,
            sweeper,
            stats,
            peer_rates: HashMap::new(),
            has_pieces,
            download,
        }
    }

    pub fn handle(&mut self, event: Event) -> Vec<Command> {
        let now = Instant::now();
        match event {
            Event::KeepAliveTicked => vec![Command::Broadcast(Message::KeepAlive)],
            Event::StatsTicked => {
                self.update_global_rates();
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

            Event::SweepTicked(instant) => {
                let result = self.sweeper.sweep(instant);
                let mut commands = Vec::with_capacity(result.peers.len());
                for addr in result.peers {
                    warn!("peer {} has been idle for too long", &addr);
                    commands.push(self.disconnect(addr));
                }
                for (addr, block) in result.blocks {
                    warn!("block requet timed out: {} - {:?}", &addr, &block);
                    for next_block in self.scheduler.release(&addr, block) {
                        commands.push(self.request(addr, next_block, now));
                    }
                }
                commands
            }

            Event::MessageReceived(addr, message) => {
                self.sweeper.update_peer_activity(addr, now);
                self.handle_message(addr, message, now)
            }

            Event::StatsUpdated(addr, stats) => {
                let config = &self.download.config;
                let rates = self
                    .peer_rates
                    .entry(addr)
                    .or_insert_with(|| PeerRates::new(config.display_rate_window, config.choking_rate_window));
                rates.record(&stats);
                self.choker.update_peer_transfer_rate(addr, rates.choking_download.rate());
                Vec::new()
            }

            Event::PieceCompleted(piece) => {
                self.stats.completed_pieces += 1;
                self.has_pieces.insert(piece);
                self.stats.downloaded += self.download.torrent.info.piece_size(piece);
                let mut commands = vec![Command::Broadcast(Message::Have(piece))];
                for not_interesting in self.scheduler.client_has_piece(piece) {
                    commands.push(Command::Send(not_interesting, Message::NotInterested));
                }
                if self.stats.download_complete() {
                    commands.push(Command::DownloadComplete);
                }
                commands
            }

            Event::PieceVerificationFailed(piece) => {
                self.scheduler.invalidate(piece);
                Vec::new()
            }

            Event::StorageFailed(piece, err) => {
                error!("failed storing piece {}: {}, shutting down", piece, err);
                vec![Command::Shutdown]
            }

            Event::ConnectionRequested(addr) => self.establish_connection(addr, None),
            Event::ConnectionAccepted(addr, socket) => {
                self.establish_connection(addr, Some(socket))
            }
            Event::Disconnected(addr) => vec![self.disconnect(addr)],
            Event::ShutdownRequested => vec![Command::Shutdown],
        }
    }

    fn establish_connection(
        &mut self,
        addr: SocketAddr,
        socket: Option<BoxedStream>,
    ) -> Vec<Command> {
        self.stats.connected_peers += 1;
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
        let (upload, download) = self
            .peer_rates
            .values()
            .fold((0.0, 0.0), |(upload, download), rates| {
                (upload + rates.upload.rate().bps(), download + rates.download.rate().bps())
            });
        self.stats.upload_rate = TransferRate::from_bps(upload);
        self.stats.download_rate = TransferRate::from_bps(download);
    }

    fn request(&mut self, addr: SocketAddr, block: Block, now: Instant) -> Command {
        self.sweeper.block_requested(addr, block, now);
        Command::Send(addr, Message::Request(block))
    }

    fn disconnect(&mut self, addr: SocketAddr) -> Command {
        self.choker.peer_disconnected(&addr);
        self.scheduler.peer_disconnected(&addr);
        self.sweeper.peer_disconnected(&addr);
        self.peer_rates.remove(&addr);
        self.stats.connected_peers -= 1;
        Command::RemovePeer(addr)
    }

    fn have(&mut self, addr: SocketAddr, piece: usize, now: Instant) -> Vec<Command> {
        match self.scheduler.peer_has_piece(addr, piece) {
            PeerPieceResponse::NoAction => Vec::new(),
            PeerPieceResponse::ExpressInterest => vec![Command::Send(addr, Message::Interested)],
            PeerPieceResponse::ExpressInterestAndRequest(blocks) => {
                let mut commands = Vec::with_capacity(blocks.len() + 1);
                commands.push(Command::Send(addr, Message::Interested));
                for block in blocks {
                    commands.push(self.request(addr, block, now));
                }
                commands
            }
            PeerPieceResponse::RequestBlocks(blocks) => blocks
                .into_iter()
                .map(|block| self.request(addr, block, now))
                .collect(),
        }
    }

    fn handle_message(&mut self, addr: SocketAddr, message: Message, now: Instant) -> Vec<Command> {
        match message {
            Message::KeepAlive => Vec::new(),

            Message::Choke => {
                self.scheduler.peer_choked(addr);
                Vec::new()
            }

            Message::Unchoke => self
                .scheduler
                .peer_unchoked(addr)
                .into_iter()
                .map(|block| self.request(addr, block, now))
                .collect(),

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
                self.stats.uploaded += block.length;
                vec![Command::Upload(addr, block)]
            }

            Message::Piece(block_data) => {
                let block = Block::from(&block_data);
                if !self.scheduler.block_in_flight(&addr, &block) {
                    warn!("{} sent block {:?} which was not requested", &addr, &block);
                    return Vec::new();
                }
                self.sweeper.block_downloaded(addr, block);
                let mut commands = vec![Command::IntegrateBlock(block_data)];
                for next_block in self.scheduler.block_downloaded(&addr, &block) {
                    commands.push(self.request(addr, next_block, now));
                }
                commands
            }

            Message::Port(port) => {
                info!("peer {} advertised DHT port {}", addr, port);
                Vec::new()
            }

            _ => {
                warn!("unhandled message: {:?}", message);
                Vec::new()
            }
        }
    }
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

    fn record(&mut self, stats: &PeerStats) {
        self.upload.record(stats.upload);
        self.download.record(stats.download);
        self.choking_download.record(stats.download);
    }
}

#[cfg(test)]
mod tests {
    use crate::{client::tests::create_download, message::BlockData};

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
    #[ignore = "not yet done"]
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
                Command::Send(addr, Message::Request(Block::new(0, 0, 16384))),
                Command::Send(addr, Message::Request(Block::new(0, 16384, 16384))),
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
                Message::Piece(block_data.clone())
            )),
            vec![Command::IntegrateBlock(block_data)]
        );

        #[rustfmt::skip]
        assert_eq!(
            handler.handle(Event::MessageReceived(addr, Message::Have(5))),
            vec![Command::Send(addr, Message::Request(Block::new(5, 0, 10517)))]
        );

        assert_eq!(
            handler.handle(Event::Disconnected(addr)),
            vec![Command::RemovePeer(addr)]
        );
    }

    fn peer_stats(download_kbps: i32, upload_kbps: i32) -> PeerStats {
        PeerStats {
            download: TransferRate::kbps(download_kbps),
            upload: TransferRate::kbps(upload_kbps),
        }
    }

    fn reported_stats(handler: &mut EventHandler) -> GlobalStats {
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

        handler.handle(Event::StatsUpdated(peer1, peer_stats(10, 1)));
        handler.handle(Event::StatsUpdated(peer2, peer_stats(10, 3)));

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
        handler.handle(Event::StatsUpdated(peer1, peer_stats(10, 0)));
        handler.handle(Event::StatsUpdated(peer2, peer_stats(10, 0)));

        handler.handle(Event::Disconnected(peer2));

        assert_eq!(reported_stats(&mut handler).download_rate, TransferRate::kbps(10));
    }

    #[test]
    fn rate_reflects_recent_traffic_not_lifetime_average() {
        let mut handler = create_event_handler();
        let peer = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(peer));
        let window = handler.download.config.display_rate_window.as_secs();

        // A long fast stretch, then the peer slows down
        for _ in 0..60 {
            handler.handle(Event::StatsUpdated(peer, peer_stats(1000, 0)));
        }
        for _ in 0..window {
            handler.handle(Event::StatsUpdated(peer, peer_stats(10, 0)));
        }
        assert_eq!(reported_stats(&mut handler).download_rate, TransferRate::kbps(10));

        // The peer goes idle
        for _ in 0..window {
            handler.handle(Event::StatsUpdated(peer, peer_stats(0, 0)));
        }
        assert_eq!(reported_stats(&mut handler).download_rate, TransferRate::kbps(0));
    }

    #[test]
    fn download_complete_is_reported_once_when_the_last_piece_completes() {
        let mut handler = create_event_handler();
        let total_pieces = handler.download.torrent.info.total_pieces();
        // A seeder unchokes us, so every piece becomes active (completed pieces always were)
        let seeder = "127.0.0.1:6881".parse().unwrap();
        handler.handle(Event::ConnectionRequested(seeder));
        let all_pieces = BitSet::from_iter(0..total_pieces);
        handler.handle(Event::MessageReceived(seeder, Message::Bitfield(all_pieces)));
        handler.handle(Event::MessageReceived(seeder, Message::Unchoke));

        for piece in 0..total_pieces - 1 {
            let commands = handler.handle(Event::PieceCompleted(piece));
            assert!(!commands.contains(&Command::DownloadComplete), "piece {}", piece);
        }

        let commands = handler.handle(Event::PieceCompleted(total_pieces - 1));
        assert_eq!(
            commands.iter().filter(|c| **c == Command::DownloadComplete).count(),
            1
        );

        // Stats keep flowing while seeding
        let stats = reported_stats(&mut handler);
        assert!(stats.download_complete());
    }

    fn create_event_handler() -> EventHandler {
        EventHandler::new(Arc::new(create_download()), BitSet::new())
    }
}
