use std::num::{NonZeroU32, NonZeroUsize};
use std::time::Duration;

use crate::geometry::Geometry;
use crate::swarm::order::PieceOrder;

/// What to ask of all the peers together, and whom to serve.
#[derive(Debug, Clone)]
pub struct SwarmConfig {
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

impl SwarmConfig {
    /// `max_storing_bytes` as a number of pieces.
    pub(crate) fn max_storing(&self, geometry: &Geometry) -> NonZeroUsize {
        let first = geometry.piece(0).expect("a torrent has a piece");
        // The first piece has the full length, unless it is the only one
        let pieces = self.max_storing_bytes / geometry.piece_size(first);
        NonZeroUsize::new(pieces).unwrap_or(NonZeroUsize::MIN)
    }
}
