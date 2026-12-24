use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use log::warn;
use tokio::sync::mpsc::Sender;
use tokio_util::sync::CancellationToken;

use crate::client::TorrentContext;
use crate::event::Event;
use crate::message::{Message, WireRange};
use crate::peer::session::PeerSession;
use crate::peer::transport::{BoxedStream, PeerConnector};
use crate::storage::FileReader;

/// The sessions of all peers we are connected to, by address.
pub struct PeerSessions<C> {
    peers: HashMap<SocketAddr, PeerSession>,
    context: Arc<TorrentContext>,
    events: Sender<Event>,
    connector: Arc<C>,
    /// Reads the blocks peers request; each session gets a copy
    reader: FileReader,
    cancellation_token: CancellationToken,
}

impl<C: PeerConnector> PeerSessions<C> {
    pub fn new(
        context: Arc<TorrentContext>,
        events: Sender<Event>,
        connector: Arc<C>,
        reader: FileReader,
        cancellation_token: CancellationToken,
    ) -> Self {
        Self {
            peers: HashMap::new(),
            context,
            events,
            connector,
            reader,
            cancellation_token,
        }
    }

    pub fn start(&mut self, addr: SocketAddr, socket: Option<BoxedStream>) {
        if self.peers.contains_key(&addr) {
            return;
        }
        let session = PeerSession::spawn(
            addr,
            socket,
            Arc::clone(&self.connector),
            self.events.clone(),
            Arc::clone(&self.context),
            self.reader.clone(),
            self.cancellation_token.child_token(),
        );
        self.peers.insert(addr, session);
    }

    /// Ask a connection to close. Its entry stays until it reports
    /// `Event::Disconnected` and the handler asks to remove it.
    pub fn close(&self, addr: &SocketAddr) {
        self.peer(addr).close();
    }

    /// Forget a connection that has reported `Event::Disconnected`: its task
    /// has already finished.
    pub fn remove(&mut self, addr: &SocketAddr) {
        self.peers.remove(addr).expect("invalid peer");
    }

    pub fn upload(&self, addr: &SocketAddr, block: WireRange) {
        self.peer(addr).upload(block);
    }

    pub fn send(&self, addr: &SocketAddr, message: Message) {
        self.peer(addr).send(message);
    }

    pub fn broadcast(&self, message: Message) {
        for peer in self.peers.values() {
            peer.send(message.clone());
        }
    }

    pub async fn join(mut self) {
        for (_, peer) in self.peers.drain() {
            if let Err(err) = peer.join().await {
                warn!("error encountered while shutting down: {:?}", err);
            }
        }
    }

    fn peer(&self, addr: &SocketAddr) -> &PeerSession {
        self.peers.get(addr).expect("invalid peer")
    }
}
