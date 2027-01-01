//! Asks the trackers and the DHT for peers, when the swarm says so. What they know
//! reaches the swarm as events.

pub mod config;
pub mod dht;
mod http;
mod request;
mod response;
pub mod tiers;
pub mod tracker;
mod udp;

use anyhow::Result;
use tokio::sync::mpsc;

use crate::swarm::event::{Announce, Event};
pub use response::AnnounceResponse;
use tracker::Trackers;

/// Asks others for peers.
pub trait Discovery: Send + Sync + 'static {
    /// Announces us to one tracker, and returns its answer. Fails when that takes longer
    /// than `announce.timeout`. The caller may drop this.
    fn announce(&self, announce: Announce)
    -> impl Future<Output = Result<AnnounceResponse>> + Send;

    /// Announces us on the DHT and searches it once. Sends the peers as it finds them,
    /// each as an [`Event::PeerFound`], and waits while there is no room for them.
    /// Returns at the end of the search. The caller may drop this too.
    fn search_dht(&self, events: &mpsc::Sender<Event>) -> impl Future<Output = Result<()>> + Send;
}

/// The torrent's trackers, and the DHT.
pub struct Sources {
    pub trackers: Trackers,
    pub node: dht::Node,
}

impl Discovery for Sources {
    async fn announce(&self, announce: Announce) -> Result<AnnounceResponse> {
        self.trackers.announce(announce).await
    }

    async fn search_dht(&self, events: &mpsc::Sender<Event>) -> Result<()> {
        self.node.search(events).await
    }
}
