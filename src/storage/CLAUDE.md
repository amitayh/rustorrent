# Storage (`src/storage/`)

- **PieceStore** (`storage/piece_store.rs`): Finds the valid pieces at start by hashing the files, writes pieces that match their SHA-1, and reads blocks to upload. Its calls block the thread
- **TorrentFiles** (`storage/torrent_files.rs`): The torrent's files as one range of bytes, across file boundaries. Missing files are created and short ones extended (sparse); one that is too long is an error, and is never cut

## Configuration

`StorageConfig` in `storage/config.rs`, as `Config::storage`:
- `write_size`: The most bytes one write takes, but at least a block (default: 512 KiB)
- `read_size`: How much of a piece is read at once to hash it at start (default: 256 KiB)
- `check_threads`: How many threads hash the files at start (default: one per core)
