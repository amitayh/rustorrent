use std::collections::HashMap;
use std::sync::Arc;

use bit_set::BitSet;
use sha1::Digest;

use crate::client::TorrentContext;
use crate::core::Sha1;
use crate::message::BlockData;

/// Collects downloaded blocks into whole pieces and checks each finished
/// piece against its SHA-1 from the metainfo. Keeps state only for the
/// pieces in progress.
pub struct PieceAssembler {
    context: Arc<TorrentContext>,
    pieces: HashMap<usize, PartialPiece>,
}

impl PieceAssembler {
    pub fn new(context: Arc<TorrentContext>) -> Self {
        Self {
            context,
            pieces: HashMap::new(),
        }
    }

    pub fn add(&mut self, block_data: BlockData) -> Assembly {
        let info = &self.context.metainfo.info;
        let block_size = self.context.config.block_size.bytes() as usize;
        let BlockData {
            piece: index,
            offset,
            data,
        } = block_data;
        assert_eq!(offset % block_size, 0, "invalid offset");
        let sha1 = info.pieces.get(index).expect("invalid piece");

        let piece = self.pieces.entry(index).or_insert_with(|| PartialPiece {
            data: vec![0; info.piece_size(index)],
            received: BitSet::new(),
        });
        let blocks = piece.data.len().div_ceil(block_size);
        let block = offset / block_size;
        assert!(block < blocks, "invalid block index");
        piece.received.insert(block);
        piece.data[offset..offset + data.len()].copy_from_slice(&data);
        if piece.received.len() < blocks {
            return Assembly::Incomplete;
        }

        // Whether it verifies or not, a re-download starts from scratch
        let data = self.pieces.remove(&index).expect("piece in progress").data;
        if Sha1(sha1::Sha1::digest(&data).into()) == *sha1 {
            Assembly::Complete {
                offset: info.piece_offset(index) as u64,
                data,
            }
        } else {
            Assembly::HashMismatch
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Assembly {
    Incomplete,
    HashMismatch,
    Complete { offset: u64, data: Vec<u8> },
}

/// A piece in progress: its data so far, and which of its blocks arrived.
struct PartialPiece {
    data: Vec<u8>,
    received: BitSet,
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::client::tests::create_context;

    fn block(piece: usize, offset: usize, data: &[u8]) -> BlockData {
        BlockData {
            piece,
            offset,
            data: data.to_vec(),
        }
    }

    #[test]
    fn piece_incomplete() {
        let mut assembler = PieceAssembler::new(Arc::new(create_context()));

        assert_eq!(assembler.add(block(0, 0, &[0; 4])), Assembly::Incomplete);
    }

    #[test]
    fn reset_piece_after_hash_mismatch() {
        let context = Arc::new(create_context());
        let block_size = context.config.block_size.bytes() as usize;
        let piece_size = context.metainfo.info.piece_size(0);
        let source = std::fs::read("assets/alice_in_wonderland.txt").unwrap();
        let piece = &source[..piece_size];
        let mut assembler = PieceAssembler::new(context);

        let garbage = vec![0xab; block_size];
        assert_eq!(assembler.add(block(0, 0, &garbage)), Assembly::Incomplete);
        assert_eq!(
            assembler.add(block(0, block_size, &garbage)),
            Assembly::HashMismatch
        );

        // Only the second block again: the first is not kept from before
        assert_eq!(
            assembler.add(block(0, block_size, &piece[block_size..])),
            Assembly::Incomplete
        );
        assert_eq!(
            assembler.add(block(0, 0, &piece[..block_size])),
            Assembly::Complete {
                offset: 0,
                data: piece.to_vec()
            }
        );
    }
}
