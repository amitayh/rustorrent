//! The settings of a client.

use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::thread::available_parallelism;
use std::time::Duration;

use crate::core::PeerId;
use crate::session::settings::SessionSettings;
use crate::swarm::settings::SwarmSettings;

/// How a client behaves. [`Self::new`] has defaults for everything but the folder.
#[derive(Debug, Clone)]
pub struct Config {
    /// The folder that the torrent's files are in, or will be
    pub folder: PathBuf,
    /// Where we listen for peers. 0 picks a port that is free.
    pub port: u16,
    /// What we call ourselves to peers and to the tracker
    pub peer_id: PeerId,
    /// How often the stats are published. The times in `swarm` are only as exact
    /// as this. With 0, [`Client::start`](crate::Client::start) returns an error.
    pub tick_interval: Duration,
    /// The time to connect to a peer and shake hands, both together
    pub connect_timeout: Duration,
    /// The most pieces that are verified and written to disk at the same time
    pub max_concurrent_stores: NonZeroUsize,
    pub swarm: SwarmSettings,
    pub session: SessionSettings,
}

impl Config {
    pub fn new(folder: PathBuf) -> Self {
        Self {
            folder,
            port: 6881,
            peer_id: PeerId::random(),
            tick_interval: Duration::from_secs(1),
            connect_timeout: Duration::from_secs(10),
            // Hashing keeps a core busy, so more at a time gains nothing
            max_concurrent_stores: available_parallelism().unwrap_or(NonZeroUsize::MIN),
            swarm: SwarmSettings::default(),
            session: SessionSettings::default(),
        }
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = port;
        self
    }

    pub fn with_tick_interval(mut self, interval: Duration) -> Self {
        self.tick_interval = interval;
        self
    }

    pub fn with_max_concurrent_stores(mut self, stores: NonZeroUsize) -> Self {
        self.max_concurrent_stores = stores;
        self
    }

    pub fn with_swarm(mut self, settings: SwarmSettings) -> Self {
        self.swarm = settings;
        self
    }
}
