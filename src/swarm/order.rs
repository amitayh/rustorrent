use crate::geometry::PieceIndex;

/// Which piece to work on next.
///
/// An order only ranks pieces. `PieceStates` decides which ones are candidates,
/// so an order can pick badly, but can't request a block twice or lose one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceOrder {
    /// The pieces that the fewest peers have, so that they spread
    RarestFirst,
    /// From the start of the torrent to its end
    InOrder,
}

/// A piece's place in a [`PieceOrder`]. The lowest goes first, and the lowest
/// index of those that are otherwise equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Rank(u32, PieceIndex);

impl PieceOrder {
    pub(crate) fn rank(self, piece: PieceIndex, peers_with_it: u32) -> Rank {
        match self {
            Self::RarestFirst => Rank(peers_with_it, piece),
            Self::InOrder => Rank(0, piece),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::tests::geometry;

    /// The indices of three pieces, the first to go first. `peers_with` has the
    /// number of peers for each.
    fn sorted(order: PieceOrder, peers_with: [u32; 3]) -> Vec<usize> {
        let mut pieces: Vec<_> = geometry(1, 3, &[3]).pieces().zip(peers_with).collect();
        // So that a tie isn't left in index order by chance
        pieces.reverse();
        pieces.sort_by_key(|(piece, peers_with_it)| order.rank(*piece, *peers_with_it));
        pieces.iter().map(|(piece, _)| (*piece).into()).collect()
    }

    #[test]
    fn rarest_first_goes_by_peers_and_then_by_index() {
        assert_eq!(sorted(PieceOrder::RarestFirst, [3, 2, 1]), [2, 1, 0]);
        assert_eq!(sorted(PieceOrder::RarestFirst, [2, 1, 1]), [1, 2, 0]);
    }

    #[test]
    fn in_order_goes_by_index_only() {
        assert_eq!(sorted(PieceOrder::InOrder, [3, 2, 1]), [0, 1, 2]);
        assert_eq!(sorted(PieceOrder::InOrder, [1, 1, 1]), [0, 1, 2]);
    }
}
