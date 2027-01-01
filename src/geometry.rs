//! Which piece, which block, which range of bytes.
//!
//! Numbers from a peer or a `.torrent` file are checked here once, by
//! [`Geometry`]. The types it hands out can only name what the torrent has.

use std::fmt;
use std::num::NonZeroU32;

use anyhow::{Result, anyhow};
use bit_set::BitSet;

use crate::message::WireRange;
use crate::metainfo::Info;

/// The size of every block, except that the last one of a piece may be shorter.
pub const BLOCK_SIZE: u32 = 16 * 1024;

/// The longest range a peer may ask for. Clients normally ask for one block.
const MAX_RANGE_LENGTH: u32 = 128 * 1024;

/// A piece of the torrent. Only [`Geometry`] makes these, so it always exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PieceIndex(u32);

impl From<PieceIndex> for usize {
    fn from(piece: PieceIndex) -> Self {
        piece.0 as usize
    }
}

impl From<PieceIndex> for u32 {
    fn from(piece: PieceIndex) -> Self {
        piece.0
    }
}

impl fmt::Display for PieceIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// A block we download. Ordered by piece, then by place in the piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct BlockId {
    piece: PieceIndex,
    index: u32,
}

impl BlockId {
    pub fn piece(self) -> PieceIndex {
        self.piece
    }

    /// Which block of its piece this is, from 0.
    pub fn index(self) -> usize {
        self.index as usize
    }
}

/// What a peer asks for: bytes inside one piece, not always a block of ours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ByteRange {
    piece: PieceIndex,
    offset: u32,
    length: NonZeroU32,
}

impl ByteRange {
    pub fn piece(self) -> PieceIndex {
        self.piece
    }

    /// Where the range starts in its piece. [`Geometry::position`] is where it
    /// starts in the torrent.
    pub fn offset(self) -> u32 {
        self.offset
    }

    pub fn length(self) -> usize {
        self.length.get() as usize
    }
}

/// Some of the torrent's pieces: the ones we have, or the ones a peer has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PieceSet {
    /// Takes as many bytes as the torrent's bitfield, and its spare bits are unset
    bits: BitSet,
}

impl PieceSet {
    /// Returns `true` if `piece` was not in the set before.
    pub fn insert(&mut self, piece: PieceIndex) -> bool {
        self.bits.insert(piece.into())
    }

    pub fn contains(&self, piece: PieceIndex) -> bool {
        self.bits.contains(piece.into())
    }

    /// How many pieces are in the set, not how many the torrent has.
    pub fn len(&self) -> usize {
        self.bits.len()
    }

    pub fn is_empty(&self) -> bool {
        self.bits.is_empty()
    }

    /// Returns `true` if `other` has every piece of this set.
    pub fn is_subset(&self, other: &PieceSet) -> bool {
        self.bits.is_subset(&other.bits)
    }

    /// The pieces in the set, lowest first.
    pub fn iter(&self) -> impl Iterator<Item = PieceIndex> {
        self.bits.iter().map(|index| PieceIndex(index as u32))
    }

    /// The pieces that are in this set but not in `other`, lowest first.
    pub fn difference<'a>(&'a self, other: &'a PieceSet) -> impl Iterator<Item = PieceIndex> + 'a {
        self.bits
            .difference(&other.bits)
            .map(|index| PieceIndex(index as u32))
    }
}

/// The payload of a bitfield message: a bit for each piece of the torrent,
/// rounded up to whole bytes, with the spare bits unset.
impl From<PieceSet> for BitSet {
    fn from(pieces: PieceSet) -> Self {
        pieces.bits
    }
}

/// How the torrent's bytes are divided into pieces and blocks.
#[derive(Debug, Clone)]
pub struct Geometry {
    /// More than 0, and exactly enough for `total_pieces`
    total_size: u64,
    /// The size of every piece but the last, which may be smaller
    piece_length: NonZeroU32,
    total_pieces: u32,
}

impl Geometry {
    /// Fails if the sizes in `info` don't add up to a torrent we can download.
    pub fn new(info: &Info) -> Result<Self> {
        let piece_length = u32::try_from(info.piece_length)
            .ok()
            .and_then(NonZeroU32::new)
            .ok_or_else(|| anyhow!("invalid piece length {}", info.piece_length))?;
        // Not `Info::total_size`, which can't overflow only because parsing checked it.
        // An `Info` can also be made without parsing.
        let total_size = info
            .files
            .iter()
            .try_fold(0u64, |sum, file| sum.checked_add(file.size as u64))
            .ok_or_else(|| anyhow!("the total size of the files is too large"))?;
        if total_size == 0 {
            return Err(anyhow!("the torrent is empty"));
        }
        let expected_pieces = total_size.div_ceil(piece_length.get().into());
        if info.piece_hashes.len() as u64 != expected_pieces {
            return Err(anyhow!(
                "{} piece hashes, but {total_size} bytes make {expected_pieces} pieces of {piece_length}",
                info.piece_hashes.len(),
            ));
        }
        let total_pieces = u32::try_from(expected_pieces)
            .map_err(|_| anyhow!("too many pieces: {expected_pieces}"))?;
        Ok(Self {
            total_size,
            piece_length,
            total_pieces,
        })
    }

    pub fn piece(&self, index: usize) -> Option<PieceIndex> {
        u32::try_from(index)
            .ok()
            .filter(|index| *index < self.total_pieces)
            .map(PieceIndex)
    }

    pub fn total_pieces(&self) -> usize {
        self.total_pieces as usize
    }

    /// All the torrent's pieces, in order.
    pub fn pieces(&self) -> impl Iterator<Item = PieceIndex> {
        (0..self.total_pieces).map(PieceIndex)
    }

    pub fn no_pieces(&self) -> PieceSet {
        PieceSet {
            bits: BitSet::with_capacity(self.total_pieces()),
        }
    }

    /// The pieces in a peer's bitfield. Gives `bits` back if it is of the wrong
    /// length or has a spare bit set.
    pub fn piece_set(&self, bits: BitSet) -> Result<PieceSet, BitSet> {
        let total_pieces = self.total_pieces();
        let total_bits = bits.get_ref().len();
        if total_bits.div_ceil(8) != total_pieces.div_ceil(8) {
            return Err(bits);
        }
        if (total_pieces..total_bits).any(|spare| bits.contains(spare)) {
            return Err(bits);
        }
        Ok(PieceSet { bits })
    }

    /// The real size of `piece`: the piece length, or less for the last piece.
    pub fn piece_size(&self, piece: PieceIndex) -> usize {
        let left = self.total_size - self.piece_position(piece);
        left.min(self.piece_length.get().into()) as usize
    }

    /// The real size of `block`: [`BLOCK_SIZE`], or less for the last block of a piece.
    pub fn block_size(&self, block: BlockId) -> usize {
        let left = self.piece_size(block.piece) - block.index() * BLOCK_SIZE as usize;
        left.min(BLOCK_SIZE as usize)
    }

    /// The blocks of `piece`, in order.
    pub fn blocks(&self, piece: PieceIndex) -> impl Iterator<Item = BlockId> {
        (0..self.total_blocks(piece)).map(move |index| BlockId { piece, index })
    }

    /// The block at `range`. `None` unless the range is exactly one block.
    pub fn block_at(&self, range: WireRange) -> Option<BlockId> {
        let piece = self.piece(range.piece as usize)?;
        let index = range.offset / BLOCK_SIZE;
        if index >= self.total_blocks(piece) {
            return None;
        }
        let block = BlockId { piece, index };
        (self.wire_range(block) == range).then_some(block)
    }

    /// The range of bytes a peer asks for. `None` if it is empty, longer than
    /// 128 KiB, or not inside one piece.
    pub fn check_range(&self, range: WireRange) -> Option<ByteRange> {
        let piece = self.piece(range.piece as usize)?;
        let end = range.offset.checked_add(range.length)?;
        if range.length > MAX_RANGE_LENGTH || end as usize > self.piece_size(piece) {
            return None;
        }
        Some(ByteRange {
            piece,
            offset: range.offset,
            length: NonZeroU32::new(range.length)?,
        })
    }

    /// Where `block` is, as sent to a peer.
    pub fn wire_range(&self, block: BlockId) -> WireRange {
        let offset = block.index * BLOCK_SIZE;
        // At most `BLOCK_SIZE`
        let length = self.block_size(block) as u32;
        WireRange::new(block.piece.into(), offset, length)
    }

    /// Where `range` starts in the whole torrent.
    pub fn position(&self, range: ByteRange) -> u64 {
        self.piece_position(range.piece) + u64::from(range.offset)
    }

    /// The length of the longest message a peer may send, without its length
    /// prefix: a block, or the bitfield if the torrent has very many pieces.
    pub fn max_message_size(&self) -> usize {
        let block = 1 + 8 + BLOCK_SIZE as usize;
        let bitfield = 1 + self.total_pieces().div_ceil(8);
        block.max(bitfield)
    }

    /// Where `piece` starts in the whole torrent. Always less than `total_size`.
    pub fn piece_position(&self, piece: PieceIndex) -> u64 {
        u64::from(piece.0) * u64::from(self.piece_length.get())
    }

    fn total_blocks(&self, piece: PieceIndex) -> u32 {
        self.piece_size(piece).div_ceil(BLOCK_SIZE as usize) as u32
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use crate::core::Sha1;
    use crate::fixtures::test_metainfo;
    use crate::metainfo::{FileEntry, Visibility};

    /// The Alice torrent: 170,597 bytes in 6 pieces of 32 KiB
    fn alice() -> Geometry {
        Geometry::new(&test_metainfo().info).unwrap()
    }

    fn info(piece_length: usize, total_pieces: usize, file_sizes: &[usize]) -> Info {
        Info {
            info_hash: Sha1([0; 20]),
            piece_length,
            piece_hashes: vec![Sha1([0; 20]); total_pieces],
            files: file_sizes
                .iter()
                .enumerate()
                .map(|(index, size)| FileEntry {
                    path: format!("t/{index}").into(),
                    size: *size,
                    md5sum: None,
                })
                .collect(),
            visibility: Visibility::Public,
        }
    }

    pub fn geometry(piece_length: usize, total_pieces: usize, file_sizes: &[usize]) -> Geometry {
        Geometry::new(&info(piece_length, total_pieces, file_sizes)).unwrap()
    }

    /// The set of the pieces at `indices`
    pub fn pieces_at(geometry: &Geometry, indices: &[usize]) -> PieceSet {
        let mut pieces = geometry.no_pieces();
        for index in indices {
            pieces.insert(geometry.piece(*index).unwrap());
        }
        pieces
    }

    /// The bytes a bitfield message carries for `pieces`
    fn bitfield(pieces: PieceSet) -> Vec<u8> {
        BitSet::from(pieces).get_ref().to_bytes()
    }

    fn indices(pieces: impl Iterator<Item = PieceIndex>) -> Vec<usize> {
        pieces.map(usize::from).collect()
    }

    #[test]
    fn last_piece_has_one_short_block() {
        let geometry = alice();
        let piece = geometry.piece(5).unwrap();
        assert_eq!(geometry.piece_size(piece), 6757);

        let blocks: Vec<_> = geometry.blocks(piece).collect();
        assert_eq!(blocks.len(), 1);
        let range = geometry.wire_range(blocks[0]);
        assert_eq!(range, WireRange::new(5, 0, 6757));

        let range = geometry.check_range(range).unwrap();
        assert_eq!(geometry.position(range), 163_840);
    }

    #[test]
    fn block_size_is_16_kib_but_for_the_last_block_of_a_piece() {
        let geometry = alice();
        let first = geometry.blocks(geometry.piece(0).unwrap()).next().unwrap();
        assert_eq!(geometry.block_size(first), 16_384);

        let last = geometry.blocks(geometry.piece(5).unwrap());
        let sizes: Vec<_> = last.map(|block| geometry.block_size(block)).collect();
        assert_eq!(sizes, [6757]);
    }

    #[test]
    fn pieces_and_their_blocks_cover_the_torrent() {
        let geometry = alice();
        assert_eq!(indices(geometry.pieces()), [0, 1, 2, 3, 4, 5]);

        let blocks: Vec<_> = geometry
            .pieces()
            .flat_map(|piece| geometry.blocks(piece))
            .collect();
        assert_eq!(blocks.len(), 11);

        let mut position = 0;
        for block in blocks {
            let range = geometry.check_range(geometry.wire_range(block)).unwrap();
            assert_eq!(geometry.position(range), position);
            position += range.length() as u64;
        }
        assert_eq!(position, 170_597);
    }

    #[test]
    fn total_size_is_the_sum_of_the_files() {
        let geometry = geometry(16, 3, &[20, 0, 21]);
        let last = geometry.piece(2).unwrap();
        assert_eq!(geometry.piece_size(last), 9);
    }

    #[test]
    fn positions_go_past_4_gib() {
        let geometry = geometry(1 << 31, 4, &[4 << 31]);
        let range = geometry.check_range(WireRange::new(3, 5, 1)).unwrap();
        assert_eq!(geometry.position(range), (3 << 31) + 5);
    }

    #[test]
    fn new_rejects_sizes_that_do_not_add_up() {
        let too_long = u32::MAX as usize + 1;
        for (info, reason) in [
            (info(0, 1, &[1]), "piece length of zero"),
            (info(too_long, 1, &[1]), "piece length above u32::MAX"),
            (info(16, 1, &[17]), "too few pieces"),
            (info(16, 3, &[17]), "too many pieces"),
            (info(16, 0, &[]), "no files"),
            (info(16, 0, &[0, 0]), "only empty files"),
            // Wraps to 1 byte, which is 1 piece
            (info(16, 1, &[usize::MAX, 2]), "sum that overflows"),
        ] {
            assert!(Geometry::new(&info).is_err(), "accepted {reason}");
        }
    }

    #[test]
    fn new_accepts_the_longest_piece_length() {
        let geometry = geometry(u32::MAX as usize, 2, &[u32::MAX as usize + 1]);
        let sizes: Vec<_> = geometry
            .pieces()
            .map(|piece| geometry.piece_size(piece))
            .collect();
        assert_eq!(sizes, [u32::MAX as usize, 1]);

        let last = geometry.blocks(geometry.piece(0).unwrap()).last().unwrap();
        assert_eq!(
            geometry.wire_range(last),
            WireRange::new(0, u32::MAX - BLOCK_SIZE + 1, BLOCK_SIZE - 1)
        );
    }

    #[test]
    fn piece_rejects_an_index_past_the_last() {
        let geometry = alice();
        assert!(geometry.piece(5).is_some());
        for index in [6, 1 << 32, usize::MAX] {
            assert_eq!(geometry.piece(index), None);
        }
    }

    #[test]
    fn block_at_finds_every_block() {
        let geometry = alice();
        for block in geometry.pieces().flat_map(|piece| geometry.blocks(piece)) {
            assert_eq!(geometry.block_at(geometry.wire_range(block)), Some(block));
        }
        let second = geometry.block_at(WireRange::new(3, 16_384, 16_384));
        let second = second.unwrap();
        assert_eq!(second.piece(), geometry.piece(3).unwrap());
        assert_eq!(second.index(), 1);
    }

    #[test]
    fn block_at_rejects_what_is_not_exactly_one_block() {
        let geometry = alice();
        for (piece, offset, length) in [
            (6, 0, 16_384),
            (0, 1, 16_384),
            (0, 0, 16_383),
            (0, 0, 16_385),
            (0, 0, 32_768),
            (0, 0, 0),
            // Just past the end of a piece
            (0, 32_768, 0),
            (0, 32_768, 16_384),
            // The last block is shorter
            (5, 0, 16_384),
            (u32::MAX, 0, 16_384),
            (0, u32::MAX, 16_384),
            (0, 0, u32::MAX),
            (0, u32::MAX, u32::MAX),
        ] {
            let range = WireRange::new(piece, offset, length);
            assert_eq!(geometry.block_at(range), None, "accepted {range:?}");
        }
    }

    #[test]
    fn check_range_accepts_any_range_inside_a_piece() {
        let geometry = alice();
        for (piece, offset, length) in [(0, 0, 32_768), (1, 100, 5), (5, 6756, 1)] {
            let range = geometry
                .check_range(WireRange::new(piece, offset, length))
                .unwrap();
            assert_eq!(u32::from(range.piece()), piece);
            assert_eq!(range.offset(), offset);
            assert_eq!(range.length(), length as usize);
            assert_eq!(geometry.position(range), u64::from(piece * 32_768 + offset));
        }
    }

    #[test]
    fn check_range_rejects_what_is_not_inside_a_piece() {
        let geometry = alice();
        for (piece, offset, length) in [
            (0, 0, 0),
            (6, 0, 1),
            (0, 32_768, 1),
            (0, 32_767, 2),
            (5, 6756, 2),
            (u32::MAX, 0, 1),
            (0, u32::MAX, 1),
            (0, 0, u32::MAX),
            (0, u32::MAX, u32::MAX),
        ] {
            let range = WireRange::new(piece, offset, length);
            assert_eq!(geometry.check_range(range), None, "accepted {range:?}");
        }
    }

    #[test]
    fn check_range_accepts_up_to_128_kib() {
        let geometry = geometry(1 << 20, 1, &[1 << 20]);
        let check = |length| geometry.check_range(WireRange::new(0, 0, length));
        assert!(check(131_072).is_some());
        assert_eq!(check(131_073), None);
    }

    #[test]
    fn piece_set_reads_a_bitfield() {
        let geometry = alice();
        let bytes = [0b1010_0100];
        let pieces = geometry.piece_set(BitSet::from_bytes(&bytes)).unwrap();
        assert_eq!(indices(pieces.iter()), [0, 2, 5]);
        assert_eq!(bitfield(pieces), bytes);
    }

    #[test]
    fn piece_set_rejects_a_set_spare_bit() {
        let geometry = alice();
        for bytes in [[0b1000_0010], [0b0000_0001]] {
            let bits = BitSet::from_bytes(&bytes);
            assert_eq!(geometry.piece_set(bits.clone()), Err(bits));
        }
    }

    #[test]
    fn piece_set_rejects_a_wrong_byte_count() {
        let geometry = alice();
        for bytes in [&[][..], &[0, 0]] {
            let bits = BitSet::from_bytes(bytes);
            assert_eq!(geometry.piece_set(bits.clone()), Err(bits));
        }
    }

    #[test]
    fn piece_set_needs_no_spare_bits() {
        let geometry = geometry(1, 8, &[8]);
        let pieces = geometry.piece_set(BitSet::from_bytes(&[0xff])).unwrap();
        assert_eq!(pieces.len(), geometry.pieces().count());
        let too_long = BitSet::from_bytes(&[0xff, 0]);
        assert_eq!(geometry.piece_set(too_long.clone()), Err(too_long));
    }

    #[test]
    fn bitfield_has_a_bit_for_each_piece_however_few_are_set() {
        assert_eq!(bitfield(alice().no_pieces()), [0]);
        assert_eq!(bitfield(geometry(1, 8, &[8]).no_pieces()), [0]);
        assert_eq!(bitfield(geometry(1, 9, &[9]).no_pieces()), [0, 0]);

        let geometry = alice();
        let mut pieces = geometry.no_pieces();
        pieces.insert(geometry.piece(5).unwrap());
        assert_eq!(bitfield(pieces), [0b0000_0100]);
    }

    #[test]
    fn insert_tells_new_pieces_from_known_ones() {
        let geometry = alice();
        let piece = geometry.piece(3).unwrap();
        let mut pieces = geometry.no_pieces();
        assert!(!pieces.contains(piece));
        assert!(pieces.is_empty());
        assert_eq!(pieces.len(), 0);

        assert!(pieces.insert(piece));
        assert!(!pieces.insert(piece));

        assert!(pieces.contains(piece));
        assert!(!pieces.contains(geometry.piece(2).unwrap()));
        assert!(!pieces.is_empty());
        assert_eq!(pieces.len(), 1);
    }

    #[test]
    fn subset_has_only_pieces_that_the_other_set_has() {
        let geometry = alice();
        let some = pieces_at(&geometry, &[0, 5]);
        let one_more = pieces_at(&geometry, &[0, 3, 5]);
        assert!(some.is_subset(&some));
        assert!(some.is_subset(&one_more));
        assert!(!one_more.is_subset(&some));
    }

    #[test]
    fn difference_is_what_only_the_first_set_has() {
        let geometry = alice();
        let theirs = geometry.piece_set(BitSet::from_bytes(&[0b1110_0100]));
        let ours = geometry.piece_set(BitSet::from_bytes(&[0b0101_0000]));
        let (theirs, ours) = (theirs.unwrap(), ours.unwrap());
        assert_eq!(indices(theirs.difference(&ours)), [0, 2, 5]);
        assert_eq!(indices(ours.difference(&theirs)), [3]);
    }

    #[test]
    fn a_set_we_fill_compares_with_a_received_one() {
        let geometry = geometry(1, 33, &[33]);
        // Holds 33 bits, and a received bitfield holds 40
        let ours = pieces_at(&geometry, &[0, 1, 32]);
        let received = |bytes| geometry.piece_set(BitSet::from_bytes(bytes)).unwrap();

        let theirs = received(&[0b1010_0000, 0, 0, 0, 0]);
        assert_eq!(indices(ours.difference(&theirs)), [1, 32]);
        assert_eq!(indices(theirs.difference(&ours)), [2]);
        assert!(!ours.is_subset(&theirs));
        assert!(!theirs.is_subset(&ours));
        assert_ne!(ours, theirs);

        let same = received(&[0b1100_0000, 0, 0, 0, 0b1000_0000]);
        assert_eq!(ours.difference(&same).count(), 0);
        assert_eq!(same.difference(&ours).count(), 0);
        assert!(ours.is_subset(&same));
        assert!(same.is_subset(&ours));
        assert_eq!(ours, same);
        assert_eq!(same, ours);

        let one_less = received(&[0b1100_0000, 0, 0, 0, 0]);
        assert!(one_less.is_subset(&ours));
        assert!(!ours.is_subset(&one_less));

        let one_more = received(&[0b1110_0000, 0, 0, 0, 0b1000_0000]);
        assert!(ours.is_subset(&one_more));
        assert!(!one_more.is_subset(&ours));
    }

    #[test]
    fn max_message_size_fits_a_block_and_the_bitfield() {
        assert_eq!(alice().max_message_size(), 16_393);
        let many_pieces = geometry(1, 200_000, &[200_000]);
        assert_eq!(many_pieces.max_message_size(), 25_001);
    }
}
