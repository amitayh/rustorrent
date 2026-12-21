mod availability;
mod available_pieces;

use std::{collections::HashSet, net::SocketAddr};

use bit_set::BitSet;

use crate::message::Block;
use crate::picker::active_pieces::ActivePieces;
use crate::picker::strategy::PickStrategy;
use availability::Availability;
use available_pieces::{AvailablePiece, AvailablePieces};

/// Hands out blocks no peer is asked for yet: first from pieces already being
/// downloaded, to finish them and keep few pieces open, then from the rarest
/// piece the peer has, so rare pieces spread through the swarm.
///
/// Owns the pieces we still need that are not started yet, by how many
/// connected peers have them.
#[derive(Debug)]
pub struct RarestFirst {
    /// Pieces that no connected peer has announced (with Have / Bitfield messages)
    orphan: BitSet,

    /// Pieces that some connected peer has, rarest first
    available: AvailablePieces,
}

impl RarestFirst {
    /// Start with the pieces we still need, none of them announced yet.
    pub fn new(missing: impl IntoIterator<Item = usize>) -> Self {
        Self {
            orphan: BitSet::from_iter(missing),
            available: AvailablePieces::new(),
        }
    }

    /// Whether every piece we still need is being downloaded: none is left to start.
    pub fn all_started(&self) -> bool {
        self.orphan.is_empty() && self.available.is_empty()
    }

    #[cfg(test)]
    pub fn is_available(&self, piece: usize) -> bool {
        self.available.contains(piece)
    }
}

impl PickStrategy for RarestFirst {
    fn peer_has_piece(&mut self, piece: usize, addr: SocketAddr) -> bool {
        if self.orphan.remove(piece) {
            self.available.insert(AvailablePiece::new(piece, addr));
        } else if self.available.contains(piece) {
            self.available.peer_has_piece(piece, addr);
        } else {
            return false;
        }
        true
    }

    fn peer_lost_piece(&mut self, piece: usize, addr: &SocketAddr) {
        if self.available.peer_disconnected(piece, addr) == Availability::Orphan {
            self.orphan.insert(piece);
        }
    }

    fn piece_failed(
        &mut self,
        _active: &mut ActivePieces,
        piece: usize,
        peers_with_piece: HashSet<SocketAddr>,
    ) {
        if peers_with_piece.is_empty() {
            self.orphan.insert(piece);
        } else {
            self.available.insert(AvailablePiece {
                index: piece,
                peers_with_piece,
            });
        }
    }

    fn pick(
        &mut self,
        active: &mut ActivePieces,
        addr: &SocketAddr,
        n: usize,
        picked: &mut Vec<Block>,
    ) {
        let mut left = n - active.take_pending(addr, n, picked);
        while left > 0 {
            let Some(piece) = self.available.take_next(addr) else {
                break;
            };
            let piece = active.start(piece.index, piece.peers_with_piece);
            left -= piece.take_pending(left, picked);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use crate::client::TorrentContext;
    use crate::client::tests::{test_config, test_metainfo};

    use super::*;

    fn active_pieces() -> ActivePieces {
        let context = TorrentContext {
            metainfo: test_metainfo(),
            config: test_config("/tmp"),
        };
        ActivePieces::new(Arc::new(context))
    }

    fn peer(i: u8) -> SocketAddr {
        format!("127.0.0.{}:6881", i).parse().unwrap()
    }

    #[test]
    fn announced_piece_becomes_available() {
        let mut strategy = RarestFirst::new([0, 1]);

        assert!(strategy.peer_has_piece(0, peer(1)));
        assert!(strategy.is_available(0));
        assert!(!strategy.is_available(1));
        assert!(!strategy.all_started());
    }

    #[test]
    fn piece_we_do_not_need_is_ignored() {
        let mut strategy = RarestFirst::new([0]);

        assert!(!strategy.peer_has_piece(1, peer(1)));
    }

    #[test]
    fn piece_is_orphaned_once_its_last_peer_is_gone() {
        let mut strategy = RarestFirst::new([0]);
        strategy.peer_has_piece(0, peer(1));

        strategy.peer_lost_piece(0, &peer(1));

        assert!(!strategy.is_available(0));
        // Still needed: a peer announcing it later makes it available again
        assert!(strategy.peer_has_piece(0, peer(2)));
        assert!(strategy.is_available(0));
    }

    #[test]
    fn failed_piece_without_peers_is_orphaned() {
        let mut strategy = RarestFirst::new([]);
        assert!(strategy.all_started());

        strategy.piece_failed(&mut active_pieces(), 0, HashSet::new());

        assert!(!strategy.is_available(0));
        assert!(!strategy.all_started());
        assert!(strategy.peer_has_piece(0, peer(1)));
    }

    #[test]
    fn failed_piece_with_peers_is_available() {
        let mut strategy = RarestFirst::new([]);

        strategy.piece_failed(&mut active_pieces(), 0, HashSet::from([peer(1)]));

        assert!(strategy.is_available(0));
    }
}
