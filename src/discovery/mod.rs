//! Asks the trackers and the DHT for peers, when the swarm says so. All the addresses that
//! they know go into one channel.

pub mod config;
pub mod dht;
mod http;
mod request;
mod response;
pub mod tiers;
pub mod tracker;
mod udp;

use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;

use crate::swarm::event::{AnnounceEvent, Progress, TrackerId};
use tracker::Trackers;

/// Asks others for peers. The addresses that it finds go to the event loop through a
/// channel.
pub trait Discovery: Send + Sync + 'static {
    /// Announces us to one tracker, and returns how long it asks us to wait before the
    /// next time. Limits the time for the answer by itself. But then this waits as long as
    /// there is no room for the addresses, and the caller may drop it.
    fn announce(
        &self,
        tracker: TrackerId,
        event: Option<AnnounceEvent>,
        progress: Progress,
    ) -> impl Future<Output = Result<Duration>> + Send;

    /// Announces us on the DHT and searches it once. Returns at the end of the search. The
    /// caller may drop this too.
    fn search_dht(&self) -> impl Future<Output = Result<()>> + Send;
}

/// The torrent's trackers, and the DHT.
pub struct Sources {
    pub trackers: Arc<Trackers>,
    pub node: dht::Node,
}

impl Discovery for Sources {
    async fn announce(
        &self,
        tracker: TrackerId,
        event: Option<AnnounceEvent>,
        progress: Progress,
    ) -> Result<Duration> {
        self.trackers.announce(tracker, event, progress).await
    }

    async fn search_dht(&self) -> Result<()> {
        self.node.search().await
    }
}
