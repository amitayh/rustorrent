use std::{collections::HashSet, net::SocketAddr};

use crate::message::Block;
use crate::picker::active_pieces::ActivePieces;
use crate::picker::strategy::PickStrategy;

/// The strategy for the end of a download, once every block we still need is
/// requested. A few slow peers could hold up those last blocks, so blocks in
/// flight are requested from other peers too. The first copy to arrive wins
/// and the other requests are cancelled.
///
/// Every piece we still need is being downloaded, so there is no piece to
/// choose and nothing to rank by rarity: a piece that fails verification is
/// started again at once. Blocks no peer is asked for still come first.
#[derive(Debug)]
pub struct EndGame {
    /// The most peers one block is requested from at once
    max_requesters: usize,
}

impl EndGame {
    pub fn new(max_requesters: usize) -> Self {
        Self { max_requesters }
    }
}

impl PickStrategy for EndGame {
    fn peer_has_piece(&mut self, _piece: usize, _addr: SocketAddr) -> bool {
        // Every piece we still need is active, and the picker handles those
        false
    }

    fn peer_lost_piece(&mut self, piece: usize, _addr: &SocketAddr) {
        unreachable!("in end game, piece {piece} we still need must be active");
    }

    fn piece_failed(
        &mut self,
        active: &mut ActivePieces,
        piece: usize,
        peers_with_piece: HashSet<SocketAddr>,
    ) {
        active.start(piece, peers_with_piece);
    }

    fn pick(
        &mut self,
        active: &mut ActivePieces,
        addr: &SocketAddr,
        n: usize,
        picked: &mut Vec<Block>,
    ) {
        let left = n - active.take_pending(addr, n, picked);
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
