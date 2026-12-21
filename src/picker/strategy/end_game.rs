use std::{collections::HashSet, net::SocketAddr};

use crate::message::Block;
use crate::picker::active_pieces::ActivePieces;
use crate::picker::strategy::{PickStrategy, RarestFirst};

/// The strategy for the end of a download, once every block we still need is
/// requested. A few slow peers could hold up those last blocks, so blocks in
/// flight are requested from other peers too. The first copy to arrive wins
/// and the other requests are cancelled.
///
/// Blocks no peer is asked for still come first, from the `RarestFirst` it
/// took over: a piece that fails verification needs them again.
#[derive(Debug)]
pub struct EndGame {
    /// The pieces not started yet, and the blocks no peer is asked for
    rarest_first: RarestFirst,

    /// The most peers one block is requested from at once
    max_requesters: usize,
}

impl EndGame {
    pub fn new(rarest_first: RarestFirst, max_requesters: usize) -> Self {
        Self {
            rarest_first,
            max_requesters,
        }
    }

    #[cfg(test)]
    pub fn is_available(&self, piece: usize) -> bool {
        self.rarest_first.is_available(piece)
    }
}

impl PickStrategy for EndGame {
    fn peer_has_piece(&mut self, piece: usize, addr: SocketAddr) -> bool {
        self.rarest_first.peer_has_piece(piece, addr)
    }

    fn peer_lost_piece(&mut self, piece: usize, addr: &SocketAddr) {
        self.rarest_first.peer_lost_piece(piece, addr);
    }

    fn piece_failed(&mut self, piece: usize, peers_with_piece: HashSet<SocketAddr>) {
        self.rarest_first.piece_failed(piece, peers_with_piece);
    }

    fn pick(
        &mut self,
        active: &mut ActivePieces,
        addr: &SocketAddr,
        n: usize,
        picked: &mut Vec<Block>,
    ) {
        let before = picked.len();
        self.rarest_first.pick(active, addr, n, picked);
        let left = n - (picked.len() - before);
        if left == 0 {
            return;
        }

        // Blocks just picked are not in flight yet, so none of them is a candidate
        let mut candidates: Vec<(usize, Block)> = active
            .pieces_of(addr)
            .flat_map(|piece| piece.in_flight())
            .filter(|(_, requesters)| {
                requesters.len() < self.max_requesters && !requesters.contains(addr)
            })
            .map(|(block, requesters)| (requesters.len(), *block))
            .collect();
        // Fewest requesters first, then in block order
        candidates
            .sort_unstable_by_key(|(requesters, block)| (*requesters, block.piece, block.offset));
        picked.extend(candidates.into_iter().take(left).map(|(_, block)| block));
    }
}
