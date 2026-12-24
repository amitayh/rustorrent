use crate::{client::TorrentContext, message::WireRange};

/// The blocks of one piece, in order.
#[derive(Debug)]
pub struct BlockIter {
    block_size: usize,
    piece: usize,
    offset: usize,
    end: usize,
}

impl BlockIter {
    pub fn new(piece: usize, piece_size: usize, block_size: usize) -> Self {
        Self {
            block_size,
            piece,
            offset: 0,
            end: piece_size,
        }
    }

    pub fn for_piece(context: &TorrentContext, piece: usize) -> BlockIter {
        BlockIter::new(
            piece,
            context.metainfo.info.piece_size(piece),
            context.config.block_size.bytes() as usize,
        )
    }
}

impl Iterator for BlockIter {
    type Item = WireRange;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset < self.end {
            let block_size = self.block_size.min(self.end - self.offset);
            let block = WireRange::new(self.piece, self.offset, block_size);
            self.offset += block_size;
            Some(block)
        } else {
            None
        }
    }
}

impl ExactSizeIterator for BlockIter {
    /// The blocks not yet returned
    fn len(&self) -> usize {
        (self.end - self.offset).div_ceil(self.block_size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_piece_one_block() {
        let mut blocks = BlockIter::new(0, 1024, 1024);

        assert_eq!(blocks.len(), 1);
        assert_eq!(Some(WireRange::new(0, 0, 1024)), blocks.next());
        assert_eq!(None, blocks.next());
    }

    #[test]
    fn one_piece_multiple_blocks() {
        let mut blocks = BlockIter::new(0, 2048, 1024);

        assert_eq!(blocks.len(), 2);
        assert_eq!(Some(WireRange::new(0, 0, 1024)), blocks.next());
        assert_eq!(Some(WireRange::new(0, 1024, 1024)), blocks.next());
        assert_eq!(None, blocks.next());
    }

    #[test]
    fn uneven_block_sizes() {
        let mut blocks = BlockIter::new(0, 1066, 1024);

        assert_eq!(blocks.len(), 2);
        assert_eq!(Some(WireRange::new(0, 0, 1024)), blocks.next());
        assert_eq!(Some(WireRange::new(0, 1024, 42)), blocks.next());
        assert_eq!(None, blocks.next());
    }

    #[test]
    fn uneven_block_sizes_in_non_first_piece() {
        let mut blocks = BlockIter::new(1, 1066, 1024);

        assert_eq!(blocks.len(), 2);
        assert_eq!(Some(WireRange::new(1, 0, 1024)), blocks.next());
        assert_eq!(Some(WireRange::new(1, 1024, 42)), blocks.next());
        assert_eq!(None, blocks.next());
    }

    #[test]
    fn uneven_block_sizes_in_last_piece() {
        let mut blocks = BlockIter::new(1, 1024 * 3, 1024);

        assert_eq!(blocks.len(), 3);
        assert_eq!(Some(WireRange::new(1, 0, 1024)), blocks.next());
        assert_eq!(Some(WireRange::new(1, 1024, 1024)), blocks.next());
        assert_eq!(Some(WireRange::new(1, 2048, 1024)), blocks.next());
        assert_eq!(None, blocks.next());

        let mut blocks = BlockIter::new(2, 1024 * 2, 1024);

        assert_eq!(blocks.len(), 2);
        assert_eq!(Some(WireRange::new(2, 0, 1024)), blocks.next());
        assert_eq!(Some(WireRange::new(2, 1024, 1024)), blocks.next());
        assert_eq!(None, blocks.next());
    }

    #[test]
    fn len_counts_the_blocks_left() {
        let mut blocks = BlockIter::new(0, 1066, 1024);

        blocks.next();
        assert_eq!(blocks.len(), 1);
        blocks.next();
        assert_eq!(blocks.len(), 0);
    }

    #[test]
    fn real_world_example() {
        let mut blocks = BlockIter::new(5, 6760, 16384);

        assert_eq!(blocks.len(), 1);
        assert_eq!(Some(WireRange::new(5, 0, 6760)), blocks.next());
        assert_eq!(None, blocks.next());
    }
}
