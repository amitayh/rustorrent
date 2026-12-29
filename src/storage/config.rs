use std::num::NonZeroUsize;
use std::thread::available_parallelism;

/// How to use the disk.
#[derive(Debug, Clone)]
pub struct StorageConfig {
    /// The most pieces that are verified and written to disk at the same time.
    /// `NonZeroUsize::MAX` means no limit.
    pub max_concurrent_stores: NonZeroUsize,
    /// The most bytes one write takes, but at least a block. `usize::MAX` means one
    /// write for each piece.
    pub write_size: usize,
    /// How much of a piece is read at once to hash it, when the client starts.
    /// `NonZeroUsize::MAX` means all of it.
    pub read_size: NonZeroUsize,
    /// How many threads hash the files when the client starts. There are never more
    /// than pieces, but with `NonZeroUsize::MAX` that can still be thousands.
    pub check_threads: NonZeroUsize,
}

impl Default for StorageConfig {
    fn default() -> Self {
        // Hashing keeps a core busy, so more at a time gains nothing
        let cores = available_parallelism().unwrap_or(NonZeroUsize::MIN);
        Self {
            max_concurrent_stores: cores,
            // One write per block is several times slower when many threads write at
            // once, and one per piece copies the whole piece
            write_size: 512 * 1024,
            read_size: const { NonZeroUsize::new(256 * 1024).unwrap() },
            check_threads: cores,
        }
    }
}
