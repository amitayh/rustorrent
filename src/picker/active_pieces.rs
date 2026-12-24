use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
};

use crate::client::TorrentContext;
use crate::message::WireRange;
use crate::picker::block_iter::BlockIter;

/// The peers a block is requested from: one, or a few in end game.
pub type Requesters = Vec<SocketAddr>;

/// Tracks pieces that are currently being downloaded.
///
/// This struct maintains a mapping of piece indices to their active download state (`ActivePiece`).
/// An active piece is one that has been selected for download and has blocks assigned to peers.
///
/// The active pieces are tracked separately from available pieces to manage the state of ongoing
/// downloads, including block assignments, peer availability, and download progress.
pub struct ActivePieces {
    /// The torrent and the settings, to split pieces into blocks
    context: Arc<TorrentContext>,
    pieces: HashMap<usize, ActivePiece>,
}

impl ActivePieces {
    pub fn new(context: Arc<TorrentContext>) -> Self {
        Self {
            context,
            pieces: HashMap::new(),
        }
    }

    /// Start downloading `index`, which the peers in `peers_with_piece` have.
    pub fn start(
        &mut self,
        index: usize,
        peers_with_piece: HashSet<SocketAddr>,
    ) -> &mut ActivePiece {
        let blocks = BlockIter::for_piece(&self.context, index);
        self.insert(ActivePiece::new(index, peers_with_piece, blocks))
    }

    fn insert(&mut self, piece: ActivePiece) -> &mut ActivePiece {
        let index = piece.index;
        assert!(
            self.pieces.insert(index, piece).is_none(),
            "piece already active"
        );
        self.get_mut(index)
    }

    pub fn get_mut(&mut self, piece: usize) -> &mut ActivePiece {
        self.pieces.get_mut(&piece).expect("invalid piece")
    }

    pub fn peer_has_piece(&mut self, piece: usize, addr: SocketAddr) {
        self.get_mut(piece).peers_with_piece.insert(addr);
    }

    /// `addr` disconnected: no piece being downloaded has it any more. A piece
    /// stays active even with no peers left, so its progress is kept.
    pub fn peer_disconnected(&mut self, addr: &SocketAddr) {
        for piece in self.pieces.values_mut() {
            piece.peers_with_piece.remove(addr);
        }
    }

    pub fn contains(&self, piece: usize) -> bool {
        self.pieces.contains_key(&piece)
    }

    /// Stop tracking a piece. All of its blocks must have arrived.
    pub fn remove(&mut self, piece: usize) -> ActivePiece {
        let piece = self.pieces.remove(&piece).expect("invalid piece");
        assert!(piece.in_flight.is_empty(), "piece has blocks in flight");
        piece
    }

    pub fn take_pending(
        &mut self,
        addr: &SocketAddr,
        n: usize,
        blocks: &mut Vec<WireRange>,
    ) -> usize {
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
        self.pieces
            .values()
            .filter(|piece| piece.peers_with_piece.contains(addr))
    }

    /// Whether every block of every piece being downloaded has been requested.
    pub fn all_requested(&self) -> bool {
        self.pieces.values().all(|piece| !piece.has_pending())
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    fn peer_pieces(&mut self, addr: &SocketAddr) -> impl Iterator<Item = &mut ActivePiece> {
        self.pieces
            .values_mut()
            .filter(|piece| piece.peers_with_piece.contains(addr))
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
    released_blocks: Vec<WireRange>,
    /// Blocks requested and not yet downloaded, with the peers they were requested from
    in_flight: HashMap<WireRange, Requesters>,
}

impl ActivePiece {
    pub fn new(index: usize, peers_with_piece: HashSet<SocketAddr>, blocks: BlockIter) -> Self {
        Self {
            index,
            peers_with_piece,
            unassigned_blocks: blocks,
            released_blocks: Vec::new(),
            in_flight: HashMap::new(),
        }
    }

    pub fn peers(&self) -> impl Iterator<Item = &SocketAddr> {
        self.peers_with_piece.iter()
    }

    /// The blocks in flight, and the peers each is requested from.
    pub fn in_flight(&self) -> impl Iterator<Item = (&WireRange, &Requesters)> {
        self.in_flight.iter()
    }

    /// `block` was requested from `addr`.
    pub fn add_requester(&mut self, block: WireRange, addr: SocketAddr) {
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
    pub fn remove_requester(&mut self, block: WireRange, addr: &SocketAddr) {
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
    pub fn block_arrived(&mut self, block: &WireRange) -> Requesters {
        self.in_flight.remove(block).expect("block not in flight")
    }

    /// Whether some block is not requested from any peer.
    pub fn has_pending(&self) -> bool {
        !self.released_blocks.is_empty() || self.unassigned_blocks.len() > 0
    }

    pub fn take_pending(&mut self, n: usize, dest: &mut Vec<WireRange>) -> usize {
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
    use crate::client::tests::create_context;

    use super::*;

    fn active_pieces() -> ActivePieces {
        ActivePieces::new(Arc::new(create_context()))
    }

    fn piece(index: usize, addr: SocketAddr, blocks: BlockIter) -> ActivePiece {
        ActivePiece::new(index, HashSet::from([addr]), blocks)
    }

    #[test]
    fn no_pieces_to_assign_from() {
        let mut pieces = active_pieces();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        let assigned = pieces.take_pending(&addr, 1, &mut blocks);

        assert_eq!(assigned, 0);
        assert!(blocks.is_empty());
    }

    #[test]
    fn assign_one_piece() {
        let mut pieces = active_pieces();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        pieces.insert(piece(0, addr, BlockIter::new(0, 8, 8)));

        let assigned = pieces.take_pending(&addr, 1, &mut blocks);

        assert_eq!(assigned, 1);
        assert_eq!(blocks, vec![WireRange::new(0, 0, 8)]);
    }

    #[test]
    fn assign_multiple_pieces() {
        let mut pieces = active_pieces();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        pieces.insert(piece(0, addr, BlockIter::new(0, 16, 8)));

        let assigned = pieces.take_pending(&addr, 2, &mut blocks);

        assert_eq!(assigned, 2);
        assert_eq!(
            blocks,
            vec![WireRange::new(0, 0, 8), WireRange::new(0, 8, 8)]
        );
    }

    #[test]
    fn assign_less_blocks_than_requested() {
        let mut pieces = active_pieces();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        pieces.insert(piece(0, addr, BlockIter::new(0, 16, 8)));

        let assigned = pieces.take_pending(&addr, 3, &mut blocks);

        assert_eq!(assigned, 2);
        assert_eq!(
            blocks,
            vec![WireRange::new(0, 0, 8), WireRange::new(0, 8, 8)]
        );
    }

    #[test]
    fn assign_blocks_from_multiple_pieces_if_needed() {
        let mut pieces = active_pieces();
        let addr = "127.0.0.1:6881".parse().unwrap();
        let mut blocks = Vec::new();

        pieces.insert(piece(0, addr, BlockIter::new(0, 16, 8)));

        pieces.insert(piece(1, addr, BlockIter::new(1, 16, 8)));

        let assigned = pieces.take_pending(&addr, 3, &mut blocks);

        assert_eq!(assigned, 3);
    }

    #[test]
    fn assign_released_blocks_first() {
        let addr = "127.0.0.1:6881".parse().unwrap();

        let mut piece = piece(0, addr, BlockIter::new(0, 16, 8));

        let mut blocks = Vec::new();
        assert_eq!(piece.take_pending(1, &mut blocks), 1);
        assert_eq!(blocks, vec![WireRange::new(0, 0, 8)]);

        piece.add_requester(WireRange::new(0, 0, 8), addr);
        piece.remove_requester(WireRange::new(0, 0, 8), &addr);

        let mut blocks = Vec::new();
        assert_eq!(piece.take_pending(1, &mut blocks), 1);
        assert_eq!(blocks, vec![WireRange::new(0, 0, 8)]);

        let mut blocks = Vec::new();
        assert_eq!(piece.take_pending(1, &mut blocks), 1);
        assert_eq!(blocks, vec![WireRange::new(0, 8, 8)]);
    }

    #[test]
    fn block_is_released_only_once_its_last_requester_lets_go() {
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let block = WireRange::new(0, 0, 8);
        let mut piece = piece(0, addr1, BlockIter::new(0, 8, 8));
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
        let block = WireRange::new(0, 0, 8);
        let mut piece = piece(0, addr1, BlockIter::new(0, 8, 8));
        piece.add_requester(block, addr1);
        piece.add_requester(block, addr2);

        assert_eq!(piece.block_arrived(&block).as_slice(), &[addr1, addr2]);
        assert_eq!(piece.in_flight().count(), 0);
    }

    #[test]
    fn ignore_pieces_peer_does_not_have() {
        let mut pieces = active_pieces();
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let mut blocks = Vec::new();

        pieces.insert(piece(0, addr1, BlockIter::new(0, 16, 8)));

        let assigned = pieces.take_pending(&addr2, 1, &mut blocks);

        assert_eq!(assigned, 0);
        assert!(blocks.is_empty());
    }
}
