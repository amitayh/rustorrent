use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use crate::geometry::Geometry;
use crate::swarm::order::PieceOrder;

/// When to look for peers, whom to connect to, what to ask of all the peers together, and
/// whom to serve.
#[derive(Debug, Clone)]
pub struct SwarmConfig {
    pub announcing: AnnounceConfig,
    pub searching: SearchConfig,
    /// Nobody is dialed while this many peers are connected or being dialed. Peers that
    /// dial us count too, but are refused only when there are
    /// [`max_connections`](crate::ConnectionConfig::max_connections).
    pub max_peers: NonZeroUsize,
    /// The wait before an address is dialed again, after its peer was lost or could not
    /// be reached. It doubles with every failure after the first in a row. A
    /// connection that is lost sooner than this is a failure too.
    ///
    /// With 0, [`Client::start`](crate::Client::start) returns an error. `Duration::MAX`
    /// means never, and then the address is forgotten at once.
    pub first_redial: Duration,
    /// After this many failures in a row, an address is forgotten until it is found again
    pub max_failed_dials: NonZeroU32,
    /// The most addresses to remember, also those of peers that are connected. While
    /// there are this many, new ones are ignored.
    pub max_addresses: NonZeroUsize,
    /// The most blocks one peer is asked for at a time. A request takes 17 bytes, and
    /// the session ends when more than
    /// [`max_unsent_bytes`](crate::SessionConfig::max_unsent_bytes) wait to be sent.
    /// So keep this well below tens of thousands, or raise that too.
    pub requests_per_peer: NonZeroUsize,
    /// In end game, the most peers that are asked for the same block
    pub end_game_requesters: NonZeroUsize,
    /// Which pieces to download first
    pub piece_order: PieceOrder,
    /// No piece is started while pieces of this many bytes wait for the disk.
    /// One piece may always wait, however large it is.
    pub max_storing_bytes: usize,
    /// A peer that delivers nothing for this long, while it was asked for blocks,
    /// has stalled
    pub stall_timeout: Duration,
    /// The time from one choking round to the next
    pub choking_interval: Duration,
    /// How many peers we serve because they are the fastest. One more is served
    /// at random.
    pub upload_slots: NonZeroUsize,
    /// How many choking rounds the peer that is served at random keeps its slot
    pub rounds_per_rotation: NonZeroU32,
    /// The rates in the stats, and those that say which peers are the fastest, are
    /// averages over this long. With 0, they are all 0.
    ///
    /// Every tick in this time takes a little memory for each peer. With
    /// `Duration::MAX` the rates are averages over the whole connection, and that
    /// memory never stops growing.
    pub rate_window: Duration,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            announcing: AnnounceConfig::default(),
            searching: SearchConfig::default(),
            // Well below the 256 files that macOS lets a program open by default
            max_peers: const { NonZeroUsize::new(100).unwrap() },
            first_redial: Duration::from_mins(1),
            max_failed_dials: const { NonZeroU32::new(5).unwrap() },
            max_addresses: const { NonZeroUsize::new(1000).unwrap() },
            // 64 x 16 KiB = 1 MiB in flight, or about 10 MB/s from a peer 100 ms away
            requests_per_peer: const { NonZeroUsize::new(64).unwrap() },
            // Enough to get around a slow peer, and each of the last blocks is
            // downloaded in vain at most once
            end_game_requesters: const { NonZeroUsize::new(2).unwrap() },
            piece_order: PieceOrder::RarestFirst,
            max_storing_bytes: 64 * 1024 * 1024,
            stall_timeout: Duration::from_secs(30),
            choking_interval: Duration::from_secs(10),
            upload_slots: const { NonZeroUsize::new(3).unwrap() },
            rounds_per_rotation: const { NonZeroU32::new(3).unwrap() },
            // Follows a peer's speed, but not every pause
            rate_window: Duration::from_secs(10),
        }
    }
}

/// When to announce to a tracker. `Duration::MAX` means never.
#[derive(Debug, Clone)]
pub struct AnnounceConfig {
    /// The first wait after all trackers of a tier have failed, or all trackers of a
    /// private torrent. As long as there is another one to try, there is no wait. No
    /// other wait is shorter than this, whatever the tracker asks for and the limits
    /// below say. With 0, [`Client::start`](crate::Client::start) returns an error.
    pub first_retry: Duration,
    /// The wait doubles each time that all of them fail again, up to this
    pub max_retry: Duration,
    /// The longest wait a tracker can ask for
    pub max_interval: Duration,
}

impl Default for AnnounceConfig {
    fn default() -> Self {
        Self {
            first_retry: Duration::from_secs(15),
            max_retry: Duration::from_mins(30),
            max_interval: Duration::from_hours(3),
        }
    }
}

/// When to search the DHT again. `Duration::MAX` means never.
#[derive(Debug, Clone)]
pub struct SearchConfig {
    /// The time from one search to the next, while a peer is connected
    pub interval: Duration,
    /// The first wait while no peer is connected. Each one after it is twice as long,
    /// up to `interval`. A peer that connects starts the waits over, but not while we
    /// seed. No two searches are closer than this, whatever `interval` says. With 0,
    /// [`Client::start`](crate::Client::start) returns an error.
    pub first_retry: Duration,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_mins(15),
            first_retry: Duration::from_mins(1),
        }
    }
}

impl SwarmConfig {
    /// `max_storing_bytes` as a number of pieces.
    pub(crate) fn max_storing(&self, geometry: &Geometry) -> NonZeroUsize {
        let first = geometry.piece(0).expect("a torrent has a piece");
        // The first piece has the full length, unless it is the only one
        let pieces = self.max_storing_bytes / geometry.piece_size(first);
        NonZeroUsize::new(pieces).unwrap_or(NonZeroUsize::MIN)
    }
}
