//! Which pieces we have, which are in progress, and who was asked for each block.

use std::collections::BTreeMap;
use std::iter;
use std::num::NonZeroUsize;
use std::sync::Arc;

use tokio_util::bytes::Bytes;

use crate::geometry::{BlockId, Geometry, PieceIndex, PieceSet};
use crate::piece_data::PieceData;
use crate::swarm::availability::Availability;
use crate::swarm::event::SessionId;
use crate::swarm::order::{PieceOrder, Rank};

/// How far along every piece of the torrent is.
///
/// A piece we need and have not started is in neither `have` nor `active`.
pub struct PieceStates {
    geometry: Arc<Geometry>,
    /// Verified and on disk
    have: PieceSet,
    /// Started, and not on disk yet
    active: BTreeMap<PieceIndex, ActivePiece>,
    order: PieceOrder,
    /// No piece is started while this many are being stored, so a slow disk
    /// can't fill the memory
    max_storing: NonZeroUsize,
}

enum ActivePiece {
    Downloading(PartialPiece),
    /// All its blocks are received. It is being verified and written to disk.
    Storing,
}

struct PartialPiece {
    blocks: Box<[BlockState]>,
    /// How many of `blocks` are unrequested. A cache: only `set` changes it.
    unrequested_blocks: usize,
}

enum BlockState {
    Unrequested,
    Requested(Requesters),
    Received(Bytes),
}

/// The sessions asked for a block: one, or more in end game. Never empty.
struct Requesters {
    first: SessionId,
    others: Vec<SessionId>,
}

/// What a block that arrived means to us.
#[derive(Debug, PartialEq, Eq)]
pub enum Delivery {
    /// We did not ask this peer for it, or no longer do
    Unexpected,
    /// The piece needs more blocks. `others` were asked for this one too, and
    /// no longer are: cancel it there.
    Accepted { others: Vec<SessionId> },
    /// That was the last block of its piece, which now has to be stored
    Completed {
        others: Vec<SessionId>,
        data: PieceData,
    },
}

/// Is every block we still need requested?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Coverage {
    Partial,
    AllRequested,
}

impl PieceStates {
    pub fn new(
        geometry: Arc<Geometry>,
        have: PieceSet,
        order: PieceOrder,
        max_storing: NonZeroUsize,
    ) -> Self {
        Self {
            geometry,
            have,
            active: BTreeMap::new(),
            order,
            max_storing,
        }
    }

    /// The pieces that are verified and on disk.
    pub fn have(&self) -> &PieceSet {
        &self.have
    }

    /// Asks `from` for a block of the `offered` pieces that nobody was asked for.
    /// Active pieces go first, and one is started only if they have no such block.
    /// Of either kind, the piece with the lowest [`Rank`] is chosen.
    pub fn request_new(
        &mut self,
        from: SessionId,
        offered: &PieceSet,
        rarity: &Availability,
    ) -> Option<BlockId> {
        let piece = self
            .best_active(offered, rarity)
            .or_else(|| self.best_not_started(offered, rarity))?;
        let partial = self
            .active
            .entry(piece)
            .or_insert_with(|| ActivePiece::start(self.geometry.blocks(piece).count()))
            .downloading_mut()
            .expect("a piece being stored is never chosen");
        let (block, _) = self
            .geometry
            .blocks(piece)
            .zip(&partial.blocks)
            .find(|(_, state)| match state {
                BlockState::Unrequested => true,
                BlockState::Requested(_) | BlockState::Received(_) => false,
            })
            .expect("a chosen piece has an unrequested block");
        let requesters = Requesters {
            first: from,
            others: Vec::new(),
        };
        partial.set(block, BlockState::Requested(requesters));
        Some(block)
    }

    /// Asks `from` for up to `slots` blocks that others were already asked for,
    /// so that a slow peer can't hold up the end of the download. The blocks with
    /// the fewest requesters go first, and none gets more than `max_requesters`.
    pub fn request_copies(
        &mut self,
        from: SessionId,
        offered: &PieceSet,
        max_requesters: NonZeroUsize,
        slots: usize,
    ) -> Vec<BlockId> {
        let mut candidates = Vec::new();
        for (piece, active) in &mut self.active {
            let Some(partial) = active.downloading_mut() else {
                continue;
            };
            if !offered.contains(*piece) {
                continue;
            }
            for (block, state) in self.geometry.blocks(*piece).zip(&mut partial.blocks) {
                match state {
                    BlockState::Requested(requesters) => {
                        let total = requesters.iter().count();
                        if total < max_requesters.get() && requesters.iter().all(|id| id != from) {
                            candidates.push((total, block, requesters));
                        }
                    }
                    BlockState::Unrequested | BlockState::Received(_) => {}
                }
            }
        }
        candidates.sort_unstable_by_key(|(total, block, _)| (*total, *block));
        candidates
            .into_iter()
            .take(slots)
            .map(|(_, block, requesters)| {
                requesters.others.push(from);
                block
            })
            .collect()
    }

    /// `data` arrived from `from`, and has the size of `block`. After
    /// [`Delivery::Completed`], the piece waits for `stored` or `corrupt`.
    pub fn deliver(&mut self, from: SessionId, block: BlockId, data: Bytes) -> Delivery {
        let Some(active) = self.active.get_mut(&block.piece()) else {
            return Delivery::Unexpected;
        };
        let Some(partial) = active.downloading_mut() else {
            return Delivery::Unexpected;
        };
        let Some(others) = partial.others_asked(block, from) else {
            return Delivery::Unexpected;
        };
        partial.set(block, BlockState::Received(data));
        match partial.complete_data() {
            None => Delivery::Accepted { others },
            Some(data) => {
                *active = ActivePiece::Storing;
                Delivery::Completed { others, data }
            }
        }
    }

    /// `from` will not deliver what it was asked for. Returns those blocks, in
    /// order. The ones that nobody else was asked for are unrequested again.
    pub fn release(&mut self, from: SessionId) -> Vec<BlockId> {
        let mut released = Vec::new();
        for (piece, active) in &mut self.active {
            let Some(partial) = active.downloading_mut() else {
                continue;
            };
            for block in self.geometry.blocks(*piece) {
                if let Some(others) = partial.others_asked(block, from) {
                    partial.set(block, BlockState::requested_from(others));
                    released.push(block);
                }
            }
        }
        released
    }

    /// `piece` was valid, and is on disk now.
    ///
    /// # Panics
    /// If `piece` is not being stored.
    pub fn stored(&mut self, piece: PieceIndex) {
        self.end_storing(piece);
        self.have.insert(piece);
    }

    /// `piece` did not match its hash, and has to be downloaded again.
    ///
    /// # Panics
    /// If `piece` is not being stored.
    pub fn corrupt(&mut self, piece: PieceIndex) {
        self.end_storing(piece);
    }

    /// [`Coverage::Partial`] as long as some piece is not started, even if no peer
    /// has it. A piece that is being stored needs no requests.
    pub fn coverage(&self) -> Coverage {
        let unrequested = self
            .active
            .values()
            .filter_map(ActivePiece::downloading)
            .any(|partial| partial.unrequested_blocks > 0);
        // Counting the pieces we have is slow, so it comes last
        if unrequested || self.have.len() + self.active.len() < self.geometry.total_pieces() {
            Coverage::Partial
        } else {
            Coverage::AllRequested
        }
    }

    /// The active piece to take the next unrequested block from.
    fn best_active(&self, offered: &PieceSet, rarity: &Availability) -> Option<PieceIndex> {
        self.active
            .iter()
            .filter_map(|(piece, active)| Some((*piece, active.downloading()?)))
            .filter(|(piece, partial)| partial.unrequested_blocks > 0 && offered.contains(*piece))
            .map(|(piece, _)| piece)
            .min_by_key(|piece| self.rank(*piece, rarity))
    }

    /// The piece to start next. `None` while too many are being stored.
    fn best_not_started(&self, offered: &PieceSet, rarity: &Availability) -> Option<PieceIndex> {
        let storing = self
            .active
            .values()
            .filter(|active| match active {
                ActivePiece::Storing => true,
                ActivePiece::Downloading(_) => false,
            })
            .count();
        if storing >= self.max_storing.get() {
            return None;
        }
        let mut best: Option<(Rank, PieceIndex)> = None;
        for piece in offered.difference(&self.have) {
            let rank = self.rank(piece, rarity);
            // The lookup is the slow part, so only a new best gets one
            if best.is_none_or(|(best_rank, _)| rank < best_rank)
                && !self.active.contains_key(&piece)
            {
                best = Some((rank, piece));
            }
        }
        best.map(|(_, piece)| piece)
    }

    fn rank(&self, piece: PieceIndex, rarity: &Availability) -> Rank {
        self.order.rank(piece, rarity.peers_with(piece))
    }

    fn end_storing(&mut self, piece: PieceIndex) {
        match self.active.remove(&piece) {
            Some(ActivePiece::Storing) => {}
            Some(ActivePiece::Downloading(_)) | None => {
                panic!("piece {piece} is not being stored")
            }
        }
    }
}

impl ActivePiece {
    fn start(total_blocks: usize) -> Self {
        Self::Downloading(PartialPiece {
            blocks: (0..total_blocks).map(|_| BlockState::Unrequested).collect(),
            unrequested_blocks: total_blocks,
        })
    }

    fn downloading(&self) -> Option<&PartialPiece> {
        match self {
            Self::Downloading(partial) => Some(partial),
            Self::Storing => None,
        }
    }

    fn downloading_mut(&mut self) -> Option<&mut PartialPiece> {
        match self {
            Self::Downloading(partial) => Some(partial),
            Self::Storing => None,
        }
    }
}

impl PartialPiece {
    /// Every change to or from `Unrequested` goes through here, to keep the
    /// count right.
    fn set(&mut self, block: BlockId, state: BlockState) {
        let unrequested = |state: &BlockState| match state {
            BlockState::Unrequested => 1,
            BlockState::Requested(_) | BlockState::Received(_) => 0,
        };
        let current = &mut self.blocks[block.index()];
        self.unrequested_blocks -= unrequested(current);
        self.unrequested_blocks += unrequested(&state);
        *current = state;
    }

    /// Who else was asked for `block`. `None` if `from` was not.
    fn others_asked(&self, block: BlockId, from: SessionId) -> Option<Vec<SessionId>> {
        let requesters = match &self.blocks[block.index()] {
            BlockState::Requested(requesters) => requesters,
            BlockState::Unrequested | BlockState::Received(_) => return None,
        };
        if requesters.iter().all(|id| id != from) {
            return None;
        }
        Some(requesters.iter().filter(|id| *id != from).collect())
    }

    /// The data of the piece, if every block is received.
    fn complete_data(&self) -> Option<PieceData> {
        let data = self.blocks.iter().map(|state| match state {
            BlockState::Received(data) => Some(data),
            BlockState::Unrequested | BlockState::Requested(_) => None,
        });
        // Checked first, so that only the last block pays for the copy
        if data.clone().any(|data| data.is_none()) {
            return None;
        }
        let blocks: Vec<Bytes> = data.flatten().cloned().collect();
        Some(blocks.into())
    }
}

impl BlockState {
    /// Requested from all of `ids`, or unrequested if there are none.
    fn requested_from(ids: Vec<SessionId>) -> Self {
        let mut ids = ids.into_iter();
        match ids.next() {
            None => Self::Unrequested,
            Some(first) => Self::Requested(Requesters {
                first,
                others: ids.collect(),
            }),
        }
    }
}

impl Requesters {
    fn iter(&self) -> impl Iterator<Item = SessionId> {
        iter::once(self.first).chain(self.others.iter().copied())
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::geometry::BLOCK_SIZE;
    use crate::geometry::tests::{geometry, pieces_at};
    use crate::swarm::event::SessionIds;

    /// A piece and one of its blocks, both from 0
    pub type At = (usize, usize);

    /// A torrent of four pieces. The first three have three blocks each, and
    /// the last has a single short one.
    struct FourPieces {
        geometry: Arc<Geometry>,
        states: PieceStates,
        rarity: Availability,
    }

    const LAST_PIECE: At = (3, 0);

    impl FourPieces {
        fn new(order: PieceOrder, max_storing: usize) -> Self {
            Self::resumed(&[], order, max_storing)
        }

        fn in_order() -> Self {
            Self::new(PieceOrder::InOrder, 10)
        }

        fn resumed(have: &[usize], order: PieceOrder, max_storing: usize) -> Self {
            let block_size = BLOCK_SIZE as usize;
            let geometry = Arc::new(geometry(3 * block_size, 4, &[9 * block_size + 10]));
            Self {
                states: PieceStates::new(
                    Arc::clone(&geometry),
                    pieces_at(&geometry, have),
                    order,
                    NonZeroUsize::new(max_storing).unwrap(),
                ),
                rarity: Availability::new(&geometry),
                geometry,
            }
        }

        fn piece(&self, index: usize) -> PieceIndex {
            self.geometry.piece(index).unwrap()
        }

        fn block(&self, (piece, index): At) -> BlockId {
            let mut blocks = self.geometry.blocks(self.piece(piece));
            blocks.nth(index).unwrap()
        }

        /// One new request to a peer that has the `offered` pieces
        fn request_offered(&mut self, from: SessionId, offered: &[usize]) -> Option<At> {
            let offered = pieces_at(&self.geometry, offered);
            let block = self.states.request_new(from, &offered, &self.rarity)?;
            Some(at(block))
        }

        /// One new request to a peer that has every piece
        fn request(&mut self, from: SessionId) -> Option<At> {
            self.request_offered(from, &[0, 1, 2, 3])
        }

        /// As many new requests as there are, to a peer that has every piece
        fn request_all(&mut self, from: SessionId) -> Vec<At> {
            // The torrent has 10 blocks. One more, to notice if they never run out.
            iter::from_fn(|| self.request(from)).take(11).collect()
        }

        /// Copies for a peer that has the `offered` pieces
        fn copies(
            &mut self,
            from: SessionId,
            offered: &[usize],
            max_requesters: usize,
            slots: usize,
        ) -> Vec<At> {
            let offered = pieces_at(&self.geometry, offered);
            let max_requesters = NonZeroUsize::new(max_requesters).unwrap();
            let copies = self
                .states
                .request_copies(from, &offered, max_requesters, slots);
            copies.into_iter().map(at).collect()
        }

        fn deliver(&mut self, from: SessionId, block: At) -> Delivery {
            let (block, data) = (self.block(block), data(block));
            self.states.deliver(from, block, data)
        }

        /// Requests and delivers all of `piece`, so that it is being stored
        fn complete(&mut self, from: SessionId, piece: usize) {
            let total_blocks = self.geometry.blocks(self.piece(piece)).count();
            for _ in 0..total_blocks {
                let block = self.request_offered(from, &[piece]).unwrap();
                self.deliver(from, block);
            }
        }

        fn release(&mut self, from: SessionId) -> Vec<At> {
            self.states.release(from).into_iter().map(at).collect()
        }

        fn stored(&mut self, piece: usize) {
            self.states.stored(self.piece(piece));
        }

        fn corrupt(&mut self, piece: usize) {
            self.states.corrupt(self.piece(piece));
        }

        /// A peer that has `pieces` connects
        fn announce(&mut self, pieces: &[usize]) {
            for piece in pieces {
                self.rarity.add_piece(self.piece(*piece));
            }
        }
    }

    fn at(block: BlockId) -> At {
        (block.piece().into(), block.index())
    }

    /// Different bytes for each block
    pub fn data((piece, index): At) -> Bytes {
        format!("block {index} of piece {piece}").into()
    }

    pub fn sessions<const N: usize>() -> [SessionId; N] {
        let mut ids = SessionIds::default();
        std::array::from_fn(|_| ids.next_id())
    }

    fn accepted(others: &[SessionId]) -> Delivery {
        Delivery::Accepted {
            others: others.to_vec(),
        }
    }

    fn completed(others: &[SessionId], blocks: &[At]) -> Delivery {
        let blocks: Vec<_> = blocks.iter().copied().map(data).collect();
        Delivery::Completed {
            others: others.to_vec(),
            data: blocks.into(),
        }
    }

    #[test]
    fn each_block_is_requested_once_and_received_once() {
        let mut download = FourPieces::in_order();
        let [a, b] = sessions();

        // Two peers share the piece
        assert_eq!(download.request_offered(a, &[1]), Some((1, 0)));
        assert_eq!(download.request_offered(b, &[1]), Some((1, 1)));
        assert_eq!(download.request_offered(a, &[1]), Some((1, 2)));
        assert_eq!(download.request_offered(b, &[1]), None);

        // A received block is neither requested nor accepted again
        assert_eq!(download.deliver(a, (1, 0)), accepted(&[]));
        assert_eq!(download.deliver(a, (1, 0)), Delivery::Unexpected);
        assert_eq!(download.request_offered(b, &[1]), None);
    }

    #[test]
    fn last_block_completes_the_piece_with_its_data_in_block_order() {
        let mut download = FourPieces::in_order();
        let [a] = sessions();
        download.request_all(a);

        assert_eq!(download.deliver(a, (1, 2)), accepted(&[]));
        assert_eq!(download.deliver(a, (1, 0)), accepted(&[]));
        assert_eq!(
            download.deliver(a, (1, 1)),
            completed(&[], &[(1, 0), (1, 1), (1, 2)])
        );
        assert_eq!(
            download.deliver(a, LAST_PIECE),
            completed(&[], &[LAST_PIECE])
        );
    }

    #[test]
    fn piece_with_an_unrequested_block_is_not_complete() {
        let mut download = FourPieces::in_order();
        let [a] = sessions();
        download.request(a);
        download.request(a);

        assert_eq!(download.deliver(a, (0, 0)), accepted(&[]));
        assert_eq!(download.deliver(a, (0, 1)), accepted(&[]));
        assert_eq!(download.request(a), Some((0, 2)));
    }

    #[test]
    fn block_from_a_peer_we_did_not_ask_changes_nothing() {
        let mut download = FourPieces::in_order();
        let [a, b] = sessions();
        assert_eq!(download.request(a), Some((0, 0)));

        // Asked of another peer, asked of nobody, and of a piece not started
        for block in [(0, 0), (0, 1), (1, 0)] {
            assert_eq!(download.deliver(b, block), Delivery::Unexpected);
        }

        assert_eq!(download.deliver(a, (0, 0)), accepted(&[]));
        assert_eq!(download.request_offered(b, &[0]), Some((0, 1)));
        assert_eq!(download.request_offered(b, &[1]), Some((1, 0)));
    }

    #[test]
    fn block_of_a_complete_piece_is_unexpected() {
        let mut download = FourPieces::in_order();
        let [a] = sessions();
        download.complete(a, 0);
        assert_eq!(download.deliver(a, (0, 0)), Delivery::Unexpected);

        download.stored(0);
        assert_eq!(download.deliver(a, (0, 0)), Delivery::Unexpected);
    }

    #[test]
    fn block_stays_in_flight_until_its_last_requester_is_released() {
        let mut download = FourPieces::resumed(&[0, 1, 2], PieceOrder::InOrder, 1);
        let [a, b, c] = sessions();
        assert_eq!(download.request(a), Some(LAST_PIECE));
        assert_eq!(download.copies(b, &[3], 2, 1), [LAST_PIECE]);

        // The first to be asked goes first, then the other way round
        assert_eq!(download.release(a), [LAST_PIECE]);
        assert_eq!(download.request(c), None);
        assert_eq!(download.copies(a, &[3], 2, 1), [LAST_PIECE]);
        assert_eq!(download.release(a), [LAST_PIECE]);
        assert_eq!(download.request(c), None);
        assert_eq!(download.states.coverage(), Coverage::AllRequested);

        assert_eq!(download.release(b), [LAST_PIECE]);
        assert_eq!(download.states.coverage(), Coverage::Partial);
        assert_eq!(download.request(c), Some(LAST_PIECE));
        assert_eq!(download.request(c), None);
    }

    #[test]
    fn release_gives_up_all_requests_of_one_peer_only() {
        let mut download = FourPieces::in_order();
        let [a, b] = sessions();
        assert_eq!(download.request(a), Some((0, 0)));
        assert_eq!(download.request(b), Some((0, 1)));
        assert_eq!(download.request(a), Some((0, 2)));
        assert_eq!(download.request(a), Some((1, 0)));
        assert_eq!(download.request(a), Some((1, 1)));
        assert_eq!(download.deliver(a, (0, 0)), accepted(&[]));

        assert_eq!(download.release(a), [(0, 2), (1, 0), (1, 1)]);
        assert_eq!(download.release(a), []);

        // What it was asked for is no longer expected from it
        assert_eq!(download.deliver(a, (0, 2)), Delivery::Unexpected);
        // What it delivered is kept, and so are the requests of others
        assert_eq!(download.request_offered(a, &[0]), Some((0, 2)));
        assert_eq!(download.request_offered(a, &[0]), None);
        assert_eq!(download.deliver(b, (0, 1)), accepted(&[]));
        assert_eq!(
            download.deliver(a, (0, 2)),
            completed(&[], &[(0, 0), (0, 1), (0, 2)])
        );
    }

    #[test]
    fn corrupt_piece_is_downloaded_again() {
        let mut download = FourPieces::in_order();
        let [a] = sessions();
        download.complete(a, 0);
        assert_eq!(download.request_offered(a, &[0]), None);

        download.corrupt(0);
        assert!(!download.states.have().contains(download.piece(0)));
        for index in 0..3 {
            assert_eq!(download.request_offered(a, &[0]), Some((0, index)));
        }
        assert_eq!(download.request_offered(a, &[0]), None);
    }

    #[test]
    fn stored_piece_is_ours_and_never_requested_again() {
        let mut download = FourPieces::in_order();
        let [a] = sessions();
        download.complete(a, 0);
        assert!(!download.states.have().contains(download.piece(0)));

        download.stored(0);
        assert!(download.states.have().contains(download.piece(0)));
        assert_eq!(download.request_offered(a, &[0]), None);
        assert_eq!(download.copies(a, &[0], 2, 10), []);
    }

    #[test]
    #[should_panic(expected = "piece 0 is not being stored")]
    fn piece_still_downloading_cannot_be_stored() {
        let mut download = FourPieces::in_order();
        let [a] = sessions();
        download.request(a);
        download.stored(0);
    }

    #[test]
    fn pieces_we_had_at_the_start_are_not_requested() {
        let mut download = FourPieces::resumed(&[0, 2], PieceOrder::InOrder, 1);
        let [a] = sessions();
        assert_eq!(
            download.request_all(a),
            [(1, 0), (1, 1), (1, 2), LAST_PIECE]
        );
    }

    #[test]
    fn only_offered_pieces_are_requested() {
        let mut download = FourPieces::in_order();
        let [a, b] = sessions();
        assert_eq!(download.request_offered(a, &[]), None);
        assert_eq!(download.request_offered(a, &[2]), Some((2, 0)));
        // Piece 2 is active, but this peer doesn't have it
        assert_eq!(download.request_offered(b, &[1, 3]), Some((1, 0)));
    }

    #[test]
    fn rarest_first_starts_the_piece_that_fewest_peers_have() {
        let mut download = FourPieces::new(PieceOrder::RarestFirst, 10);
        let [a] = sessions();
        download.announce(&[0, 1, 2, 3]);
        download.announce(&[0, 1, 3]);
        download.announce(&[0]);

        let blocks = download.request_all(a);
        assert_eq!(
            blocks,
            [
                [(2, 0), (2, 1), (2, 2)].as_slice(),
                &[(1, 0), (1, 1), (1, 2)],
                &[LAST_PIECE],
                &[(0, 0), (0, 1), (0, 2)],
            ]
            .concat()
        );
    }

    #[test]
    fn in_order_starts_the_lowest_index_whatever_its_rarity() {
        let mut download = FourPieces::in_order();
        let [a] = sessions();
        download.announce(&[0, 1, 2, 3]);
        download.announce(&[0, 1]);

        let blocks = download.request_all(a);
        assert!(blocks.is_sorted(), "{blocks:?}");
        assert_eq!(blocks.len(), 10);
    }

    #[test]
    fn active_pieces_are_finished_before_a_better_one_is_started() {
        for (order, expected) in [
            (
                PieceOrder::RarestFirst,
                [(2, 1), (2, 2), (1, 1), (1, 2), (0, 0)],
            ),
            (
                PieceOrder::InOrder,
                [(1, 1), (1, 2), (2, 1), (2, 2), (0, 0)],
            ),
        ] {
            let mut download = FourPieces::new(order, 10);
            let [a, b] = sessions();
            // Piece 0 is both the rarest and the first, and 2 is rarer than 1
            download.announce(&[0, 1, 2, 3]);
            download.announce(&[1, 2, 3]);
            download.announce(&[1, 3]);
            assert_eq!(download.request_offered(a, &[2]), Some((2, 0)));
            assert_eq!(download.request_offered(b, &[1]), Some((1, 0)));

            assert_eq!(download.request_all(a)[..5], expected, "{order:?}");
        }
    }

    #[test]
    fn nothing_is_started_while_too_many_pieces_are_being_stored() {
        let mut download = FourPieces::new(PieceOrder::InOrder, 2);
        let [a, b] = sessions();
        assert_eq!(download.request_offered(b, &[2]), Some((2, 0)));
        download.complete(a, 0);
        // One is being stored, so there is room for another
        download.complete(a, 1);

        // The active piece is still finished, but piece 3 has to wait
        assert_eq!(download.request_all(a), [(2, 1), (2, 2)]);
        assert_eq!(download.states.coverage(), Coverage::Partial);

        download.stored(1);
        assert_eq!(download.request_all(a), [LAST_PIECE]);
    }

    #[test]
    fn corrupt_piece_makes_room_to_start_one() {
        let mut download = FourPieces::new(PieceOrder::InOrder, 1);
        let [a] = sessions();
        download.complete(a, 0);
        assert_eq!(download.request(a), None);

        download.corrupt(0);
        assert_eq!(download.request(a), Some((0, 0)));
    }

    #[test]
    fn everything_is_covered_once_every_missing_block_is_requested() {
        let mut download = FourPieces::resumed(&[0, 1], PieceOrder::InOrder, 10);
        let [a] = sessions();
        let coverage = |download: &FourPieces| download.states.coverage();
        assert_eq!(coverage(&download), Coverage::Partial);

        // All blocks of the only active piece are requested, but piece 3 is not started
        for index in 0..3 {
            assert_eq!(download.request(a), Some((2, index)));
            assert_eq!(coverage(&download), Coverage::Partial);
        }
        assert_eq!(download.request(a), Some(LAST_PIECE));
        assert_eq!(coverage(&download), Coverage::AllRequested);

        // Neither receiving a block nor storing a piece asks for more
        download.deliver(a, LAST_PIECE);
        assert_eq!(coverage(&download), Coverage::AllRequested);
        download.stored(3);
        assert_eq!(coverage(&download), Coverage::AllRequested);

        download.release(a);
        assert_eq!(coverage(&download), Coverage::Partial);
        download.complete(a, 2);
        assert_eq!(coverage(&download), Coverage::AllRequested);
        download.corrupt(2);
        assert_eq!(coverage(&download), Coverage::Partial);

        download.complete(a, 2);
        download.stored(2);
        assert_eq!(coverage(&download), Coverage::AllRequested);
    }

    #[test]
    fn copies_go_to_the_blocks_with_fewest_requesters_and_then_in_block_order() {
        let mut download = FourPieces::resumed(&[0], PieceOrder::InOrder, 10);
        let [a, b, c] = sessions();
        download.request_all(a);
        assert_eq!(download.copies(b, &[1, 2, 3], 3, 2), [(1, 0), (1, 1)]);

        assert_eq!(
            download.copies(c, &[1, 2, 3], 3, 6),
            [(1, 2), (2, 0), (2, 1), (2, 2), LAST_PIECE, (1, 0)]
        );
    }

    #[test]
    fn copies_are_never_asked_twice_of_a_peer_or_of_too_many() {
        let mut download = FourPieces::resumed(&[0, 1], PieceOrder::InOrder, 10);
        let [a, b, c] = sessions();
        let all = [(2, 0), (2, 1), (2, 2), LAST_PIECE];
        assert_eq!(download.request_all(a), all);

        assert_eq!(download.copies(a, &[2, 3], 2, 10), []);
        assert_eq!(download.copies(b, &[2, 3], 1, 10), []);
        assert_eq!(download.copies(b, &[2, 3], 2, 0), []);
        assert_eq!(download.copies(b, &[2, 3], 2, 10), all);
        assert_eq!(download.copies(b, &[2, 3], 3, 10), []);
        assert_eq!(download.copies(c, &[2, 3], 2, 10), []);
        assert_eq!(download.copies(c, &[2, 3], 3, 10), all);
    }

    #[test]
    fn copies_are_only_of_blocks_in_flight_that_the_peer_has() {
        let mut download = FourPieces::in_order();
        let [a, b] = sessions();
        assert_eq!(download.request_offered(a, &[2]), Some((2, 0)));
        assert_eq!(download.request_offered(a, &[2]), Some((2, 1)));
        assert_eq!(download.request_offered(a, &[3]), Some(LAST_PIECE));
        download.deliver(a, (2, 0));

        // Block (2, 0) is received, and (2, 2) is not requested
        assert_eq!(download.copies(b, &[0, 2], 2, 10), [(2, 1)]);
    }

    #[test]
    fn delivery_names_the_other_peers_asked_and_takes_the_block_from_them() {
        let mut download = FourPieces::resumed(&[0, 1], PieceOrder::InOrder, 10);
        let [a, b, c] = sessions();
        download.request_all(a);
        download.copies(b, &[2, 3], 3, 10);
        download.copies(c, &[2, 3], 3, 10);

        assert_eq!(download.deliver(a, (2, 0)), accepted(&[b, c]));
        assert_eq!(download.deliver(b, (2, 1)), accepted(&[a, c]));
        assert_eq!(
            download.deliver(c, LAST_PIECE),
            completed(&[a, b], &[LAST_PIECE])
        );

        // Too late: the first copy won
        assert_eq!(download.deliver(b, (2, 0)), Delivery::Unexpected);
        assert_eq!(download.deliver(a, LAST_PIECE), Delivery::Unexpected);
        assert_eq!(download.release(b), [(2, 2)]);
        assert_eq!(
            download.deliver(a, (2, 2)),
            completed(&[c], &[(2, 0), (2, 1), (2, 2)])
        );
    }
}
