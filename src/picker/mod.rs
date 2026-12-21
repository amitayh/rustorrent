use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
    sync::Arc,
};

use availability::Availability;
use bit_set::BitSet;

use crate::{client::TorrentContext, message::Block};
use active_pieces::*;
use available_pieces::*;
use block_iter::*;

mod active_pieces;
mod availability;
mod available_pieces;
mod block_iter;

/// Manages piece selection and block assignment for downloading pieces from peers.
///
/// The picker is responsible for:
/// - Tracking which pieces are available from which peers
/// - Selecting pieces to download based on availability and rarity
/// - Assigning blocks to peers for downloading
/// - Handling peer choke/unchoke events and connection state
/// - Maintaining the state of active piece downloads
///
/// It uses a rarest-first piece selection strategy to prioritize downloading pieces
/// that are less available in the swarm. This helps ensure rare pieces get downloaded
/// and improves overall piece availability.
pub struct PiecePicker {
    /// The torrent and the settings
    context: Arc<TorrentContext>,

    /// Maintains state for connected peers
    peers: HashMap<SocketAddr, Peer>,

    /// Pieces that no peer has announced to have yet (with a Have / Bitfield messages)
    orphan_pieces: BitSet,

    /// Pieces that are known to be available by at least one peer
    available_pieces: AvailablePieces,

    /// Pieces that are currently selected for download
    active_pieces: ActivePieces,
}

impl PiecePicker {
    pub fn new(context: Arc<TorrentContext>, has_pieces: &BitSet) -> Self {
        let total_pieces = context.metainfo.info.total_pieces();
        let missing_pieces = (0..total_pieces).filter(|piece| !has_pieces.contains(*piece));
        let orphan_pieces = BitSet::from_iter(missing_pieces);
        Self {
            context,
            peers: HashMap::new(),
            orphan_pieces,
            available_pieces: AvailablePieces::new(),
            active_pieces: ActivePieces::new(),
        }
    }

    pub fn peer_choked(&mut self, addr: SocketAddr) {
        self.peers.entry(addr).or_default().choking = true;
        self.drop_all_requests(&addr);
        self.check_invariants();
    }

    pub fn peer_unchoked(&mut self, addr: SocketAddr) -> Requests {
        let peer = self.peers.entry(addr).or_default();
        if !peer.choking {
            // Client was already unchoked, do nothing
            return Requests::default();
        }
        peer.choking = false;
        let mut requests = Requests::default();
        self.assign(&addr, &mut requests);
        self.check_invariants();
        requests
    }

    /// A block we requested from `addr` arrived. Any other peer it was
    /// requested from is told to cancel, and every peer involved gets more work.
    pub fn block_downloaded(&mut self, addr: &SocketAddr, block: &Block) -> Requests {
        let peer = self.peers.get_mut(addr).expect("invalid peer");
        assert!(
            peer.assigned_blocks.remove(block),
            "peer should have the block assigned"
        );
        let requesters = self.active_pieces.get_mut(block.piece).block_arrived(block);
        let others: Requesters = requesters
            .into_iter()
            .filter(|requester| requester != addr)
            .collect();

        let mut requests = Requests::default();
        for other in &others {
            let peer = self
                .peers
                .get_mut(other)
                .expect("requester should be a peer");
            assert!(
                peer.assigned_blocks.remove(block),
                "requester should have the block assigned"
            );
            requests.cancel.push((*other, *block));
        }
        self.assign(addr, &mut requests);
        for other in &others {
            self.assign(other, &mut requests);
        }
        self.check_invariants();
        requests
    }

    /// A block request to a peer timed out: hand the block out again.
    ///
    /// Only a block the peer still holds goes back. If the peer choked us or
    /// disconnected, its blocks were already released, and releasing one again
    /// would hand it out twice.
    pub fn block_timed_out(&mut self, addr: &SocketAddr, block: Block) -> Requests {
        let mut requests = Requests::default();
        if self.drop_request(addr, block) {
            self.assign(addr, &mut requests);
        }
        self.check_invariants();
        requests
    }

    pub fn peer_has_piece(&mut self, addr: SocketAddr, piece: usize) -> PickResult {
        if self.orphan_pieces.remove(piece) {
            self.available_pieces
                .insert(AvailablePiece::new(piece, addr));
        } else if self.available_pieces.contains(piece) {
            self.available_pieces.peer_has_piece(piece, addr);
        } else if self.active_pieces.contains(piece) {
            self.active_pieces.peer_has_piece(piece, addr);
        } else {
            // Ignore if client already has piece
            return PickResult::NoAction;
        }

        let peer = self.peers.entry(addr).or_default();
        // Send "Interested" the first time the peer has piece we want
        let interested = peer.has_pieces.is_empty();
        peer.has_pieces.insert(piece);
        let choking = peer.choking;

        let mut requests = Requests::default();
        if !choking {
            self.assign(&addr, &mut requests);
        }
        self.check_invariants();
        match (choking, interested) {
            (true, false) => PickResult::NoAction,
            (true, true) => PickResult::ExpressInterest,
            (false, false) => PickResult::RequestBlocks(requests),
            (false, true) => PickResult::ExpressInterestAndRequest(requests),
        }
    }

    /// Returns peers that are no longer interesting (don't have any piece we don't already have)
    pub fn piece_completed(&mut self, piece: usize) -> HashSet<SocketAddr> {
        let mut not_interested = HashSet::new();
        // If a piece is completed it means it was active
        let piece = self.active_pieces.remove(piece);
        for addr in piece.peers() {
            let peer = self.peers.get_mut(addr).expect("invalid peer");
            assert!(
                peer.has_pieces.remove(piece.index),
                "peer should have piece"
            );
            if peer.has_pieces.is_empty() {
                // Peer doesn't have any more piece we need, send NotInterested
                not_interested.insert(*addr);
            }
        }
        self.check_invariants();
        not_interested
    }

    pub fn piece_failed(&mut self, piece: usize) {
        let active_piece = self.active_pieces.remove(piece);
        let available_piece = AvailablePiece::from(active_piece);
        self.available_pieces.insert(available_piece);
        self.check_invariants();
    }

    /// Whether we asked this peer for this block. A peer we never assigned any
    /// blocks to (it has not unchoked us) sent it unrequested.
    pub fn block_in_flight(&self, addr: &SocketAddr, block: &Block) -> bool {
        self.peers
            .get(addr)
            .is_some_and(|peer| peer.assigned_blocks.contains(block))
    }

    pub fn peer_disconnected(&mut self, addr: &SocketAddr) {
        self.drop_all_requests(addr);
        if let Some(peer) = self.peers.remove(addr) {
            // Remove peer association form its pieces
            for piece in &peer.has_pieces {
                if self.available_pieces.contains(piece) {
                    if self.available_pieces.peer_disconnected(piece, addr) == Availability::Orphan
                    {
                        self.orphan_pieces.insert(piece);
                    }
                } else if self.active_pieces.contains(piece) {
                    // Active pieces stay active even with no peers left, so download
                    // progress is kept and a peer announcing the piece later resumes it.
                    self.active_pieces.peer_disconnected(piece, addr);
                } else {
                    panic!("peer piece must be either active or available");
                }
            }
        }
        self.check_invariants();
    }

    /// Fill the free request slots of `addr`, if it is not choking us.
    fn assign(&mut self, addr: &SocketAddr, requests: &mut Requests) {
        let peer = self.peers.get(addr).expect("invalid peer");
        if peer.choking {
            return;
        }

        let max_blocks = self.context.config.max_concurrent_requests_per_peer;
        let mut blocks_to_request = max_blocks.saturating_sub(peer.assigned_blocks.len());
        let mut blocks = Vec::with_capacity(blocks_to_request);

        // Try to assign from active pieces first.
        // This is meant to reduce fragmentation.
        blocks_to_request -= self
            .active_pieces
            .try_assign_n(addr, blocks_to_request, &mut blocks);

        // Assign remaining blocks from available pieces the peer has
        while blocks_to_request > 0 {
            if let Some(available_piece) = self.available_pieces.take_next(addr) {
                let piece_blocks = BlockIter::for_piece(&self.context, available_piece.index);
                let mut active_piece = ActivePiece::new(available_piece, piece_blocks);
                blocks_to_request -= active_piece.try_assign_n(blocks_to_request, &mut blocks);
                self.active_pieces.insert(active_piece.index, active_piece);
            } else {
                break;
            }
        }

        for block in blocks {
            self.record_request(*addr, block);
            requests.send.push((*addr, block));
        }
    }

    /// Request `block` from `addr`. This, `drop_request` and `drop_all_requests`
    /// keep `Peer::assigned_blocks` and the requesters of each block in step.
    fn record_request(&mut self, addr: SocketAddr, block: Block) {
        let peer = self.peers.get_mut(&addr).expect("invalid peer");
        assert!(
            peer.assigned_blocks.insert(block),
            "block already assigned to peer"
        );
        self.active_pieces
            .get_mut(block.piece)
            .add_requester(block, addr);
    }

    /// `addr` will not deliver `block`. Returns false if it was not requested from `addr`.
    fn drop_request(&mut self, addr: &SocketAddr, block: Block) -> bool {
        let requested = self
            .peers
            .get_mut(addr)
            .is_some_and(|peer| peer.assigned_blocks.remove(&block));
        if requested {
            self.active_pieces
                .get_mut(block.piece)
                .remove_requester(block, addr);
        }
        requested
    }

    /// `addr` will not deliver any of the blocks requested from it.
    fn drop_all_requests(&mut self, addr: &SocketAddr) {
        let Some(peer) = self.peers.get_mut(addr) else {
            return;
        };
        for block in peer.assigned_blocks.drain() {
            self.active_pieces
                .get_mut(block.piece)
                .remove_requester(block, addr);
        }
    }

    /// A block is assigned to a peer exactly when the peer is one of its requesters.
    #[cfg(not(test))]
    fn check_invariants(&self) {}

    #[cfg(test)]
    fn check_invariants(&self) {
        let mut assigned = 0;
        for piece in self.active_pieces.iter() {
            for (block, requesters) in piece.in_flight() {
                assert!(!requesters.is_empty(), "{:?} has no requesters", block);
                for requester in requesters {
                    let peer = self
                        .peers
                        .get(requester)
                        .expect("requester should be a peer");
                    assert!(
                        peer.assigned_blocks.contains(block),
                        "{:?} is requested from {} but not assigned to it",
                        block,
                        requester
                    );
                    assigned += 1;
                }
            }
        }
        let total: usize = self.peers.values().map(|p| p.assigned_blocks.len()).sum();
        assert_eq!(
            total, assigned,
            "blocks assigned to peers without a request"
        );
    }
}

/// Blocks to request from peers, and requests to withdraw.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Requests {
    /// Blocks to request, each with the peer to request it from
    pub send: Vec<(SocketAddr, Block)>,
    /// Requests to cancel, because another peer delivered the block first
    pub cancel: Vec<(SocketAddr, Block)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum PickResult {
    /// No action needed (either we already have the piece or peer is choking)
    NoAction,
    /// Need to express interest in the peer's pieces
    ExpressInterest,
    /// Need to express interest and request blocks from the peer
    ExpressInterestAndRequest(Requests),
    /// Only need to request blocks from the peer (already interested)
    RequestBlocks(Requests),
}

#[derive(Debug)]
struct Peer {
    /// If the peer is choking the clinet
    choking: bool,
    /// Blocks requested from the peer and not yet downloaded
    assigned_blocks: HashSet<Block>,
    /// Pieces the peer has and client doesn't
    has_pieces: BitSet,
}

impl Default for Peer {
    fn default() -> Self {
        Self {
            choking: true,
            assigned_blocks: HashSet::new(),
            has_pieces: BitSet::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use size::Size;

    use crate::client::Config;
    use crate::client::tests::{test_config, test_metainfo};

    use super::*;

    #[test]
    fn peer_unchoked_but_has_no_pieces() {
        let mut picker = test_picker(&[]);
        let addr = "127.0.0.1:6881".parse().unwrap();

        assert!(sent(picker.peer_unchoked(addr)).is_empty());
    }

    #[test]
    fn peer_unchoked_but_client_already_has_that_piece() {
        let mut picker = test_picker(&[0]);
        let addr = "127.0.0.1:6881".parse().unwrap();

        assert_eq!(picker.peer_has_piece(addr, 0), PickResult::NoAction);
        assert!(sent(picker.peer_unchoked(addr)).is_empty());
    }

    #[test]
    fn assign_a_block_to_request_from_peer() {
        let mut picker = test_picker(&[]);
        let addr = "127.0.0.1:6881".parse().unwrap();

        assert_eq!(picker.peer_has_piece(addr, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr)), vec![Block::new(0, 0, 8)]);
    }

    #[test]
    fn peer_unchoked_before_notifying_on_completed_piece() {
        let mut picker = test_picker(&[]);
        let addr = "127.0.0.1:6881".parse().unwrap();

        assert!(sent(picker.peer_unchoked(addr)).is_empty());
        assert_eq!(
            picker.peer_has_piece(addr, 0),
            PickResult::ExpressInterestAndRequest(requests(addr, &[Block::new(0, 0, 8)]))
        );
    }

    #[test]
    fn show_interest_only_once() {
        let config = test_config("/tmp")
            .with_block_size(Size::from_kib(16))
            .with_max_concurrent_requests_per_peer(3);
        let mut picker = test_picker_with_config(config, &[]);
        let addr = "127.0.0.1:6881".parse().unwrap();

        assert!(sent(picker.peer_unchoked(addr)).is_empty());
        assert_eq!(
            picker.peer_has_piece(addr, 0),
            PickResult::ExpressInterestAndRequest(requests(
                addr,
                &[Block::new(0, 0, 16384), Block::new(0, 16384, 16384)]
            ))
        );
        assert_eq!(
            picker.peer_has_piece(addr, 1),
            PickResult::RequestBlocks(requests(addr, &[Block::new(1, 0, 16384)]))
        );
    }

    #[test]
    fn distribute_same_piece_between_two_peers() {
        let mut picker = test_picker(&[]);

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);

        let addr2 = "127.0.0.2:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);

        // Both peers have piece #0. Distribute its blocks among them.
        assert_eq!(sent(picker.peer_unchoked(addr1)), vec![Block::new(0, 0, 8)]);
        assert_eq!(sent(picker.peer_unchoked(addr2)), vec![Block::new(0, 8, 8)]);
    }

    #[test]
    fn select_rarest_pieces_first() {
        let mut picker = test_picker(&[]);

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);

        let addr2 = "127.0.0.2:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);
        assert_eq!(picker.peer_has_piece(addr2, 1), PickResult::NoAction);

        // Peer 2 has both piece #0 and #1. Since piece #1 is rarer, select it first.
        assert_eq!(sent(picker.peer_unchoked(addr2)), vec![Block::new(1, 0, 8)]);

        // Peer 1 only has piece #0, select it.
        assert_eq!(sent(picker.peer_unchoked(addr1)), vec![Block::new(0, 0, 8)]);
    }

    #[test]
    fn prioritize_pieces_that_already_started_downloading() {
        let mut picker = test_picker(&[]);

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);

        let addr2 = "127.0.0.2:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);
        assert_eq!(picker.peer_has_piece(addr2, 1), PickResult::NoAction);

        // Peer 1 only has piece #0, select it.
        assert_eq!(sent(picker.peer_unchoked(addr1)), vec![Block::new(0, 0, 8)]);

        // Peer 2 has both piece #0 and #1. Piece #1 is rarer, but peer 1 already started
        // downloading piece #0, so prioritize it first.
        assert_eq!(sent(picker.peer_unchoked(addr2)), vec![Block::new(0, 8, 8)]);
    }

    #[test]
    fn continue_to_next_block_after_previous_block_completed_downloading() {
        let mut picker = test_picker(&[]);

        let addr = "127.0.0.1:6881".parse().unwrap();
        let block1 = Block::new(0, 0, 8);
        let block2 = Block::new(0, 8, 8);

        assert_eq!(picker.peer_has_piece(addr, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr)), vec![block1]);

        // Continue with next block once previous one completes
        assert_eq!(sent(picker.block_downloaded(&addr, &block1)), vec![block2]);
    }

    #[test]
    fn release_abandoned_block() {
        let mut picker = test_picker(&[]);
        let addr = "127.0.0.1:6881".parse().unwrap();
        let block = Block::new(0, 0, 8);

        assert_eq!(picker.peer_has_piece(addr, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr)), vec![block]);

        // Block abandoned, mark it as unassigned and re-assigns the same abandoned block
        assert_eq!(sent(picker.block_timed_out(&addr, block)), vec![block]);
    }

    #[test]
    fn release_block_after_peer_disconnected() {
        let mut picker = test_picker(&[]);
        let block = Block::new(0, 0, 8);

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr1)), vec![block]);

        picker.peer_disconnected(&addr1);
        assert!(sent(picker.block_timed_out(&addr1, block)).is_empty());

        let addr2 = "127.0.0.2:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr2)), vec![block]);
    }

    /// Peer 1 gets blocks, loses them through `lose_blocks`, and then one of them
    /// times out. Every block must still be handed out exactly once.
    fn assert_timed_out_block_is_not_handed_out_twice(
        lose_blocks: impl Fn(&mut PiecePicker, SocketAddr),
    ) {
        let config = test_config("/tmp")
            .with_block_size(Size::from_bytes(8))
            .with_max_concurrent_requests_per_peer(4);
        let mut picker = test_picker_with_config(config, &[]);
        let peers: Vec<SocketAddr> = (1..=3)
            .map(|i| format!("127.0.0.{}:6881", i).parse().unwrap())
            .collect();
        for &peer in &peers {
            picker.peer_has_piece(peer, 0);
        }
        let first = sent(picker.peer_unchoked(peers[0]));
        assert_eq!(first.len(), 4);

        lose_blocks(&mut picker, peers[0]);
        // The watchdog still had the first block in flight, and it times out
        assert!(sent(picker.block_timed_out(&peers[0], first[0])).is_empty());

        let mut handed_out = sent(picker.peer_unchoked(peers[1]));
        handed_out.extend(sent(picker.peer_unchoked(peers[2])));
        assert_eq!(handed_out.len(), 8);
        let unique: std::collections::HashSet<_> = handed_out.iter().collect();
        assert_eq!(
            unique.len(),
            handed_out.len(),
            "duplicates in {:?}",
            handed_out
        );
    }

    #[test]
    fn timed_out_block_of_a_disconnected_peer_is_not_handed_out_twice() {
        assert_timed_out_block_is_not_handed_out_twice(|picker, peer| {
            picker.peer_disconnected(&peer)
        });
    }

    #[test]
    fn timed_out_block_of_a_choking_peer_is_not_handed_out_twice() {
        assert_timed_out_block_is_not_handed_out_twice(|picker, peer| picker.peer_choked(peer));
    }

    #[test]
    fn assign_abandoned_block_to_other_peer_if_needed() {
        let mut picker = test_picker(&[]);

        let block = Block::new(0, 0, 8);
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();

        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr1)), vec![block]);

        // Peer 1 choked before completing the block, assign to peer 2
        picker.peer_choked(addr1);

        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr2)), vec![block]);
    }

    #[test]
    fn do_not_reassign_downloaded_block() {
        let mut picker = test_picker(&[]);

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let block1 = Block::new(0, 0, 8);
        let block2 = Block::new(0, 8, 8);

        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr1)), vec![block1]);

        // Peer 1 completed downloading block #1 and choked. Assign next block to peer 2
        assert_eq!(sent(picker.block_downloaded(&addr1, &block1)), vec![block2]);
        picker.peer_choked(addr1);

        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr2)), vec![block2]);
    }

    #[test]
    fn find_all_peers_that_are_no_longer_interesting() {
        let config = test_config("/tmp").with_block_size(Size::from_kib(16));
        let mut picker = test_picker_with_config(config, &[]);

        // Peer 1 has pieces #0 and #1
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);
        assert_eq!(picker.peer_has_piece(addr1, 1), PickResult::NoAction);

        // Peer 2 has only piece #0
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);

        // Peer #1 downloads all blocks
        for block in sent(picker.peer_unchoked(addr1)) {
            sent(picker.block_downloaded(&addr1, &block));
        }

        // Once piece #0 is downloaded, we're no longer interested in peer 2
        let not_interesting = picker.piece_completed(0);
        assert_eq!(not_interesting.len(), 1);
        assert!(not_interesting.contains(&addr2));
    }

    fn test_picker_with_config(config: Config, has_pieces: &[usize]) -> PiecePicker {
        let metainfo = test_metainfo();
        let context = Arc::new(TorrentContext { metainfo, config });
        let has_pieces = BitSet::from_iter(has_pieces.iter().copied());
        PiecePicker::new(context, &has_pieces)
    }

    #[test]
    fn peer_disconnection_releases_blocks() {
        let mut picker = test_picker(&[]);
        let addr = "127.0.0.1:6881".parse().unwrap();

        // Peer gets a block assigned
        assert_eq!(picker.peer_has_piece(addr, 0), PickResult::ExpressInterest);
        let blocks = sent(picker.peer_unchoked(addr));
        assert_eq!(blocks.len(), 1);

        // When peer disconnects, block should be available again
        picker.peer_disconnected(&addr);

        // New peer should get the same block
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr2)), blocks);
    }

    #[test]
    fn multiple_peers_get_different_blocks() {
        let config = test_config("/tmp")
            .with_block_size(Size::from_bytes(8))
            .with_max_concurrent_requests_per_peer(2);
        let mut picker = test_picker_with_config(config, &[]);

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();

        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);
        let blocks1 = sent(picker.peer_unchoked(addr1));
        assert_eq!(blocks1.len(), 2);

        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);
        let blocks2 = sent(picker.peer_unchoked(addr2));
        assert_eq!(blocks2.len(), 2);

        // Verify blocks are different
        for b1 in &blocks1 {
            assert!(!blocks2.contains(b1));
        }
    }

    #[test]
    fn active_piece_resumes_after_its_last_peer_disconnects() {
        let mut picker = test_picker(&[]);
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let block1 = Block::new(0, 0, 8);
        let block2 = Block::new(0, 8, 8);

        // Peer 1 downloads the first block of piece #0, making it active
        assert_eq!(picker.peer_has_piece(addr1, 0), PickResult::ExpressInterest);
        assert_eq!(sent(picker.peer_unchoked(addr1)), vec![block1]);
        assert_eq!(sent(picker.block_downloaded(&addr1, &block1)), vec![block2]);

        // The only peer with piece #0 disconnects
        picker.peer_disconnected(&addr1);

        // A new peer announces piece #0. It should continue the active piece
        // rather than restart it from scratch.
        assert_eq!(picker.peer_has_piece(addr2, 0), PickResult::ExpressInterest);
        assert!(!picker.available_pieces.contains(0));
        assert_eq!(sent(picker.peer_unchoked(addr2)), vec![block2]);
    }

    /// The blocks to request, in order, whichever peer they go to
    fn sent(requests: Requests) -> Vec<Block> {
        requests.send.into_iter().map(|(_, block)| block).collect()
    }

    /// Requests for `blocks`, all from `addr`
    fn requests(addr: SocketAddr, blocks: &[Block]) -> Requests {
        Requests {
            send: blocks.iter().map(|block| (addr, *block)).collect(),
            cancel: Vec::new(),
        }
    }

    fn test_picker(has_pieces: &[usize]) -> PiecePicker {
        let config = test_config("/tmp")
            .with_block_size(Size::from_bytes(8))
            .with_max_concurrent_requests_per_peer(1);
        test_picker_with_config(config, has_pieces)
    }
}
