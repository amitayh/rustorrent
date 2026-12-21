use std::fs::File;
use std::sync::Arc;

use log::warn;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

use crate::client::Download;
use crate::client::Notification;
use crate::command::Command;
use crate::dht::Dht;
use crate::event::Event;
use crate::peer::connection_manager::ConnectionManager;
use crate::peer::transport::PeerConnector;
use crate::storage::FileReader;
use crate::storage::FileWriter;
use crate::tracker::Tracker;

/// Executes commands for managing peer connections, file I/O, and tracker communication
/// in a BitTorrent download.
pub struct CommandExecutor<C> {
    /// Active peer connections
    connection_manager: ConnectionManager<C>,
    /// Reader for accessing downloaded file data
    reader: Arc<FileReader>,
    /// Writer for saving downloaded pieces to disk
    writer: FileWriter,
    /// Tracker connection for peer discovery and stats reporting
    tracker: Tracker,
    /// DHT node for decentralized peer discovery
    dht: Dht,
    /// Channel for sending notifications about download progress
    notifications: Sender<Notification>,
    /// Stops every task the executor started
    cancellation_token: CancellationToken,
}

impl<C: PeerConnector> CommandExecutor<C> {
    pub fn new(
        download: Arc<Download>,
        events: Sender<Event>,
        notifications: Sender<Notification>,
        connector: C,
        file: Arc<File>,
        cancellation_token: CancellationToken,
    ) -> Self {
        let reader = Arc::new(FileReader::new(
            Arc::clone(&file),
            download.torrent.info.piece_size,
        ));
        let writer = FileWriter::spawn(
            Arc::clone(&download),
            file,
            events.clone(),
            cancellation_token.clone(),
        );
        let tracker = Tracker::spawn(
            Arc::clone(&download),
            events.clone(),
            cancellation_token.clone(),
        );
        let dht = Dht::spawn(
            Arc::clone(&download),
            events.clone(),
            cancellation_token.clone(),
        );
        let connection_manager = ConnectionManager::new(
            download,
            events,
            Arc::new(connector),
            cancellation_token.clone(),
        );
        Self {
            connection_manager,
            reader,
            writer,
            tracker,
            dht,
            notifications,
            cancellation_token,
        }
    }

    pub fn execute(&mut self, command: Command) -> ExecutionResult {
        match command {
            Command::EstablishConnection(addr, socket) => {
                self.connection_manager.start(addr, socket)
            }

            Command::Send(addr, message) => self.connection_manager.send(&addr, message),

            Command::Broadcast(message) => self.connection_manager.broadcast(message),

            Command::Disconnect(addr) => self.connection_manager.close(&addr),

            Command::RemovePeer(addr) => self.connection_manager.remove(&addr),

            Command::Upload(addr, block) => {
                let reader = Arc::clone(&self.reader);
                let tx = self.connection_manager.peer_tx(&addr);
                tokio::spawn(async move {
                    if let Err(err) = reader.read(block, tx).await {
                        warn!("[{}] failed uploading {:?}: {}", addr, block, err);
                    }
                });
            }

            Command::IntegrateBlock(block_data) => self.writer.write(block_data),

            Command::UpdateStats(stats) => {
                self.tracker
                    .update_progress(stats.downloaded, stats.uploaded);
                self.send_notification(Notification::Stats(stats));
            }

            Command::DownloadComplete => self.send_notification(Notification::DownloadComplete),

            Command::Shutdown => {
                // Shutdown can come from inside (a storage failure), not only
                // from Ctrl-C: stop the tracker, DHT and peers either way.
                self.cancellation_token.cancel();
                self.send_notification(Notification::ShuttingDown);
                return ExecutionResult::Stop;
            }
        }
        ExecutionResult::Continue
    }

    pub async fn join(self) {
        if let Err(err) = self.tracker.join().await {
            warn!("error encountered while shutting down tracker: {:?}", err);
        }
        if let Err(err) = self.dht.join().await {
            warn!("error encountered while shutting down DHT: {:?}", err);
        }
        self.writer.join().await;
        self.connection_manager.join().await;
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
