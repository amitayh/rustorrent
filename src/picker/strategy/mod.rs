mod end_game;
mod rarest_first;

use std::{collections::HashSet, net::SocketAddr};

use bit_set::BitSet;

use crate::client::TorrentContext;
use crate::message::Block;
use crate::picker::active_pieces::ActivePieces;

pub use end_game::EndGame;
pub use rarest_first::RarestFirst;

/// Chooses which pieces to start and which blocks to request from a peer.
///
/// A strategy owns the pieces we still need that are not started yet. The
/// picker owns the pieces being downloaded, and records the blocks a strategy
/// picks as requests, so the bookkeeping of what is in flight stays in one place.
pub trait PickStrategy {
    /// A peer announced `piece`, which is not being downloaded. Returns false
    /// if we do not need it (we have it already).
    fn peer_has_piece(&mut self, piece: usize, addr: SocketAddr) -> bool;

    /// A peer that had `piece`, which is not being downloaded, disconnected.
    fn peer_lost_piece(&mut self, piece: usize, addr: &SocketAddr);

    /// `piece` failed verification, and the peers in `peers_with_piece` have
    /// it: it is to be downloaded again from scratch, either queued or started
    /// in `active` at once.
    fn piece_failed(
        &mut self,
        active: &mut ActivePieces,
        piece: usize,
        peers_with_piece: HashSet<SocketAddr>,
    );

    /// Append to `picked` up to `n` blocks to request from `addr`, starting
    /// pieces in `active` as needed.
    fn pick(
        &mut self,
        active: &mut ActivePieces,
        addr: &SocketAddr,
        n: usize,
        picked: &mut Vec<Block>,
    );
}

/// The strategy the picker runs. An enum rather than a boxed trait object:
/// the set of strategies is closed, and switching costs no allocation.
#[derive(Debug)]
pub enum Strategy {
    RarestFirst(RarestFirst),
    EndGame(EndGame),
}

impl Strategy {
    /// Rarest first, over the pieces of the torrent not in `has_pieces`.
    pub fn new(context: &TorrentContext, has_pieces: &BitSet) -> Self {
        Strategy::RarestFirst(RarestFirst::new(context, has_pieces))
    }

    /// Whether it is time to switch to end game: still rarest first, and every
    /// block we still need is requested from some peer. That is, each missing
    /// piece is being downloaded and has no block left to hand out. False once
    /// nothing is missing.
    pub fn should_enter_end_game(&self, active: &ActivePieces) -> bool {
        matches!(self, Strategy::RarestFirst(rarest_first) if rarest_first.all_started())
            && !active.is_empty()
            && active.all_requested()
    }

    /// Switch to end game, for the rest of the download. Every piece we still
    /// need is started by now, so rarest first owns none and is dropped.
    pub fn enter_end_game(&mut self, max_requesters: usize) {
        let Strategy::RarestFirst(rarest_first) = self else {
            panic!("already in end game");
        };
        assert!(rarest_first.all_started(), "pieces left to start");
        *self = Strategy::EndGame(EndGame::new(max_requesters));
    }

    #[cfg(test)]
    pub fn is_end_game(&self) -> bool {
        matches!(self, Strategy::EndGame(_))
    }

    #[cfg(test)]
    pub fn is_available(&self, piece: usize) -> bool {
        match self {
            Strategy::RarestFirst(strategy) => strategy.is_available(piece),
            Strategy::EndGame(_) => false,
        }
    }
}

impl PickStrategy for Strategy {
    fn peer_has_piece(&mut self, piece: usize, addr: SocketAddr) -> bool {
        match self {
            Strategy::RarestFirst(strategy) => strategy.peer_has_piece(piece, addr),
            Strategy::EndGame(strategy) => strategy.peer_has_piece(piece, addr),
        }
    }

    fn peer_lost_piece(&mut self, piece: usize, addr: &SocketAddr) {
        match self {
            Strategy::RarestFirst(strategy) => strategy.peer_lost_piece(piece, addr),
            Strategy::EndGame(strategy) => strategy.peer_lost_piece(piece, addr),
        }
    }

    fn piece_failed(
        &mut self,
        active: &mut ActivePieces,
        piece: usize,
        peers_with_piece: HashSet<SocketAddr>,
    ) {
        match self {
            Strategy::RarestFirst(strategy) => {
                strategy.piece_failed(active, piece, peers_with_piece)
            }
            Strategy::EndGame(strategy) => strategy.piece_failed(active, piece, peers_with_piece),
        }
    }

    fn pick(
        &mut self,
        active: &mut ActivePieces,
        addr: &SocketAddr,
        n: usize,
        picked: &mut Vec<Block>,
    ) {
        match self {
            Strategy::RarestFirst(strategy) => strategy.pick(active, addr, n, picked),
            Strategy::EndGame(strategy) => strategy.pick(active, addr, n, picked),
        }
    }
}
