use std::fs::File;
use std::sync::Arc;

use log::warn;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

use crate::announcer::Announcer;
use crate::client::Notification;
use crate::client::TorrentContext;
use crate::command::Command;
use crate::dht::Dht;
use crate::event::Event;
use crate::peer::sessions::PeerSessions;
use crate::peer::transport::PeerConnector;
use crate::storage::FileReader;
use crate::storage::PieceWriter;

/// Executes commands for managing peer connections, file I/O, and tracker communication
/// in a BitTorrent download.
pub struct CommandExecutor<C> {
    /// One session per connected peer
    sessions: PeerSessions<C>,
    /// Reader for accessing downloaded file data
    reader: Arc<FileReader>,
    /// Writer for saving downloaded pieces to disk
    writer: PieceWriter,
    /// Announces to the tracker for peer discovery and progress reporting
    announcer: Announcer,
    /// DHT node for decentralized peer discovery
    dht: Dht,
    /// Channel for sending notifications about download progress
    notifications: Sender<Notification>,
    /// Stops every task the executor started
    cancellation_token: CancellationToken,
}

impl<C: PeerConnector> CommandExecutor<C> {
    pub fn new(
        context: Arc<TorrentContext>,
        events: Sender<Event>,
        notifications: Sender<Notification>,
        connector: C,
        file: Arc<File>,
        cancellation_token: CancellationToken,
    ) -> Self {
        let reader = Arc::new(FileReader::new(
            Arc::clone(&file),
            context.metainfo.info.piece_size,
        ));
        let writer = PieceWriter::spawn(
            Arc::clone(&context),
            file,
            events.clone(),
            cancellation_token.clone(),
        );
        let announcer = Announcer::spawn(
            Arc::clone(&context),
            events.clone(),
            cancellation_token.clone(),
        );
        let dht = Dht::spawn(
            Arc::clone(&context),
            events.clone(),
            cancellation_token.clone(),
        );
        let sessions = PeerSessions::new(
            context,
            events,
            Arc::new(connector),
            cancellation_token.clone(),
        );
        Self {
            sessions,
            reader,
            writer,
            announcer,
            dht,
            notifications,
            cancellation_token,
        }
    }

    pub fn execute(&mut self, command: Command) -> ExecutionResult {
        match command {
            Command::EstablishConnection(addr, socket) => self.sessions.start(addr, socket),

            Command::Send(addr, message) => self.sessions.send(&addr, message),

            Command::Broadcast(message) => self.sessions.broadcast(message),

            Command::Disconnect(addr) => self.sessions.close(&addr),

            Command::RemovePeer(addr) => self.sessions.remove(&addr),

            Command::Upload(addr, block) => {
                let reader = Arc::clone(&self.reader);
                let tx = self.sessions.peer_tx(&addr);
                tokio::spawn(async move {
                    if let Err(err) = reader.read(block, tx).await {
                        warn!("[{}] failed uploading {:?}: {}", addr, block, err);
                    }
                });
            }

            Command::IntegrateBlock(block_data) => self.writer.write(block_data),

            Command::UpdateStats(stats) => {
                self.announcer
                    .update_progress(stats.downloaded, stats.uploaded);
                self.send_notification(Notification::Stats(stats));
            }

            Command::DownloadComplete => self.send_notification(Notification::DownloadComplete),

            Command::Shutdown => {
                // Shutdown can come from inside (a storage failure), not only
                // from Ctrl-C: stop the announcer, DHT and peers either way.
                self.cancellation_token.cancel();
                self.send_notification(Notification::ShuttingDown);
                return ExecutionResult::Stop;
            }
        }
        ExecutionResult::Continue
    }

    pub async fn join(self) {
        if let Err(err) = self.announcer.join().await {
            warn!("error encountered while shutting down announcer: {:?}", err);
        }
        if let Err(err) = self.dht.join().await {
            warn!("error encountered while shutting down DHT: {:?}", err);
        }
        self.writer.join().await;
        self.sessions.join().await;
    }

    fn send_notification(&self, notification: Notification) {
        if let Err(err) = self.notifications.try_send(notification) {
            warn!("failed sending notification: {:?}", err);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutionResult {
    Continue,
    Stop,
}
