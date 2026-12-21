use core::f64;

use sha1::Digest;

use crate::client::TorrentContext;
use crate::core::Sha1;
use crate::message::BlockData;

/// Collects downloaded blocks into whole pieces and checks each finished
/// piece against its SHA-1 from the metainfo.
pub struct PieceAssembler {
    block_size: usize,
    pieces: Vec<PartialPiece>,
}

impl PieceAssembler {
    pub fn new(context: &TorrentContext) -> Self {
        let info = &context.metainfo.info;
        let mut pieces = Vec::with_capacity(info.total_pieces());
        for (piece, sha1) in info.pieces.iter().enumerate() {
            let offset = info.piece_offset(piece) as u64;
            pieces.push(PartialPiece::new(piece, offset, sha1.clone(), context));
        }
        Self {
            block_size: context.config.block_size.bytes() as usize,
            pieces,
        }
    }

    pub fn add(&mut self, block_data: BlockData) -> Assembly {
        assert_eq!(block_data.offset % self.block_size, 0, "invalid offset");
        let piece = self
            .pieces
            .get_mut(block_data.piece)
            .expect("invalid piece");
        let block = block_data.offset / self.block_size;
        piece.add(block, block_data.data)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Assembly {
    Incomplete,
    HashMismatch,
    Complete { offset: u64, data: Vec<u8> },
}

struct PartialPiece {
    size: usize,
    offset: u64,
    sha1: Sha1,
    data: Vec<Option<Vec<u8>>>,
}

impl PartialPiece {
    fn new(piece: usize, offset: u64, sha1: Sha1, context: &TorrentContext) -> Self {
        let piece_size = context.metainfo.info.piece_size(piece);
        let block_size = context.config.block_size.bytes() as f64;
        let blocks = ((piece_size as f64) / block_size).ceil() as usize;
        let data = vec![None; blocks];
        Self {
            size: piece_size,
            offset,
            sha1,
            data,
        }
    }

    fn add(&mut self, block: usize, data: Vec<u8>) -> Assembly {
        let block_data = self.data.get_mut(block).expect("invalid block index");
        *block_data = Some(data);

        if self.data.iter().any(|block_data| block_data.is_none()) {
            return Assembly::Incomplete;
        }

        let mut hasher = sha1::Sha1::new();
        let mut piece_data = Vec::with_capacity(self.size);
        for block_data in self.data.iter_mut() {
            let block_data = block_data.take().expect("complete piece");
            hasher.update(&block_data);
            piece_data.extend(block_data);
        }
        let sha1 = Sha1(hasher.finalize().into());

        if self.sha1 == sha1 {
            Assembly::Complete {
                offset: self.offset,
                data: piece_data,
            }
        } else {
            Assembly::HashMismatch
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::client::tests::{test_config, test_metainfo};

    fn test_context() -> TorrentContext {
        let config = test_config("/tmp");
        let metainfo = test_metainfo();
        TorrentContext { config, metainfo }
    }

    #[test]
    fn piece_incomplete() {
        let context = test_context();
        let mut assembler = PieceAssembler::new(&context);

        assert_eq!(
            assembler.add(BlockData {
                piece: 0,
                offset: 0,
                data: vec![0; 4]
            }),
            Assembly::Incomplete
        );
    }

    /*
    #[test]
    fn piece_complete() {
        let mut assembler = PieceAssembler::new(
            &sizes(),
            vec![
                Sha1::from_hex("30c921e4aae2b54c45f25de2e89f35ec1ce24e14").unwrap(),
                Sha1([0; 20]),
            ],
        );

        assert_eq!(assembler.add(BlockData(0, 0, vec![0; 4])), Assembly::Incomplete);
        assert_eq!(
            assembler.add(BlockData(0, 4, vec![1; 4])),
            Assembly::Complete {
                offset: 0,
                data: vec![0, 0, 0, 0, 1, 1, 1, 1]
            }
        );
    }

    #[test]
    fn piece_complete_with_hash_mismatch() {
        let mut assembler = PieceAssembler::new(&sizes(), vec![Sha1([0; 20]), Sha1([0; 20])]);

        assert_eq!(assembler.add(BlockData(0, 0, vec![0; 4])), Assembly::Incomplete);
        assert_eq!(assembler.add(BlockData(0, 4, vec![0; 4])), Assembly::HashMismatch);
    }

    #[test]
    fn reset_piece_after_hash_mismatch() {
        let mut assembler = PieceAssembler::new(
            &sizes(),
            vec![
                Sha1::from_hex("05fe405753166f125559e7c9ac558654f107c7e9").unwrap(),
                Sha1([0; 20]),
            ],
        );

        // Invalid piece data
        assert_eq!(assembler.add(BlockData(0, 0, vec![1; 4])), Assembly::Incomplete);
        assert_eq!(assembler.add(BlockData(0, 4, vec![1; 4])), Assembly::HashMismatch);

        // Valid piece data
        assert_eq!(assembler.add(BlockData(0, 0, vec![0; 4])), Assembly::Incomplete);
        assert!(matches!(
            assembler.add(BlockData(0, 4, vec![0; 4])),
            Assembly::Complete { .. }
        ));
    }

    #[test]
    fn last_piece_has_fewer_blocks() {
        let sizes = Sizes::new(
            Size::from_bytes(24),
            Size::from_bytes(36),
            Size::from_bytes(8),
        );
        let mut assembler = PieceAssembler::new(
            &sizes,
            vec![
                Sha1::from_hex("d3399b7262fb56cb9ed053d68db9291c410839c4").unwrap(),
                Sha1::from_hex("2c513f149e737ec4063fc1d37aee9beabc4b4bbf").unwrap(),
            ],
        );

        assert_eq!(assembler.add(BlockData(0, 0, vec![0; 8])), Assembly::Incomplete);
        assert_eq!(assembler.add(BlockData(0, 8, vec![0; 8])), Assembly::Incomplete);
        assert!(matches!(
            assembler.add(BlockData(0, 16, vec![0; 8])),
            Assembly::Complete { .. }
        ));
        assert_eq!(assembler.add(BlockData(1, 0, vec![0; 8])), Assembly::Incomplete);
        assert!(matches!(
            assembler.add(BlockData(1, 8, vec![0; 4])),
            Assembly::Complete { offset: 24, .. }
        ));
    }

    #[test]
    fn add_blocks_out_of_order() {
        let sizes = Sizes::new(
            Size::from_bytes(6),
            Size::from_bytes(6),
            Size::from_bytes(2),
        );
        let mut assembler = PieceAssembler::new(
            &sizes,
            vec![Sha1::from_hex("20bb50f8b56e82fd951e14fd0476eee5e0fa26e4").unwrap()],
        );

        assert_eq!(assembler.add(BlockData(0, 0, vec![1; 2])), Assembly::Incomplete);
        assert_eq!(assembler.add(BlockData(0, 4, vec![3; 2])), Assembly::Incomplete);
        assert_eq!(
            assembler.add(BlockData(0, 2, vec![2; 2])),
            Assembly::Complete {
                offset: 0,
                data: vec![1, 1, 2, 2, 3, 3]
            }
        );
    }
    */
}
