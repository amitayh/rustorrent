use std::path::PathBuf;
use std::time::Duration;

use crate::core::PeerId;
use crate::discovery::config::{DhtConfig, TrackerConfig};
use crate::session::config::SessionConfig;
use crate::storage::config::StorageConfig;
use crate::swarm::config::SwarmConfig;

/// How a client behaves. [`Self::new`] has defaults for everything but the folder.
#[derive(Debug, Clone)]
pub struct Config {
    /// The folder that the torrent's files are in, or will be
    pub folder: PathBuf,
    /// Where we listen for peers. 0 picks a port that is free.
    pub port: u16,
    /// What we call ourselves to peers and to the tracker.
    ///
    /// Two clients of the same torrent need different ids, or they refuse each other:
    /// each takes the other for itself. A clone of a `Config` has the same id, so give it
    /// a new one with [`PeerId::random`].
    pub peer_id: PeerId,
    /// How often the stats are published. The times in `swarm` are only as exact
    /// as this. With 0, [`Client::start`](crate::Client::start) returns an error.
    /// `Duration::MAX` means never, and then we don't serve any peer, and may not dial
    /// anyone again.
    pub tick_interval: Duration,
    pub tracker: TrackerConfig,
    pub dht: DhtConfig,
    pub connections: ConnectionConfig,
    pub storage: StorageConfig,
    pub swarm: SwarmConfig,
    pub session: SessionConfig,
}

impl Config {
    pub fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            port: 6881,
            peer_id: PeerId::random(),
            tick_interval: Duration::from_secs(1),
            tracker: TrackerConfig::default(),
            dht: DhtConfig::default(),
            connections: ConnectionConfig::default(),
            storage: StorageConfig::default(),
            swarm: SwarmConfig::default(),
            session: SessionConfig::default(),
        }
    }
}

/// How to get connected to peers, whoever dials. `Duration::MAX` means never.
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// The time to connect to a peer and shake hands, both together
    pub connect_timeout: Duration,
    /// The wait after an error while accepting. With 0,
    /// [`Client::start`](crate::Client::start) returns an error.
    pub accept_retry: Duration,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(10),
            // Most errors, such as too many open files, would only come back at once
            accept_retry: Duration::from_secs(1),
        }
    }
}
