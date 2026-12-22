use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
};

use super::availability::Availability;

/// Tracks pieces that are available from peers but not yet selected for download.
///
/// How rare a piece is follows from the peers that have it. The rarest piece is
/// found by scanning, rather than kept in order: peers announce pieces far more
/// often than we start one.
#[derive(Debug, Default)]
pub struct AvailablePieces {
    /// Maps piece indices to their availability state
    pieces: HashMap<usize, AvailablePiece>,
}

impl AvailablePieces {
    pub fn new() -> Self {
        Self {
            pieces: HashMap::new(),
        }
    }

    pub fn insert(&mut self, piece: AvailablePiece) {
        self.pieces.insert(piece.index, piece);
    }

    pub fn contains(&self, piece: usize) -> bool {
        self.pieces.contains_key(&piece)
    }

    pub fn is_empty(&self) -> bool {
        self.pieces.is_empty()
    }

    /// `addr` has `index`; the piece is added if no peer had it yet.
    pub fn peer_has_piece(&mut self, index: usize, addr: SocketAddr) {
        self.pieces
            .entry(index)
            .and_modify(|piece| {
                piece.peers_with_piece.insert(addr);
            })
            .or_insert_with(|| AvailablePiece::new(index, addr));
    }

    pub fn peer_disconnected(&mut self, index: usize, addr: &SocketAddr) -> Availability {
        let piece = self.pieces.get_mut(&index).expect("invalid piece");
        assert!(
            piece.peers_with_piece.remove(addr),
            "peer should have piece"
        );
        if piece.peers_with_piece.is_empty() {
            // No more peers have this piece, it should no longer be considered "available"
            self.pieces.remove(&index).expect("piece should be present");
            Availability::Orphan
        } else {
            Availability::Available
        }
    }

    /// Remove and return the rarest piece that `addr` has.
    pub fn take_next(&mut self, addr: &SocketAddr) -> Option<AvailablePiece> {
        let mut rarest: Option<&AvailablePiece> = None;
        for piece in self.pieces.values() {
            // Compare rarity first: it is cheaper than looking up the peer
            if rarest.is_none_or(|rarest| piece.is_rarer_than(rarest))
                && piece.peers_with_piece.contains(addr)
            {
                rarest = Some(piece);
            }
        }
        let index = rarest?.index;
        self.pieces.remove(&index)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailablePiece {
    pub index: usize,
    pub peers_with_piece: HashSet<SocketAddr>,
}

impl AvailablePiece {
    /// A piece only `addr` has.
    pub fn new(index: usize, addr: SocketAddr) -> Self {
        Self {
            index,
            peers_with_piece: HashSet::from([addr]),
        }
    }

    /// Whether fewer peers have this piece than `other`.
    fn is_rarer_than(&self, other: &Self) -> bool {
        self.peers_with_piece.len() < other.peers_with_piece.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_available_pieces() {
        let mut available_pieces = AvailablePieces::new();
        let addr = "127.0.0.1:6881".parse().unwrap();

        assert_eq!(available_pieces.take_next(&addr), None);
    }

    #[test]
    fn no_available_pieces_for_peer() {
        let mut available_pieces = AvailablePieces::new();
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();

        available_pieces.peer_has_piece(0, addr1);

        assert_eq!(available_pieces.take_next(&addr2), None);
    }

    #[test]
    fn take_next_piece_for_peer() {
        let mut available_pieces = AvailablePieces::new();
        let addr = "127.0.0.1:6881".parse().unwrap();

        available_pieces.peer_has_piece(0, addr);

        assert_eq!(
            available_pieces.take_next(&addr),
            Some(AvailablePiece::new(0, addr))
        );
        assert_eq!(available_pieces.take_next(&addr), None);
    }

    #[test]
    fn select_rarest_pieces_first() {
        let mut available_pieces = AvailablePieces::new();
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();

        // Peer #1 has both pieces 0 and 1
        available_pieces.peer_has_piece(0, addr1);
        available_pieces.peer_has_piece(1, addr1);

        // Peer #2 has piece 0
        available_pieces.peer_has_piece(0, addr2);

        // Piece 1 is rarest, select it first
        assert_eq!(available_pieces.take_next(&addr1).unwrap().index, 1);
        assert_eq!(available_pieces.take_next(&addr1).unwrap().index, 0);
        assert_eq!(available_pieces.take_next(&addr1), None);
        assert_eq!(available_pieces.take_next(&addr2), None);
    }

    #[test]
    fn peer_disconnection_updates_priority() {
        let mut available_pieces = AvailablePieces::new();
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let addr3 = "127.0.0.3:6881".parse().unwrap();

        // Peer #1 has pieces 0, 1 and 2
        available_pieces.peer_has_piece(0, addr1);
        available_pieces.peer_has_piece(1, addr1);
        available_pieces.peer_has_piece(2, addr1);

        // Peer #2 has pieces 0 and 1
        available_pieces.peer_has_piece(0, addr2);
        available_pieces.peer_has_piece(1, addr2);

        // Peer #3 has piece 1
        available_pieces.peer_has_piece(1, addr3);

        // Peer #1 disconnected
        available_pieces.peer_disconnected(0, &addr1);
        available_pieces.peer_disconnected(1, &addr1);
        available_pieces.peer_disconnected(2, &addr1);

        // Now piece 1 is rarest
        assert_eq!(available_pieces.take_next(&addr2).unwrap().index, 0);
        assert_eq!(available_pieces.take_next(&addr2).unwrap().index, 1);
        assert_eq!(available_pieces.take_next(&addr2), None);
        assert_eq!(available_pieces.take_next(&addr3), None);
    }

    #[test]
    fn peer_without_pieces_returns_none() {
        let mut available_pieces = AvailablePieces::new();
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();

        available_pieces.peer_has_piece(0, addr1);

        assert_eq!(available_pieces.take_next(&addr2), None);
    }

    #[test]
    fn last_peer_disconnection_makes_piece_orphan() {
        let mut available_pieces = AvailablePieces::new();
        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();

        available_pieces.peer_has_piece(0, addr1);
        available_pieces.peer_has_piece(0, addr2);

        assert_eq!(
            available_pieces.peer_disconnected(0, &addr1),
            Availability::Available
        );
        assert_eq!(
            available_pieces.peer_disconnected(0, &addr2),
            Availability::Orphan
        );
        assert!(!available_pieces.contains(0));
    }
}
