use std::collections::VecDeque;
use std::num::NonZeroUsize;

use crate::geometry::PieceIndex;
use crate::piece_data::PieceData;

/// Complete pieces on their way to the disk.
pub struct Stores {
    max_at_once: NonZeroUsize,
    /// `None` once we gave up
    waiting: Option<VecDeque<(PieceIndex, PieceData)>>,
    /// How many the disk has now
    at_disk: usize,
}

impl Stores {
    pub fn new(max_at_once: NonZeroUsize) -> Self {
        Self {
            max_at_once,
            waiting: Some(VecDeque::new()),
            at_disk: 0,
        }
    }

    pub fn add(&mut self, piece: PieceIndex, data: PieceData) {
        if let Some(waiting) = &mut self.waiting {
            waiting.push_back((piece, data));
        }
    }

    /// The next piece for the disk, if it has room for one more. It is there until
    /// `ended`.
    pub fn start(&mut self) -> Option<(PieceIndex, PieceData)> {
        if self.at_disk >= self.max_at_once.get() {
            return None;
        }
        let next = self.waiting.as_mut()?.pop_front()?;
        self.at_disk += 1;
        Some(next)
    }

    /// The disk has answered for one piece.
    pub fn ended(&mut self) {
        self.at_disk -= 1;
    }

    /// Drops the ones that wait, and all that come later. The disk still answers for the
    /// ones that it has.
    pub fn give_up(&mut self) {
        self.waiting = None;
    }

    /// Whether we still wait for a piece to be written
    pub fn is_busy(&self) -> bool {
        let waiting = self.waiting.as_ref();
        waiting.is_some_and(|waiting| !waiting.is_empty() || self.at_disk > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::Geometry;
    use crate::geometry::tests::geometry;

    /// Pieces of one byte
    struct Pieces {
        geometry: Geometry,
        stores: Stores,
    }

    impl Pieces {
        fn new(max_at_once: NonZeroUsize) -> Self {
            Self {
                geometry: geometry(1, 100, &[100]),
                stores: Stores::new(max_at_once),
            }
        }

        fn add(&mut self, piece: usize) {
            let data = vec![vec![piece as u8].into()].into();
            self.stores.add(self.geometry.piece(piece).unwrap(), data);
        }

        /// The number of the next piece for the disk
        fn start(&mut self) -> Option<usize> {
            let (piece, data) = self.stores.start()?;
            let piece = usize::from(piece);
            assert_eq!(data, vec![vec![piece as u8].into()].into());
            Some(piece)
        }
    }

    const TWO: NonZeroUsize = NonZeroUsize::new(2).unwrap();

    #[test]
    fn only_so_many_are_at_the_disk() {
        let mut pieces = Pieces::new(TWO);
        for piece in 0..3 {
            pieces.add(piece);
        }
        assert_eq!(pieces.start(), Some(0));
        assert_eq!(pieces.start(), Some(1));
        assert_eq!(pieces.start(), None);

        pieces.stores.ended();
        assert_eq!(pieces.start(), Some(2));
        assert_eq!(pieces.start(), None);
    }

    #[test]
    fn they_go_in_the_order_in_which_they_came() {
        let mut pieces = Pieces::new(NonZeroUsize::MIN);
        for piece in [7, 3, 5] {
            pieces.add(piece);
        }
        assert_eq!(pieces.start(), Some(7));
        pieces.add(1);
        for piece in [3, 5, 1] {
            pieces.stores.ended();
            assert_eq!(pieces.start(), Some(piece));
        }
    }

    #[test]
    fn without_a_limit_all_go_at_once() {
        let mut pieces = Pieces::new(NonZeroUsize::MAX);
        for piece in 0..100 {
            pieces.add(piece);
        }
        for piece in 0..100 {
            assert_eq!(pieces.start(), Some(piece));
        }
        assert_eq!(pieces.start(), None);
    }

    #[test]
    fn it_is_busy_until_the_disk_has_answered_for_all() {
        let mut pieces = Pieces::new(NonZeroUsize::MIN);
        assert!(!pieces.stores.is_busy());
        pieces.add(0);
        assert!(pieces.stores.is_busy());
        pieces.start();
        assert!(pieces.stores.is_busy());
        pieces.stores.ended();
        assert!(!pieces.stores.is_busy());
    }

    #[test]
    fn once_it_gave_up_no_piece_goes_to_the_disk() {
        let mut pieces = Pieces::new(TWO);
        for piece in 0..3 {
            pieces.add(piece);
        }
        pieces.start();

        pieces.stores.give_up();
        assert_eq!(pieces.start(), None);
        assert!(!pieces.stores.is_busy());
        pieces.add(3);
        assert_eq!(pieces.start(), None);
        assert!(!pieces.stores.is_busy());

        // The one that the disk had
        pieces.stores.ended();
        assert!(!pieces.stores.is_busy());
    }
}
