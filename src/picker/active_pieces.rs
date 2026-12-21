use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
};

use smallvec::SmallVec;

use crate::message::Block;
use crate::picker::available_pieces::AvailablePiece;
use crate::picker::block_iter::BlockIter;

/// The peers a block is requested from: one, or a few in end game.
pub type Requesters = SmallVec<[SocketAddr; 2]>;

/// Tracks pieces that are currently being downloaded.
///
/// This struct maintains a mapping of piece indices to their active download state (`ActivePiece`).
/// An active piece is one that has been selected for download and has blocks assigned to peers.
///
/// The active pieces are tracked separately from available pieces to manage the state of ongoing
/// downloads, including block assignments, peer availability, and download progress.
pub struct ActivePieces(HashMap<usize, ActivePiece>);

impl ActivePieces {
    pub fn new() -> Self {
        Self(HashMap::new())
    }

    pub fn insert(&mut self, index: usize, piece: ActivePiece) {
        self.0.insert(index, piece);
    }

    pub fn get_mut(&mut self, piece: usize) -> &mut ActivePiece {
        self.0.get_mut(&piece).expect("invalid piece")
    }

    pub fn peer_has_piece(&mut self, piece: usize, addr: SocketAddr) {
        self.get_mut(piece).peers_with_piece.insert(addr);
    }

    pub fn peer_disconnected(&mut self, index: usize, addr: &SocketAddr) {
        let piece = self.get_mut(index);
        assert!(
            piece.peers_with_piece.remove(addr),
            "peer should have piece"
        );
    }

    pub fn contains(&self, piece: usize) -> bool {
        self.0.contains_key(&piece)
    }

    /// Stop tracking a piece. All of its blocks must have arrived.
    pub fn remove(&mut self, piece: usize) -> ActivePiece {
        let piece = self.0.remove(&piece).expect("invalid piece");
        assert!(piece.in_flight.is_empty(), "piece has blocks in flight");
        piece
    }

    pub fn take_pending(&mut self, addr: &SocketAddr, n: usize, blocks: &mut Vec<Block>) -> usize {
        let mut assigned = 0;
        for piece in self.peer_pieces(addr) {
            assigned += piece.take_pending(n - assigned, blocks);
            if assigned == n {
                break;
            }
        }
        assigned
    }

    /// The pieces being downloaded that `addr` has.
    pub fn pieces_of(&self, addr: &SocketAddr) -> impl Iterator<Item = &ActivePiece> {
        self.0
            .values()
            .filter(|piece| piece.peers_with_piece.contains(addr))
    }

    /// Whether every block of every piece being downloaded has been requested.
    pub fn all_requested(&self) -> bool {
        self.0.values().all(|piece| !piece.has_pending())
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    fn peer_pieces(&mut self, addr: &SocketAddr) -> impl Iterator<Item = &mut ActivePiece> {
        self.0
            .values_mut()
            .filter(|piece| piece.peers_with_piece.contains(addr))
    }

    #[cfg(test)]
    pub fn iter(&self) -> impl Iterator<Item = &ActivePiece> {
        self.0.values()
    }
}

#[derive(Debug)]
pub struct ActivePiece {
    pub index: usize,
    pub peers_with_piece: HashSet<SocketAddr>,
    /// Blocks never handed out
    unassigned_blocks: BlockIter,
    /// Blocks handed out and then let go by every peer they were requested from.
    /// They are handed out again before any unassigned block.
    released_blocks: Vec<Block>,
    /// Blocks requested and not yet downloaded, with the peers they were requested from
    in_flight: HashMap<Block, Requesters>,
}

impl ActivePiece {
    pub fn new(piece: AvailablePiece, blocks: BlockIter) -> Self {
        Self {
            index: piece.index,
            unassigned_blocks: blocks,
            released_blocks: Vec::new(),
            in_flight: HashMap::new(),
            peers_with_piece: piece.peers_with_piece,
        }
    }

    pub fn peers(&self) -> impl Iterator<Item = &SocketAddr> {
        self.peers_with_piece.iter()
    }

    /// The blocks in flight, and the peers each is requested from.
    pub fn in_flight(&self) -> impl Iterator<Item = (&Block, &Requesters)> {
        self.in_flight.iter()
    }

    /// `block` was requested from `addr`.
    pub fn add_requester(&mut self, block: Block, addr: SocketAddr) {
        assert_eq!(block.piece, self.index, "piece mismatch");
        let requesters = self.in_flight.entry(block).or_default();
        assert!(
            !requesters.contains(&addr),
            "block already requested from peer"
        );
        requesters.push(addr);
    }

    /// `addr` will not deliver `block` after all. Once no peer is left to
    /// deliver it, the block is released, to be handed out again.
    pub fn remove_requester(&mut self, block: Block, addr: &SocketAddr) {
        let requesters = self.in_flight.get_mut(&block).expect("block not in flight");
        let position = requesters
            .iter()
            .position(|requester| requester == addr)
            .expect("block should be requested from peer");
        requesters.swap_remove(position);
        if requesters.is_empty() {
            self.in_flight.remove(&block);
            self.released_blocks.push(block);
        }
    }

    /// `block` arrived, so it is no longer in flight. Returns every peer it was
    /// requested from.
    pub fn block_arrived(&mut self, block: &Block) -> Requesters {
        self.in_flight.remove(block).expect("block not in flight")
    }

    /// Whether some block is not requested from any peer.
    pub fn has_pending(&self) -> bool {
        !self.released_blocks.is_empty() || self.unassigned_blocks.len() > 0
    }

    pub fn take_pending(&mut self, n: usize, dest: &mut Vec<Block>) -> usize {
        let mut assigned = 0;

        // Use released blocks first
        let released_n = n.min(self.released_blocks.len());
        dest.extend(self.released_blocks.drain(0..released_n));
        assigned += released_n;

        // Assign remaining from unassigned blocks
        while assigned < n {
            if let Some(block) = self.unassigned_blocks.next() {
                dest.push(block);
                assigned += 1;
            } else {
                break;
            }
        }

        assigned
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_pieces_to_assign_from() {
        let mut pieces = ActivePieces::new();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        let assigned = pieces.take_pending(&addr, 1, &mut blocks);

        assert_eq!(assigned, 0);
        assert!(blocks.is_empty());
    }

    #[test]
    fn assign_one_piece() {
        let mut pieces = ActivePieces::new();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        let piece = AvailablePiece::new(0, addr);
        let piece_blocks = BlockIter::new(0, 8, 8);
        pieces.insert(0, ActivePiece::new(piece, piece_blocks));

        let assigned = pieces.take_pending(&addr, 1, &mut blocks);

        assert_eq!(assigned, 1);
        assert_eq!(blocks, vec![Block::new(0, 0, 8)]);
    }

    #[test]
    fn assign_multiple_pieces() {
        let mut pieces = ActivePieces::new();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        let piece = AvailablePiece::new(0, addr);
        let piece_blocks = BlockIter::new(0, 16, 8);
        pieces.insert(0, ActivePiece::new(piece, piece_blocks));

        let assigned = pieces.take_pending(&addr, 2, &mut blocks);

        assert_eq!(assigned, 2);
        assert_eq!(blocks, vec![Block::new(0, 0, 8), Block::new(0, 8, 8)]);
    }

    #[test]
    fn assign_less_blocks_than_requested() {
        let mut pieces = ActivePieces::new();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        let piece = AvailablePiece::new(0, addr);
        let piece_blocks = BlockIter::new(0, 16, 8);
        pieces.insert(0, ActivePiece::new(piece, piece_blocks));

        let assigned = pieces.take_pending(&addr, 3, &mut blocks);

        assert_eq!(assigned, 2);
        assert_eq!(blocks, vec![Block::new(0, 0, 8), Block::new(0, 8, 8)]);
    }

    #[test]
    fn assign_blocks_from_multiple_pieces_if_needed() {
        let mut pieces = ActivePieces::new();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        let piece0 = AvailablePiece::new(0, addr);
        let piece0_blocks = BlockIter::new(0, 16, 8);
        pieces.insert(0, ActivePiece::new(piece0, piece0_blocks));

        let piece1 = AvailablePiece::new(1, addr);
        let piece1_blocks = BlockIter::new(1, 16, 8);
        pieces.insert(1, ActivePiece::new(piece1, piece1_blocks));

        let assigned = pieces.take_pending(&addr, 3, &mut blocks);

        assert_eq!(assigned, 3);
    }

    #[test]
    fn assign_released_blocks_first() {
        let addr = "127.0.0.1:6881".parse().unwrap();

        let available_piece = AvailablePiece::new(0, addr);
        let piece_blocks = BlockIter::new(0, 16, 8);
        let mut piece = ActivePiece::new(available_piece, piece_blocks);

        let mut blocks = Vec::new();
        assert_eq!(piece.take_pending(1, &mut blocks), 1);
        assert_eq!(blocks, vec![Block::new(0, 0, 8)]);

        piece.add_requester(Block::new(0, 0, 8), addr);
        piece.remove_requester(Block::new(0, 0, 8), &addr);

        let mut blocks = Vec::new();
        assert_eq!(piece.take_pending(1, &mut blocks), 1);
        assert_eq!(blocks, vec![Block::new(0, 0, 8)]);

        let mut blocks = Vec::new();
        assert_eq!(piece.take_pending(1, &mut blocks), 1);
        assert_eq!(blocks, vec![Block::new(0, 8, 8)]);
    }

    #[test]
    fn block_is_released_only_once_its_last_requester_lets_go() {
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let block = Block::new(0, 0, 8);
        let mut piece = ActivePiece::new(AvailablePiece::new(0, addr1), BlockIter::new(0, 8, 8));
        assert_eq!(piece.take_pending(1, &mut Vec::new()), 1);
        piece.add_requester(block, addr1);
        piece.add_requester(block, addr2);

        piece.remove_requester(block, &addr1);
        assert_eq!(piece.take_pending(1, &mut Vec::new()), 0);

        piece.remove_requester(block, &addr2);
        let mut blocks = Vec::new();
        assert_eq!(piece.take_pending(1, &mut blocks), 1);
        assert_eq!(blocks, vec![block]);
    }

    #[test]
    fn arrived_block_returns_every_requester() {
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let block = Block::new(0, 0, 8);
        let mut piece = ActivePiece::new(AvailablePiece::new(0, addr1), BlockIter::new(0, 8, 8));
        piece.add_requester(block, addr1);
        piece.add_requester(block, addr2);

        assert_eq!(piece.block_arrived(&block).as_slice(), &[addr1, addr2]);
        assert_eq!(piece.in_flight().count(), 0);
    }

    #[test]
    fn ignore_pieces_peer_does_not_have() {
        let mut pieces = ActivePieces::new();
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let mut blocks = Vec::new();

        let piece = AvailablePiece::new(0, addr1);
        let piece_blocks = BlockIter::new(0, 16, 8);
        pieces.insert(0, ActivePiece::new(piece, piece_blocks));

        let assigned = pieces.take_pending(&addr2, 1, &mut blocks);

        assert_eq!(assigned, 0);
        assert!(blocks.is_empty());
    }
}
