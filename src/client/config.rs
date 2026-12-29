use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Duration;

use crate::core::{PeerId, TransferRate};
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
    /// What we call ourselves to peers and to trackers.
    ///
    /// Two clients of the same torrent need different ids, or they refuse each other:
    /// each takes the other for itself. A clone of a `Config` has the same id, so give it
    /// a new one with [`PeerId::random`].
    pub peer_id: PeerId,
    /// How often the stats are published. The times in `swarm` are only as exact
    /// as this. With 0, [`Client::start`](crate::Client::start) returns an error.
    /// `Duration::MAX` means never, and then we don't serve any peer, may not dial anyone
    /// again, and may never finish a download that has a limit in `rates`.
    pub tick_interval: Duration,
    pub tracker: TrackerConfig,
    pub dht: DhtConfig,
    pub connections: ConnectionConfig,
    pub rates: RateConfig,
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
            rates: RateConfig::default(),
            storage: StorageConfig::default(),
            swarm: SwarmConfig::default(),
            session: SessionConfig::default(),
        }
    }
}

/// How to get connected to peers, whoever dials. `Duration::MAX` means never, and
/// `NonZeroUsize::MAX` means no limit.
#[derive(Debug, Clone)]
pub struct ConnectionConfig {
    /// The most connections at once. Those that are not ready yet count too, whoever
    /// dials. With this many, a peer that dials us is refused, and our own dials wait.
    /// They get the next free places, so only a number above
    /// [`max_peers`](crate::SwarmConfig::max_peers) keeps room for peers that dial us.
    pub max_connections: NonZeroUsize,
    /// The time to connect to a peer and shake hands, both together
    pub connect_timeout: Duration,
    /// The wait after an error while accepting. With 0,
    /// [`Client::start`](crate::Client::start) returns an error.
    pub accept_retry: Duration,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            // Leaves room above `max_peers` for peers that dial us, and stays below the
            // 256 files that macOS lets a program open by default
            max_connections: const { NonZeroUsize::new(150).unwrap() },
            connect_timeout: Duration::from_secs(10),
            // Most errors, such as too many open files, would only come back at once
            accept_retry: Duration::from_secs(1),
        }
    }
}

/// How fast block data may go. Nothing else counts, as in [`Stats`](crate::Stats).
#[derive(Debug, Clone, Default)]
pub struct RateConfig {
    /// For all peers together
    pub total: Rates,
    /// For each peer by itself
    pub per_peer: Rates,
}

/// The limits for each direction. `None` means no limit. With a rate below 1 byte per
/// second, [`Client::start`](crate::Client::start) returns an error.
///
/// They hold on average. After a pause, a second's worth goes at once, and up to a block
/// more.
#[derive(Debug, Clone, Default)]
pub struct Rates {
    /// How fast peers send us blocks. We ask for no more than that.
    ///
    /// With a [`tick_interval`](crate::Config::tick_interval) of more than a second,
    /// downloads can be slower than this.
    pub download: Option<TransferRate>,
    /// How fast we send blocks.
    ///
    /// With less than about 10 KB/s for all peers together, a block can take so long that
    /// peers stop waiting for it.
    pub upload: Option<TransferRate>,
}
