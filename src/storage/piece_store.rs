use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::Result;
use sha1::Digest;
use tokio_util::bytes::Bytes;

use crate::core::Sha1;
use crate::geometry::{ByteRange, Geometry, PieceIndex, PieceSet};
use crate::metainfo::Info;
use crate::piece_data::PieceData;
use crate::storage::config::StorageConfig;
use crate::storage::{Contents, TorrentFiles};

/// The torrent's pieces on disk.
///
/// Every call blocks the thread until the disk is done. Calls can run at the
/// same time, as long as no two of them store the same piece.
pub struct PieceStore {
    files: TorrentFiles,
    geometry: Arc<Geometry>,
    /// The hash of each piece, from the metainfo
    piece_hashes: Vec<Sha1>,
    config: StorageConfig,
}

/// What [`PieceStore::store`] did with a piece.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The piece matches its hash and is on disk
    Stored,
    /// The piece doesn't match its hash, and nothing was written
    Corrupt,
}

impl PieceStore {
    /// Opens the torrent's files under `folder`, and finds the pieces that are
    /// already there by hashing them. Files that are missing are created.
    ///
    /// `geometry` must be made from the same `info`.
    pub fn open(
        info: Info,
        geometry: Arc<Geometry>,
        folder: &Path,
        config: StorageConfig,
    ) -> Result<(Self, PieceSet)> {
        let (files, contents) = TorrentFiles::open_or_create(&info, folder)?;
        let store = Self {
            files,
            geometry,
            piece_hashes: info.piece_hashes,
            config,
        };
        let have = match contents {
            Contents::New => store.geometry.no_pieces(),
            Contents::Existing => store.find_valid_pieces()?,
        };
        Ok((store, have))
    }

    /// Writes `piece` to disk, if `data` matches its hash.
    pub fn store(&self, piece: PieceIndex, data: &PieceData) -> io::Result<Verdict> {
        let mut hasher = sha1::Sha1::new();
        for data in data.blocks() {
            hasher.update(data);
        }
        if Sha1(hasher.finalize().into()) != self.piece_hashes[usize::from(piece)] {
            return Ok(Verdict::Corrupt);
        }

        let mut position = self.geometry.piece_position(piece);
        let write_size = self.config.write_size;
        let mut buffer = Vec::with_capacity(write_size.min(self.geometry.piece_size(piece)));
        for data in data.blocks() {
            if buffer.len() + data.len() > write_size {
                self.files.write_at(&buffer, position)?;
                position += buffer.len() as u64;
                buffer.clear();
            }
            buffer.extend_from_slice(data);
        }
        self.files.write_at(&buffer, position)?;
        Ok(Verdict::Stored)
    }

    /// Reads part of a piece from disk. Doesn't check that we have the piece.
    pub fn read(&self, range: ByteRange) -> io::Result<Bytes> {
        let mut data = vec![0; range.length()];
        self.files
            .read_at(&mut data, self.geometry.position(range))?;
        Ok(data.into())
    }

    /// Hashes every piece on disk, on several threads.
    fn find_valid_pieces(&self) -> io::Result<PieceSet> {
        let total_pieces = self.geometry.total_pieces();
        let threads = self.config.check_threads.get().min(total_pieces);
        // A thread takes the next piece whenever it is done with one, so a slow
        // thread holds up only the piece it has
        let next = AtomicUsize::new(0);
        let valid = std::thread::scope(|scope| {
            let threads: Vec<_> = (0..threads)
                .map(|_| scope.spawn(|| self.check_pieces(&next)))
                .collect();
            threads
                .into_iter()
                .map(|thread| thread.join().expect("hashing doesn't panic"))
                .collect::<io::Result<Vec<_>>>()
        })?;

        let mut have = self.geometry.no_pieces();
        for piece in valid.into_iter().flatten() {
            have.insert(piece);
        }
        Ok(have)
    }

    /// Takes pieces from `next` until there are none left. Returns the ones
    /// that match their hash.
    fn check_pieces(&self, next: &AtomicUsize) -> io::Result<Vec<PieceIndex>> {
        let first = self.geometry.piece(0).expect("a torrent has a piece");
        // No piece is longer than the first
        let longest = self.geometry.piece_size(first);
        let mut buffer = vec![0; self.config.read_size.get().min(longest)];
        let mut valid = Vec::new();
        while let Some(piece) = self.geometry.piece(next.fetch_add(1, Ordering::Relaxed)) {
            let hash = self.hash_on_disk(piece, &mut buffer).inspect_err(|_| {
                // Leave nothing for the other threads, so that they stop too
                next.store(self.geometry.total_pieces(), Ordering::Relaxed);
            })?;
            if hash == self.piece_hashes[usize::from(piece)] {
                valid.push(piece);
            }
        }
        Ok(valid)
    }

    /// Hashes `piece` as it is on disk, one `buffer` at a time.
    fn hash_on_disk(&self, piece: PieceIndex, buffer: &mut [u8]) -> io::Result<Sha1> {
        let mut hasher = sha1::Sha1::new();
        let mut position = self.geometry.piece_position(piece);
        let mut left = self.geometry.piece_size(piece);
        while left > 0 {
            let length = left.min(buffer.len());
            let part = &mut buffer[..length];
            self.files.read_at(part, position)?;
            hasher.update(part);
            position += length as u64;
            left -= length;
        }
        Ok(Sha1(hasher.finalize().into()))
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{File, Permissions};
    use std::num::NonZeroUsize;
    use std::os::unix::fs::{FileExt, PermissionsExt};
    use std::path::PathBuf;

    use super::*;
    use crate::fixtures::{ALICE, TempDir, alice, test_metainfo, three_files};
    use crate::geometry::BLOCK_SIZE;
    use crate::message::WireRange;
    use crate::metainfo::{FileEntry, Visibility};

    const PIECE_LENGTH: usize = 32 * 1024;
    const ALL_PIECES: [usize; 6] = [0, 1, 2, 3, 4, 5];

    /// One file, with a piece length of our choice
    fn one_file(data: &[u8], piece_length: usize) -> Info {
        Info {
            info_hash: Sha1([0; 20]),
            piece_length,
            piece_hashes: data
                .chunks(piece_length)
                .map(|piece| Sha1(sha1::Sha1::digest(piece).into()))
                .collect(),
            files: vec![FileEntry {
                path: ALICE.into(),
                size: data.len(),
                md5sum: None,
            }],
            visibility: Visibility::Public,
        }
    }

    /// A store as it was opened
    struct Opened {
        store: PieceStore,
        geometry: Arc<Geometry>,
        have: Vec<usize>,
    }

    fn open(info: &Info, folder: &Path) -> Opened {
        open_with(info, folder, StorageConfig::default())
    }

    fn open_with(info: &Info, folder: &Path, config: StorageConfig) -> Opened {
        let geometry = Arc::new(Geometry::new(info).unwrap());
        let (store, have) =
            PieceStore::open(info.clone(), Arc::clone(&geometry), folder, config).unwrap();
        Opened {
            store,
            geometry,
            have: have.iter().map(usize::from).collect(),
        }
    }

    impl Opened {
        /// Stores the piece at `index`, with the bytes that `source` has there
        fn store(&self, index: usize, source: &[u8]) -> io::Result<Verdict> {
            let piece = self.geometry.piece(index).unwrap();
            let start = self.geometry.piece_position(piece) as usize;
            let data = source[start..start + self.geometry.piece_size(piece)]
                .chunks(BLOCK_SIZE as usize)
                .map(Bytes::copy_from_slice)
                .collect::<Vec<_>>();
            self.store.store(piece, &data.into())
        }

        fn read(&self, piece: usize, offset: usize, length: usize) -> io::Result<Bytes> {
            let range = WireRange::new(piece, offset, length);
            self.store.read(self.geometry.check_range(range).unwrap())
        }
    }

    /// A folder with one file, holding `contents`
    fn folder_with(name: &str, contents: &[u8]) -> (TempDir, PathBuf) {
        let folder = TempDir::new(name);
        let path = folder.path().join(ALICE);
        std::fs::write(&path, contents).unwrap();
        (folder, path)
    }

    #[test]
    fn new_files_have_no_pieces() {
        let folder = TempDir::new("store-new");
        let have = open(&test_metainfo().info, folder.path()).have;
        assert_eq!(have, [0; 0]);
        let contents = std::fs::read(folder.path().join(ALICE)).unwrap();
        assert_eq!(contents, vec![0; 170_597]);
    }

    /// Zeros can be real data. Files made just now are not checked for it, and
    /// ones that were there are.
    #[test]
    fn only_existing_files_are_hashed() {
        let zeros = [0; 100];
        let info = one_file(&zeros, 40);
        let folder = TempDir::new("store-zeros");
        assert_eq!(open(&info, folder.path()).have, [0; 0]);
        assert_eq!(open(&info, folder.path()).have, [0, 1, 2]);
    }

    #[test]
    fn a_finished_download_has_all_pieces_and_stays_the_same() {
        let (folder, path) = folder_with("store-finished", &alice());
        let modified = || std::fs::metadata(&path).unwrap().modified().unwrap();
        let before = modified();
        let have = open(&test_metainfo().info, folder.path()).have;
        assert_eq!(have, ALL_PIECES);
        assert!(std::fs::read(&path).unwrap() == alice(), "file has changed");
        assert_eq!(modified(), before);
    }

    #[test]
    fn a_damaged_byte_costs_only_its_piece() {
        for offset in [0, PIECE_LENGTH / 2, PIECE_LENGTH - 1] {
            let mut contents = alice();
            contents[2 * PIECE_LENGTH + offset] ^= 1;
            let (folder, _) = folder_with("store-damaged", &contents);
            let have = open(&test_metainfo().info, folder.path()).have;
            assert_eq!(have, [0, 1, 3, 4, 5], "damaged at {offset}");
        }
    }

    /// The files of a download have their full size from the start
    #[test]
    fn an_interrupted_download_keeps_the_pieces_it_has() {
        let folder = TempDir::new("store-interrupted");
        for info in [test_metainfo().info, three_files().info] {
            let first = open(&info, folder.path());
            for index in [1, 5] {
                assert_eq!(first.store(index, &alice()).unwrap(), Verdict::Stored);
            }
            drop(first);
            let have = open(&info, folder.path()).have;
            assert_eq!(have, [1, 5]);
        }
    }

    #[test]
    fn a_short_file_is_extended_and_keeps_its_pieces() {
        let (folder, path) = folder_with("store-short", &alice()[..70_000]);
        let have = open(&test_metainfo().info, folder.path()).have;
        assert_eq!(have, [0, 1]);
        let contents = std::fs::read(&path).unwrap();
        assert_eq!(contents.len(), 170_597);
        assert!(contents[..70_000] == alice()[..70_000], "file has changed");
    }

    #[test]
    fn a_larger_file_is_refused_and_left_as_it_was() {
        let mut contents = alice();
        contents.push(b'!');
        let (folder, path) = folder_with("store-larger", &contents);
        let info = test_metainfo().info;
        let geometry = Arc::new(Geometry::new(&info).unwrap());
        let config = StorageConfig::default();
        assert!(PieceStore::open(info, geometry, folder.path(), config).is_err());
        assert!(
            std::fs::read(&path).unwrap() == contents,
            "file has changed"
        );
    }

    #[test]
    fn a_missing_file_costs_only_the_pieces_in_it() {
        let folder = TempDir::new("store-missing");
        let info = three_files().info;
        let first = open(&info, folder.path());
        for index in ALL_PIECES {
            first.store(index, &alice()).unwrap();
        }
        std::fs::remove_file(folder.path().join("alice/part3.txt")).unwrap();
        let have = open(&info, folder.path()).have;
        assert_eq!(have, [0, 1, 2, 3]);
    }

    #[test]
    fn stores_and_reads_across_files() {
        let folder = TempDir::new("store-files");
        let pieces = open(&three_files().info, folder.path());
        let source = alice();
        for index in ALL_PIECES.into_iter().rev() {
            assert_eq!(pieces.store(index, &source).unwrap(), Verdict::Stored);
        }

        let on_disk = |name: &str| std::fs::read(folder.path().join("alice").join(name)).unwrap();
        assert!(on_disk("part1.txt") == source[..40_000]);
        assert!(on_disk("chapters/part2.txt") == source[40_000..140_000]);
        assert!(on_disk("part3.txt") == source[140_000..]);

        // The first file ends 7232 bytes into piece 1
        assert_eq!(pieces.read(1, 7230, 4).unwrap(), source[39_998..40_002]);
        assert_eq!(
            pieces.read(1, 0, PIECE_LENGTH).unwrap(),
            source[32_768..65_536]
        );
        assert_eq!(pieces.read(5, 6756, 1).unwrap(), source[170_596..]);
    }

    #[test]
    fn a_corrupt_piece_is_not_written() {
        let (folder, path) = folder_with("store-corrupt", &[7; 170_597]);
        let pieces = open(&test_metainfo().info, folder.path());
        let mut wrong = alice();
        // In the last block of the piece
        wrong[2 * PIECE_LENGTH - 1] ^= 1;
        assert_eq!(pieces.store(1, &wrong).unwrap(), Verdict::Corrupt);
        assert!(std::fs::read(&path).unwrap() == [7; 170_597]);

        assert_eq!(pieces.store(1, &alice()).unwrap(), Verdict::Stored);
        let contents = std::fs::read(&path).unwrap();
        assert!(contents[..PIECE_LENGTH] == [7; PIECE_LENGTH]);
        assert!(
            contents[PIECE_LENGTH..2 * PIECE_LENGTH] == alice()[PIECE_LENGTH..2 * PIECE_LENGTH]
        );
        assert!(contents[2 * PIECE_LENGTH..] == [7; 170_597 - 2 * PIECE_LENGTH]);
    }

    /// Long pieces take several writes to store, and several reads to hash
    #[test]
    fn stores_and_finds_long_pieces() {
        // Not a multiple of the size of a block, a write or a read
        let piece_length = 2 * StorageConfig::default().write_size + 5000;
        let source: Vec<u8> = (0..2 * piece_length + 100_000)
            .map(|index| (index * index / 1000) as u8)
            .collect();
        let info = one_file(&source, piece_length);
        let folder = TempDir::new("store-long");
        let pieces = open(&info, folder.path());
        for index in [2, 0, 1] {
            assert_eq!(pieces.store(index, &source).unwrap(), Verdict::Stored);
        }
        assert!(std::fs::read(folder.path().join(ALICE)).unwrap() == source);
        assert_eq!(open(&info, folder.path()).have, [0, 1, 2]);
    }

    #[test]
    fn stores_and_finds_the_pieces_whatever_the_config() {
        let info = three_files().info;
        for (write_size, read_size, check_threads) in [
            (0, 1, 1),
            (20_000, 20_000, 2),
            (usize::MAX, usize::MAX, usize::MAX),
        ] {
            let non_zero = |size| NonZeroUsize::new(size).unwrap();
            let config = StorageConfig {
                write_size,
                read_size: non_zero(read_size),
                check_threads: non_zero(check_threads),
                ..StorageConfig::default()
            };
            let folder = TempDir::new("store-config");
            let pieces = open_with(&info, folder.path(), config.clone());
            for index in [5, 0, 1, 3] {
                assert_eq!(pieces.store(index, &alice()).unwrap(), Verdict::Stored);
            }
            let have = open_with(&info, folder.path(), config.clone()).have;
            assert_eq!(have, [0, 1, 3, 5], "with {config:?}");
        }
    }

    #[test]
    fn finds_each_of_many_pieces() {
        let source: Vec<u8> = (0..50_000_u32).flat_map(u32::to_le_bytes).collect();
        let info = one_file(&source, 64);
        let (folder, path) = folder_with("store-many", &source);
        let file = File::options().write(true).open(path).unwrap();
        for index in (0..3125).step_by(7) {
            file.write_all_at(&[0xff], index * 64 + 63).unwrap();
        }
        let expected: Vec<usize> = (0..3125).filter(|index| index % 7 != 0).collect();
        assert_eq!(open(&info, folder.path()).have, expected);
    }

    #[test]
    fn stores_and_reads_at_the_same_time() {
        let folder = TempDir::new("store-parallel");
        let pieces = open(&three_files().info, folder.path());
        let source = alice();
        pieces.store(0, &source).unwrap();
        std::thread::scope(|scope| {
            for index in 1..6 {
                let (pieces, source) = (&pieces, &source);
                scope.spawn(move || {
                    assert_eq!(pieces.store(index, source).unwrap(), Verdict::Stored);
                });
            }
            for _ in 0..100 {
                assert_eq!(pieces.read(0, 100, 16_384).unwrap(), source[100..16_484]);
            }
        });
        assert_eq!(open(&three_files().info, folder.path()).have, ALL_PIECES);
    }

    #[test]
    fn a_read_only_download_is_opened_to_read() {
        let mut contents = alice();
        contents[0] ^= 1;
        for (contents, expected) in [(alice(), &ALL_PIECES[..]), (contents, &ALL_PIECES[1..])] {
            let (folder, path) = folder_with("store-read-only", &contents);
            std::fs::set_permissions(&path, Permissions::from_mode(0o444)).unwrap();
            let pieces = open(&test_metainfo().info, folder.path());
            assert_eq!(pieces.have, expected);
            assert_eq!(pieces.read(5, 0, 10).unwrap(), contents[163_840..163_850]);

            assert!(pieces.store(0, &alice()).is_err());
            assert!(
                std::fs::read(&path).unwrap() == contents,
                "file has changed"
            );
        }
    }

    /// The disk can change under us, and that is not a corrupt piece
    #[test]
    fn a_file_that_became_shorter_fails_to_read() {
        let (folder, path) = folder_with("store-shrunk", &alice());
        let pieces = open(&test_metainfo().info, folder.path());
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_len(40_000)
            .unwrap();
        let err = pieces.read(1, 0, PIECE_LENGTH).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }
}
