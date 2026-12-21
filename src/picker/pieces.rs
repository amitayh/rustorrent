use std::{net::SocketAddr, sync::Arc};

use bit_set::BitSet;

use crate::client::TorrentContext;
use crate::message::Block;
use crate::picker::active_pieces::{ActivePiece, ActivePieces};
use crate::picker::availability::Availability;
use crate::picker::available_pieces::{AvailablePiece, AvailablePieces};
use crate::picker::block_iter::BlockIter;

/// Every piece we still need, by how far along it is: no connected peer has
/// it (orphan), some peer has it (available), or it is being downloaded (active).
pub struct Pieces {
    /// The torrent and the settings, to split pieces into blocks
    context: Arc<TorrentContext>,

    /// Pieces that no peer has announced to have yet (with a Have / Bitfield messages)
    orphan: BitSet,

    /// Pieces that are known to be available by at least one peer
    available: AvailablePieces,

    /// Pieces that are currently selected for download
    active: ActivePieces,
}

impl Pieces {
    pub fn new(context: Arc<TorrentContext>, has_pieces: &BitSet) -> Self {
        let total_pieces = context.metainfo.info.total_pieces();
        let missing_pieces = (0..total_pieces).filter(|piece| !has_pieces.contains(*piece));
        Self {
            context,
            orphan: BitSet::from_iter(missing_pieces),
            available: AvailablePieces::new(),
            active: ActivePieces::new(),
        }
    }

    /// A peer announced a piece. Returns false if we have it already.
    pub fn peer_has_piece(&mut self, piece: usize, addr: SocketAddr) -> bool {
        if self.orphan.remove(piece) {
            self.available.insert(AvailablePiece::new(piece, addr));
        } else if self.available.contains(piece) {
            self.available.peer_has_piece(piece, addr);
        } else if self.active.contains(piece) {
            self.active.peer_has_piece(piece, addr);
        } else {
            return false;
        }
        true
    }

    /// A peer that had `piece` disconnected.
    pub fn peer_disconnected(&mut self, piece: usize, addr: &SocketAddr) {
        if self.available.contains(piece) {
            if self.available.peer_disconnected(piece, addr) == Availability::Orphan {
                self.orphan.insert(piece);
            }
        } else if self.active.contains(piece) {
            // Active pieces stay active even with no peers left, so download
            // progress is kept and a peer announcing the piece later resumes it.
            self.active.peer_disconnected(piece, addr);
        } else {
            panic!("peer piece must be either active or available");
        }
    }

    pub fn active(&mut self, piece: usize) -> &mut ActivePiece {
        self.active.get_mut(piece)
    }

    /// Take up to `n` blocks no peer is asked for, from pieces being
    /// downloaded that `addr` has. Returns how many were taken.
    pub fn take_pending(&mut self, addr: &SocketAddr, n: usize, picked: &mut Vec<Block>) -> usize {
        self.active.take_pending(addr, n, picked)
    }

    /// The pieces being downloaded that `addr` has.
    pub fn active_pieces_of(&self, addr: &SocketAddr) -> impl Iterator<Item = &ActivePiece> {
        self.active.pieces_of(addr)
    }

    /// Whether every block we still need is requested from some peer: each
    /// missing piece has a peer, is being downloaded, and has no block left
    /// to hand out. False once nothing is missing.
    pub fn all_requested(&self) -> bool {
        self.orphan.is_empty()
            && self.available.is_empty()
            && !self.active.is_empty()
            && self.active.all_requested()
    }

    /// Start downloading the rarest available piece that `addr` has.
    pub fn activate_rarest(&mut self, addr: &SocketAddr) -> Option<&mut ActivePiece> {
        let piece = self.available.take_next(addr)?;
        let index = piece.index;
        let blocks = BlockIter::for_piece(&self.context, index);
        self.active.insert(index, ActivePiece::new(piece, blocks));
        Some(self.active.get_mut(index))
    }

    /// The piece was downloaded and verified.
    pub fn complete(&mut self, piece: usize) -> ActivePiece {
        self.active.remove(piece)
    }

    /// The piece failed verification: it is downloaded again from scratch.
    pub fn fail(&mut self, piece: usize) {
        let piece = self.active.remove(piece);
        self.available.insert(AvailablePiece::from(piece));
    }

    #[cfg(test)]
    pub fn active_pieces(&self) -> impl Iterator<Item = &ActivePiece> {
        self.active.iter()
    }

    #[cfg(test)]
    pub fn is_available(&self, piece: usize) -> bool {
        self.available.contains(piece)
    }
}
