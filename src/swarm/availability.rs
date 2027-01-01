use std::collections::BTreeMap;
use std::sync::Arc;

use crate::geometry::{Geometry, PieceIndex, PieceSet};
use crate::swarm::event::SessionId;

/// Which pieces each connected peer has, and how many peers have each piece.
#[derive(Debug)]
pub struct Availability {
    geometry: Arc<Geometry>,
    /// What each peer has told us about
    pieces: BTreeMap<SessionId, PieceSet>,
    /// By piece index: in how many of `pieces` each one is. A cache, because counting is slow.
    peers_with: Box<[u32]>,
}

impl Availability {
    pub fn new(geometry: Arc<Geometry>) -> Self {
        Self {
            peers_with: geometry.pieces().map(|_| 0).collect(),
            pieces: BTreeMap::new(),
            geometry,
        }
    }

    /// A peer connected. It tells us later what it has.
    pub fn add_peer(&mut self, id: SessionId) {
        self.pieces.insert(id, self.geometry.no_pieces());
    }

    /// Returns `true` if we didn't know yet that the peer has `piece`.
    ///
    /// # Panics
    /// If the peer is not connected.
    pub fn insert(&mut self, id: SessionId, piece: PieceIndex) -> bool {
        let pieces = self.pieces.get_mut(&id).expect("the peer is connected");
        let is_new = pieces.insert(piece);
        if is_new {
            self.peers_with[usize::from(piece)] += 1;
        }
        is_new
    }

    /// The peer left. Changes nothing if it is not here.
    pub fn remove_peer(&mut self, id: SessionId) {
        let Some(pieces) = self.pieces.remove(&id) else {
            return;
        };
        for piece in pieces.iter() {
            self.peers_with[usize::from(piece)] -= 1;
        }
    }

    /// # Panics
    /// If the peer is not connected.
    pub fn pieces_of(&self, id: SessionId) -> &PieceSet {
        self.pieces.get(&id).expect("the peer is connected")
    }

    pub fn peers_with(&self, piece: PieceIndex) -> u32 {
        self.peers_with[usize::from(piece)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::tests::{geometry, pieces_at};
    use crate::swarm::piece_states::tests::sessions;

    fn counts(availability: &Availability, geometry: &Geometry) -> Vec<u32> {
        geometry
            .pieces()
            .map(|piece| availability.peers_with(piece))
            .collect()
    }

    #[test]
    fn counts_the_peers_that_have_each_piece() {
        let geometry = Arc::new(geometry(1, 4, &[4]));
        let mut availability = Availability::new(Arc::clone(&geometry));
        assert_eq!(counts(&availability, &geometry), [0, 0, 0, 0]);

        let [a, b] = sessions();
        let first = pieces_at(&geometry, &[0, 1]);
        let second = pieces_at(&geometry, &[1, 3]);
        for (id, pieces) in [(a, &first), (b, &second)] {
            availability.add_peer(id);
            for piece in pieces.iter() {
                availability.insert(id, piece);
            }
        }
        assert_eq!(counts(&availability, &geometry), [1, 2, 0, 1]);
        assert_eq!(availability.pieces_of(a), &first);
        assert_eq!(availability.pieces_of(b), &second);

        availability.insert(a, geometry.piece(3).unwrap());
        assert_eq!(counts(&availability, &geometry), [1, 2, 0, 2]);
        assert_eq!(availability.pieces_of(a), &pieces_at(&geometry, &[0, 1, 3]));
        assert_eq!(availability.pieces_of(b), &second);

        availability.remove_peer(a);
        assert_eq!(counts(&availability, &geometry), [0, 1, 0, 1]);
        availability.remove_peer(b);
        assert_eq!(counts(&availability, &geometry), [0, 0, 0, 0]);
    }

    #[test]
    fn a_piece_that_is_announced_twice_counts_once() {
        let geometry = Arc::new(geometry(1, 4, &[4]));
        let mut availability = Availability::new(Arc::clone(&geometry));
        let [a] = sessions();
        availability.add_peer(a);
        let piece = geometry.piece(1).unwrap();

        assert!(availability.insert(a, piece));
        assert!(!availability.insert(a, piece));
        assert_eq!(counts(&availability, &geometry), [0, 1, 0, 0]);
        availability.remove_peer(a);
        assert_eq!(counts(&availability, &geometry), [0, 0, 0, 0]);
        availability.remove_peer(a); // changes nothing
        assert_eq!(counts(&availability, &geometry), [0, 0, 0, 0]);
    }
}
