use std::{
    collections::{HashMap, HashSet},
    net::SocketAddr,
};

use bit_set::BitSet;

use super::availability::Availability;

/// Tracks pieces that are available from peers but not yet selected for download.
///
/// A piece's rarity is the count of peers that have it, kept next to each
/// peer's own set of pieces. Peers announce pieces far more often than we start
/// one, so an announcement is two cheap updates, and the rarest piece is found
/// only when asked for, among the pieces of the one peer asking.
#[derive(Debug)]
pub struct AvailablePieces {
    /// How many peers have each piece, by index; zero for a piece no peer has
    counts: Vec<u16>,

    /// The pieces each peer has, for peers that have at least one
    peers: HashMap<SocketAddr, PeerPieces>,
}

/// The pieces one peer has, with their number: `BitSet::is_empty` and `len` scan
/// the words, and a peer losing its pieces in order would make that quadratic.
#[derive(Debug, Default)]
struct PeerPieces {
    pieces: BitSet,
    len: usize,
}

impl PeerPieces {
    fn insert(&mut self, index: usize) -> bool {
        let new = self.pieces.insert(index);
        if new {
            self.len += 1;
        }
        new
    }

    fn remove(&mut self, index: usize) -> bool {
        let had = self.pieces.remove(index);
        if had {
            self.len -= 1;
        }
        had
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// A piece that is available, with the peers that have it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AvailablePiece {
    pub index: usize,
    pub peers_with_piece: HashSet<SocketAddr>,
}

impl AvailablePieces {
    /// None of the torrent's `total_pieces` pieces available yet.
    pub fn new(total_pieces: usize) -> Self {
        Self {
            counts: vec![0; total_pieces],
            peers: HashMap::new(),
        }
    }

    /// A piece that was started and failed verification is available again, from
    /// the peers that had it.
    pub fn insert(&mut self, piece: AvailablePiece) {
        let AvailablePiece {
            index,
            peers_with_piece,
        } = piece;
        assert!(!self.contains(index), "piece is already available");
        assert!(!peers_with_piece.is_empty(), "piece has no peers");
        let count = u16::try_from(peers_with_piece.len()).expect("too many peers have piece");
        self.counts[index] = count;
        for addr in peers_with_piece {
            self.peers.entry(addr).or_default().insert(index);
        }
    }

    pub fn contains(&self, piece: usize) -> bool {
        self.counts.get(piece).is_some_and(|&count| count > 0)
    }

    /// Whether no piece is available. Every available piece is in the set of some
    /// peer, and a peer with no pieces is not kept.
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }

    /// `addr` has `index`; the piece is added if no peer had it yet.
    pub fn peer_has_piece(&mut self, index: usize, addr: SocketAddr) {
        if self.peers.entry(addr).or_default().insert(index) {
            let count = &mut self.counts[index];
            *count = count.checked_add(1).expect("too many peers have piece");
        }
    }

    pub fn peer_disconnected(&mut self, index: usize, addr: &SocketAddr) -> Availability {
        let pieces = self
            .peers
            .get_mut(addr)
            .unwrap_or_else(|| panic!("unknown peer {addr} lost piece {index}"));
        assert!(pieces.remove(index), "{addr} should have piece {index}");
        if pieces.is_empty() {
            self.peers.remove(addr);
        }
        let count = &mut self.counts[index];
        *count = count
            .checked_sub(1)
            .expect("peer count below zero for piece");
        if *count == 0 {
            // No more peers have this piece, it should no longer be considered "available"
            Availability::Orphan
        } else {
            Availability::Available
        }
    }

    /// Remove the rarest piece that `addr` has, and return it with the peers that
    /// had it. Of equally rare pieces, the lowest index goes first.
    pub fn take_next(&mut self, addr: &SocketAddr) -> Option<AvailablePiece> {
        let mut rarest: Option<(usize, u16)> = None;
        for index in &self.peers.get(addr)?.pieces {
            let count = self.counts[index];
            if rarest.is_none_or(|(_, rarest_count)| count < rarest_count) {
                rarest = Some((index, count));
            }
        }
        let (index, count) = rarest?;

        let mut peers_with_piece = HashSet::with_capacity(usize::from(count));
        self.peers.retain(|peer, pieces| {
            if pieces.remove(index) {
                peers_with_piece.insert(*peer);
            }
            !pieces.is_empty()
        });
        self.counts[index] = 0;
        Some(AvailablePiece {
            index,
            peers_with_piece,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peer(i: u8) -> SocketAddr {
        format!("127.0.0.{}:6881", i).parse().unwrap()
    }

    fn next_index(pieces: &mut AvailablePieces, addr: &SocketAddr) -> Option<usize> {
        pieces.take_next(addr).map(|piece| piece.index)
    }

    #[test]
    fn no_available_pieces() {
        assert_eq!(AvailablePieces::new(16).take_next(&peer(1)), None);
    }

    #[test]
    fn no_available_pieces_for_peer() {
        let mut pieces = AvailablePieces::new(16);
        pieces.peer_has_piece(0, peer(1));

        assert_eq!(pieces.take_next(&peer(2)), None);
    }

    #[test]
    fn take_next_piece_for_peer() {
        let mut pieces = AvailablePieces::new(16);
        pieces.peer_has_piece(0, peer(1));

        assert_eq!(
            pieces.take_next(&peer(1)),
            Some(AvailablePiece {
                index: 0,
                peers_with_piece: HashSet::from([peer(1)]),
            })
        );
        assert_eq!(pieces.take_next(&peer(1)), None);
    }

    #[test]
    fn select_rarest_pieces_first() {
        let mut pieces = AvailablePieces::new(16);

        // Peer #1 has both pieces 0 and 1
        pieces.peer_has_piece(0, peer(1));
        pieces.peer_has_piece(1, peer(1));

        // Peer #2 has piece 0
        pieces.peer_has_piece(0, peer(2));

        // Piece 1 is rarest, select it first
        assert_eq!(next_index(&mut pieces, &peer(1)), Some(1));
        assert_eq!(next_index(&mut pieces, &peer(1)), Some(0));
        assert_eq!(next_index(&mut pieces, &peer(1)), None);
        assert_eq!(next_index(&mut pieces, &peer(2)), None);
    }

    #[test]
    fn peer_disconnection_updates_rarity() {
        let mut pieces = AvailablePieces::new(16);

        // Peer #1 has pieces 0, 1 and 2
        pieces.peer_has_piece(0, peer(1));
        pieces.peer_has_piece(1, peer(1));
        pieces.peer_has_piece(2, peer(1));

        // Peer #2 has pieces 0 and 1
        pieces.peer_has_piece(0, peer(2));
        pieces.peer_has_piece(1, peer(2));

        // Peer #3 has piece 1
        pieces.peer_has_piece(1, peer(3));

        // Peer #1 loses everything
        pieces.peer_disconnected(0, &peer(1));
        pieces.peer_disconnected(1, &peer(1));
        pieces.peer_disconnected(2, &peer(1));

        // Piece 0 is now the rarest: one peer has it, two have piece 1
        assert_eq!(next_index(&mut pieces, &peer(2)), Some(0));
        assert_eq!(next_index(&mut pieces, &peer(2)), Some(1));
        assert_eq!(next_index(&mut pieces, &peer(2)), None);
        assert_eq!(next_index(&mut pieces, &peer(3)), None);
    }

    #[test]
    fn ties_go_to_lowest_index() {
        let mut pieces = AvailablePieces::new(16);
        pieces.peer_has_piece(2, peer(1));
        pieces.peer_has_piece(0, peer(1));
        pieces.peer_has_piece(1, peer(1));

        assert_eq!(next_index(&mut pieces, &peer(1)), Some(0));
        assert_eq!(next_index(&mut pieces, &peer(1)), Some(1));
        assert_eq!(next_index(&mut pieces, &peer(1)), Some(2));
    }

    #[test]
    fn duplicate_announcement_counts_once() {
        let mut pieces = AvailablePieces::new(16);
        pieces.peer_has_piece(1, peer(1));
        pieces.peer_has_piece(1, peer(1));
        pieces.peer_has_piece(0, peer(1));
        pieces.peer_has_piece(0, peer(2));

        // Counted twice, piece 1 would tie with piece 0 and lose
        assert_eq!(next_index(&mut pieces, &peer(1)), Some(1));
    }

    #[test]
    fn last_piece_is_counted() {
        let mut pieces = AvailablePieces::new(15_001);
        pieces.peer_has_piece(15_000, peer(1));

        assert!(pieces.contains(15_000));
        assert!(!pieces.contains(14_999));
        assert_eq!(next_index(&mut pieces, &peer(1)), Some(15_000));
    }

    #[test]
    fn started_piece_is_gone_for_every_peer() {
        let mut pieces = AvailablePieces::new(16);
        pieces.peer_has_piece(0, peer(1));
        pieces.peer_has_piece(0, peer(2));

        assert_eq!(
            pieces.take_next(&peer(1)),
            Some(AvailablePiece {
                index: 0,
                peers_with_piece: HashSet::from([peer(1), peer(2)]),
            })
        );
        assert_eq!(pieces.take_next(&peer(2)), None);
        assert!(!pieces.contains(0));
        assert!(pieces.is_empty());
    }

    #[test]
    fn peer_is_forgotten_once_it_has_nothing_left() {
        let mut pieces = AvailablePieces::new(16);
        pieces.peer_has_piece(0, peer(1));

        assert_eq!(pieces.peer_disconnected(0, &peer(1)), Availability::Orphan);
        assert!(pieces.is_empty());
        assert_eq!(pieces.take_next(&peer(1)), None);
    }

    #[test]
    fn failed_piece_is_available_again() {
        let mut pieces = AvailablePieces::new(16);
        pieces.insert(AvailablePiece {
            index: 3,
            peers_with_piece: HashSet::from([peer(1), peer(2)]),
        });

        assert!(pieces.contains(3));
        assert_eq!(
            pieces.take_next(&peer(2)),
            Some(AvailablePiece {
                index: 3,
                peers_with_piece: HashSet::from([peer(1), peer(2)]),
            })
        );
        assert!(pieces.is_empty());
    }

    #[test]
    fn last_peer_disconnection_makes_piece_orphan() {
        let mut pieces = AvailablePieces::new(16);
        pieces.peer_has_piece(0, peer(1));
        pieces.peer_has_piece(0, peer(2));

        assert_eq!(
            pieces.peer_disconnected(0, &peer(1)),
            Availability::Available
        );
        assert_eq!(pieces.peer_disconnected(0, &peer(2)), Availability::Orphan);
        assert!(!pieces.contains(0));
    }

    #[test]
    fn duplicate_announcement_is_lost_once() {
        let mut pieces = AvailablePieces::new(16);
        pieces.peer_has_piece(0, peer(1));
        pieces.peer_has_piece(0, peer(1));

        assert_eq!(pieces.peer_disconnected(0, &peer(1)), Availability::Orphan);
        assert!(pieces.is_empty());
        assert!(!pieces.contains(0));
        assert_eq!(pieces.take_next(&peer(1)), None);
    }

    #[test]
    fn failed_piece_is_lost_peer_by_peer() {
        let mut pieces = AvailablePieces::new(16);
        pieces.insert(AvailablePiece {
            index: 3,
            peers_with_piece: HashSet::from([peer(1), peer(2)]),
        });

        assert_eq!(
            pieces.peer_disconnected(3, &peer(1)),
            Availability::Available
        );
        assert!(pieces.contains(3));
        assert_eq!(pieces.peer_disconnected(3, &peer(2)), Availability::Orphan);
        assert!(!pieces.contains(3));
        assert!(pieces.is_empty());
    }

    #[test]
    fn started_pieces_leave_every_peer() {
        let mut pieces = AvailablePieces::new(16);
        for index in [0, 1] {
            pieces.peer_has_piece(index, peer(1));
            pieces.peer_has_piece(index, peer(2));
        }

        assert_eq!(
            pieces.take_next(&peer(1)),
            Some(AvailablePiece {
                index: 0,
                peers_with_piece: HashSet::from([peer(1), peer(2)]),
            })
        );
        assert!(!pieces.is_empty());
        assert_eq!(
            pieces.take_next(&peer(2)),
            Some(AvailablePiece {
                index: 1,
                peers_with_piece: HashSet::from([peer(1), peer(2)]),
            })
        );
        assert!(pieces.is_empty());
        assert_eq!(pieces.take_next(&peer(1)), None);
    }

    #[test]
    fn peer_can_lose_another_piece_after_one_is_started() {
        let mut pieces = AvailablePieces::new(16);
        for index in [0, 1] {
            pieces.peer_has_piece(index, peer(1));
            pieces.peer_has_piece(index, peer(2));
        }
        pieces.peer_has_piece(1, peer(3));

        assert_eq!(next_index(&mut pieces, &peer(1)), Some(0));

        assert_eq!(
            pieces.peer_disconnected(1, &peer(1)),
            Availability::Available
        );
        assert_eq!(
            pieces.peer_disconnected(1, &peer(2)),
            Availability::Available
        );
        assert_eq!(pieces.peer_disconnected(1, &peer(3)), Availability::Orphan);
        assert!(pieces.is_empty());
    }
}
