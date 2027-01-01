use std::path::PathBuf;
use std::time::Duration;

use crate::core::PeerId;
use crate::discovery::config::TrackerConfig;
use crate::storage::config::StorageConfig;
use crate::swarm::config::SwarmConfig;

/// How a client behaves. [`Self::new`] has defaults for everything but the folder.
#[derive(Debug, Clone)]
pub struct Config {
    /// The folder that the torrent's files are in, or will be
    pub folder: PathBuf,
    /// Where we listen for peers. 0 picks a port that is free.
    pub port: u16,
    /// What we call ourselves to peers and to trackers.
    ///
    /// Two clients of the same torrent need different ids, or they refuse each other:
    /// each takes the other for itself. A clone of a `Config` has the same id, so give it
    /// a new one with [`PeerId::random`].
    pub peer_id: PeerId,
    pub tracker: TrackerConfig,
    pub network: NetworkConfig,
    pub storage: StorageConfig,
    pub swarm: SwarmConfig,
}

impl Config {
    pub fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            port: 6881,
            peer_id: PeerId::random(),
            tracker: TrackerConfig::default(),
            network: NetworkConfig::default(),
            storage: StorageConfig::default(),
            swarm: SwarmConfig::default(),
        }
    }
}

/// How to use the network.
#[derive(Debug, Clone)]
pub struct NetworkConfig {
    /// The wait after an error while accepting a connection. With 0,
    /// [`Client::start`](crate::Client::start) returns an error.
    pub accept_retry: Duration,
    /// The most bytes that one read takes from a connection, unless a message is longer.
    /// Every session allocates this much when it starts, so `usize::MAX` doesn't work.
    pub read_buffer_size: usize,
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            // Most errors, such as too many open files, would only come back at once
            accept_retry: Duration::from_secs(1),
            // Several blocks, so that one read takes many at once, rather than a block
            // in several reads
            read_buffer_size: 256 * 1024,
        }
    }
}
