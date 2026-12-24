use std::{num::NonZero, path::PathBuf, thread::available_parallelism, time::Duration};

use size::Size;

use crate::core::PeerId;

/// Configuration settings for the peer
#[derive(Clone, Debug)]
pub struct Config {
    // Identity and Network Settings
    /// Unique identifier for this peer in the swarm
    pub client_id: PeerId,
    /// Folder the torrent's files are saved in
    pub download_path: PathBuf,
    /// Port number to listen for incoming connections
    pub port: u16,

    // Piece Picker Settings
    /// Maximum number of concurrent block requests per peer
    pub max_concurrent_requests_per_peer: usize,
    /// Size of data blocks for piece transfers
    pub block_size: Size,
    /// In end game, the most peers one block is requested from at once
    pub end_game_max_requesters: usize,

    // Upload Settings
    /// The most block requests one peer may have open with us. Requests past
    /// it are ignored until some close.
    pub max_requests_from_peer: usize,

    // Storage Settings
    /// The most pieces hashed and written to disk at once. Must be at least 1
    pub max_concurrent_piece_writes: usize,

    // Choker Settings
    /// Interval between choking algorithm runs
    pub choking_interval: Duration,
    /// Number of choking cycles between optimistic unchoking attempts
    pub optimistic_choking_cycle: usize,

    // Watchdog Settings
    /// Interval between watchdog checks for idle peers and stalled blocks
    pub watchdog_interval: Duration,
    /// Time after which an idle peer is disconnected
    pub idle_peer_timeout: Duration,
    /// Time after which a block request is considered abandoned
    pub block_timeout: Duration,

    // Event System Settings
    /// Interval between keep-alive messages
    pub keep_alive_interval: Duration,
    /// Interval between statistics updates
    pub update_stats_interval: Duration,
    /// Window over which the reported download/upload rates are averaged
    pub display_rate_window: Duration,
    /// Window over which peer download rates are averaged for choking decisions
    pub choking_rate_window: Duration,
    /// Size of the event queue buffer
    pub events_buffer: usize,
    /// Size of the channel buffer for peer communication
    pub channel_buffer: usize,

    // Connection Settings
    /// Timeout for establishing new connections
    pub connect_timeout: Duration,
}

#[cfg(test)]
impl Config {
    pub fn with_keep_alive_interval(mut self, interval: Duration) -> Self {
        self.keep_alive_interval = interval;
        self
    }

    pub fn with_unchoking_interval(mut self, interval: Duration) -> Self {
        self.choking_interval = interval;
        self
    }

    pub fn with_optimistic_unchoking_cycle(mut self, n: usize) -> Self {
        self.optimistic_choking_cycle = n;
        self
    }

    pub fn with_block_size(mut self, size: Size) -> Self {
        self.block_size = size;
        self
    }

    pub fn with_max_concurrent_requests_per_peer(mut self, n: usize) -> Self {
        self.max_concurrent_requests_per_peer = n;
        self
    }

    pub fn with_end_game_max_requesters(mut self, n: usize) -> Self {
        self.end_game_max_requesters = n;
        self
    }
}

impl Config {
    pub fn new(download_path: PathBuf) -> Self {
        let keep_alive_interval = Duration::from_secs(120);
        Self {
            client_id: PeerId::random(),
            port: 6881,
            download_path,
            watchdog_interval: Duration::from_secs(5),
            keep_alive_interval,
            choking_interval: Duration::from_secs(10),
            update_stats_interval: Duration::from_secs(1),
            display_rate_window: Duration::from_secs(5),
            choking_rate_window: Duration::from_secs(20),
            optimistic_choking_cycle: 3,
            block_size: Size::from_kibibytes(16),
            connect_timeout: Duration::from_secs(10),
            idle_peer_timeout: keep_alive_interval * 2,
            block_timeout: Duration::from_secs(30),
            events_buffer: 128,
            // Must exceed max_concurrent_requests_per_peer: an unchoke sends a full batch of
            // requests at once, and a peer whose outgoing queue is full gets disconnected.
            channel_buffer: 128,
            // 64 x 16 KiB = 1 MiB in flight per peer (~10 MB/s at 100 ms RTT)
            max_concurrent_requests_per_peer: 64,
            // One extra copy of each last block: enough to route around a
            // slow peer, at most one wasted block of download per block left
            end_game_max_requesters: 2,
            // What most clients allow (their advertised `reqq`)
            max_requests_from_peer: 250,
            // Hashing is CPU-bound, so more than one piece per core gains nothing
            max_concurrent_piece_writes: available_parallelism().map_or(1, NonZero::get),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_queue_fits_a_full_batch_of_requests() {
        let config = Config::new("/tmp".into());
        assert!(config.channel_buffer > config.max_concurrent_requests_per_peer);
    }
}
