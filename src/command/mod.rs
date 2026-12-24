mod executor;

use std::net::SocketAddr;

use crate::client::TorrentStats;
use crate::message::{BlockData, Message, WireRange};
use crate::peer::transport::BoxedStream;

pub use executor::*;

#[derive(Debug)]
pub enum Command {
    EstablishConnection(SocketAddr, Option<BoxedStream>),
    Send(SocketAddr, Message),
    Broadcast(Message),
    Upload(SocketAddr, WireRange),
    IntegrateBlock(BlockData),
    /// Ask a peer's session to close; it reports `Event::Disconnected` once it has
    Disconnect(SocketAddr),
    /// Forget a session that has reported `Event::Disconnected`
    RemovePeer(SocketAddr),
    UpdateStats(TorrentStats),
    /// The last missing piece was verified: notify the application, once
    DownloadComplete,
    Shutdown,
}

#[cfg(test)]
impl PartialEq for Command {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::EstablishConnection(addr1, _), Self::EstablishConnection(addr2, _)) => {
                addr1 == addr2
            }
            (Self::Send(addr1, message1), Self::Send(addr2, message2)) => {
                addr1 == addr2 && message1 == message2
            }
            (Self::Broadcast(message1), Self::Broadcast(message2)) => message1 == message2,
            (Self::Upload(addr1, block1), Self::Upload(addr2, block2)) => {
                addr1 == addr2 && block1 == block2
            }
            (Self::IntegrateBlock(block1), Self::IntegrateBlock(block2)) => block1 == block2,
            (Self::Disconnect(addr1), Self::Disconnect(addr2)) => addr1 == addr2,
            (Self::RemovePeer(addr1), Self::RemovePeer(addr2)) => addr1 == addr2,
            (Self::UpdateStats(stats1), Self::UpdateStats(stats2)) => stats1 == stats2,
            (Self::DownloadComplete, Self::DownloadComplete) => true,
            (Self::Shutdown, Self::Shutdown) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
impl Eq for Command {}
