use crate::geometry::{Geometry, PieceIndex, PieceSet};

/// How many connected peers have each piece.
///
/// The peers' own sets are the truth, and this caches their sum. It counts what
/// it is told: a piece must be added once per peer that has it, and a peer's
/// pieces removed once, when it leaves.
#[derive(Debug)]
pub struct Availability {
    /// By piece index
    peers_with: Box<[u32]>,
}

impl Availability {
    pub fn new(geometry: &Geometry) -> Self {
        Self {
            peers_with: geometry.pieces().map(|_| 0).collect(),
        }
    }

    /// A peer has `pieces`.
    pub fn add(&mut self, pieces: &PieceSet) {
        for piece in pieces.iter() {
            self.add_piece(piece);
        }
    }

    /// A peer has one more piece.
    pub fn add_piece(&mut self, piece: PieceIndex) {
        self.peers_with[usize::from(piece)] += 1;
    }

    /// A peer that had `pieces`, and no others, left.
    pub fn remove(&mut self, pieces: &PieceSet) {
        for piece in pieces.iter() {
            self.peers_with[usize::from(piece)] -= 1;
        }
    }

    pub fn peers_with(&self, piece: PieceIndex) -> u32 {
        self.peers_with[usize::from(piece)]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::tests::{geometry, pieces_at};

    fn counts(availability: &Availability, geometry: &Geometry) -> Vec<u32> {
        geometry
            .pieces()
            .map(|piece| availability.peers_with(piece))
            .collect()
    }

    #[test]
    fn counts_the_peers_that_have_each_piece() {
        let geometry = geometry(1, 4, &[4]);
        let mut availability = Availability::new(&geometry);
        assert_eq!(counts(&availability, &geometry), [0, 0, 0, 0]);

        let mut first = pieces_at(&geometry, &[0, 1]);
        availability.add(&first);
        let second = pieces_at(&geometry, &[1, 3]);
        availability.add(&second);
        assert_eq!(counts(&availability, &geometry), [1, 2, 0, 1]);

        let piece = geometry.piece(3).unwrap();
        first.insert(piece);
        availability.add_piece(piece);
        assert_eq!(counts(&availability, &geometry), [1, 2, 0, 2]);

        availability.remove(&first);
        assert_eq!(counts(&availability, &geometry), [0, 1, 0, 1]);
        availability.remove(&second);
        assert_eq!(counts(&availability, &geometry), [0, 0, 0, 0]);
    }
}
