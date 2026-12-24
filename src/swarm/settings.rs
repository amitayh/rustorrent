use std::num::NonZeroUsize;

use crate::geometry::Geometry;
use crate::swarm::order::PieceOrder;

#[derive(Debug, Clone)]
pub struct SwarmSettings {
    /// The most blocks one peer is asked for at a time
    pub requests_per_peer: NonZeroUsize,
    /// In end game, the most peers that are asked for the same block
    pub end_game_requesters: NonZeroUsize,
    /// Which pieces to download first
    pub piece_order: PieceOrder,
    /// No piece is started while pieces of this many bytes wait for the disk.
    /// One piece may always wait, however large it is.
    pub max_storing_bytes: usize,
}

impl Default for SwarmSettings {
    fn default() -> Self {
        Self {
            // 64 x 16 KiB = 1 MiB in flight, or about 10 MB/s from a peer 100 ms away
            requests_per_peer: const { NonZeroUsize::new(64).unwrap() },
            // Enough to get around a slow peer, and each of the last blocks is
            // downloaded in vain at most once
            end_game_requesters: const { NonZeroUsize::new(2).unwrap() },
            piece_order: PieceOrder::RarestFirst,
            max_storing_bytes: 64 * 1024 * 1024,
        }
    }
}

impl SwarmSettings {
    /// `max_storing_bytes` as a number of pieces.
    pub fn max_storing(&self, geometry: &Geometry) -> NonZeroUsize {
        let first = geometry.piece(0).expect("a torrent has a piece");
        // The first piece has the full length, unless it is the only one
        let pieces = self.max_storing_bytes / geometry.piece_size(first);
        NonZeroUsize::new(pieces).unwrap_or(NonZeroUsize::MIN)
    }
}
