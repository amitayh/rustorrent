# File I/O Analysis and Improvement Plan

## Current State

### File Reading (`src/storage/reader.rs`)

`FileReader::read()` opens the file fresh on every call via `File::open()`. Each read seeks to `(piece * piece_size) + offset`, then calls `read_exact` for a single 16KB block. There is no buffering and no file handle reuse — every block request pays the cost of an `open()` syscall.

Multiple reads can run concurrently since `FileReader` is wrapped in `Arc` with no lock (line 81–83 in `executor.rs`). This is safe because each call opens its own file descriptor, but wasteful.

### File Writing (`src/storage/writer.rs`)

`FileWriter::write()` receives a `BlockData`, passes it to `Joiner::add()` for block accumulation and hash verification. Only when a full piece is assembled and verified does it open the file (`OpenOptions::new().write(true).truncate(false).open(...)`) and write the piece data via seek + `write_all` + `flush`.

The writer is wrapped in `Arc<Mutex<FileWriter>>` (line 43–46 in `executor.rs`), so all writes are serialized. This means `Joiner::add()` — including SHA-1 computation on piece completion — runs while holding the Mutex.

### Piece Hash Verification (`src/storage/joiner.rs`)

`Joiner` holds a `Vec<PieceState>`, one entry per piece. Each `PieceState` contains a `Vec<Option<Vec<u8>>>` — block slots that fill in as blocks arrive. When all slots are `Some`, the joiner:

1. Takes all block data (`.take()` sets slots back to `None`)
2. Computes SHA-1 over the concatenated data
3. Compares against the expected hash from the torrent metadata

On match → `Status::Complete { offset, data }`. On mismatch → `Status::Invalid`.

After a `Status::Invalid` result, all block slots have been `.take()`n and are `None` again, so the piece can be re-downloaded if the scheduler re-requests all its blocks.

### Concurrency (`src/command/executor.rs`)

- **Reads** (line 80–84): `tokio::spawn` with `Arc<FileReader>`, no lock — concurrent reads are fine.
- **Writes** (line 86–89): `tokio::spawn` with `Arc<Mutex<FileWriter>>` — all writes serialize on the Mutex.
- **Error handling**: Both read and write spawned tasks return `JoinHandle`s that are silently dropped. Any I/O errors (file not found, disk full, permission denied) go completely unnoticed.
- **Note on Tokio file I/O**: Despite using `tokio::fs::File`, the operations are not truly async. Tokio runs these on a blocking thread pool, which can cause thread pool exhaustion under high concurrency and latency spikes when the pool is saturated.

## Suggested Improvements

### 1. Reuse file handles

**Problem**: `FileReader::read()` calls `File::open()` on every 16KB block read. `FileWriter::write()` calls `OpenOptions::new().open()` on every completed piece.

**Solution**: Open the file once during construction and store the handle in the struct. Seek as needed before each read/write. This eliminates repeated `open()`/`close()` syscalls.

For the reader, since multiple reads run concurrently with separate `tokio::spawn` calls, a shared file handle would need synchronization. Options:
- Use a `Mutex<File>` in `FileReader` (simple, serializes reads)
- Use `pread`-style positional reads that don't require seeking (avoids locking entirely)

### 2. Remove Mutex from FileWriter

**Problem**: `Arc<Mutex<FileWriter>>` serializes all calls to `write()`, including the in-memory `Joiner::add()` work and SHA-1 computation.

**Solution**: Move `Joiner` out from behind the Mutex. `Joiner::add()` is purely synchronous, in-memory work (block accumulation + SHA-1 on completion). It could be called directly in the executor's `execute()` method — no `tokio::spawn` needed for the accumulation step. Only spawn a task for the actual file write when a piece completes:

```rust
Command::IntegrateBlock(block_data) => {
    match self.joiner.add(block_data) {
        Status::Incomplete => (),
        Status::Invalid => { /* send event */ },
        Status::Complete { offset, data } => {
            tokio::spawn(async move { write_piece(offset, data).await });
        }
    }
}
```

This eliminates the Mutex entirely and only offloads actual I/O to spawned tasks.

### 3. Move SHA-1 verification off the event loop

**Problem**: If the Joiner is moved into the executor (improvement #2), SHA-1 computation for a completed piece runs synchronously on the event loop. For large piece sizes this could block the event loop.

**Solution**: Use `tokio::task::spawn_blocking` for SHA-1 computation when a piece has all blocks, then send the result back through the event channel. Alternatively, for typical piece sizes (256KB–1MB), SHA-1 is fast enough that this may not be a practical concern — profile before optimizing.

### 4. Handle I/O errors

**Problem**: Both read and write `tokio::spawn` calls (lines 83, 88 in `executor.rs`) drop the returned `JoinHandle`. Any errors — disk full, file not found, permission denied — are silently lost.

**Solution**: Propagate errors back through the event channel. Options:
- Await the `JoinHandle` and send an error event on failure
- Have the spawned tasks send error events themselves (the writer already has a `Sender<Event>`)
- Add an `Event::IOError` variant for the event handler to process

At minimum, errors should be logged. Ideally, fatal I/O errors (disk full, file deleted) should trigger a graceful shutdown.

### 5. Verify piece reset on verification failure

**Problem**: After `Status::Invalid`, `PieceState::add()` has already called `.take()` on all block slots (line 79 in `joiner.rs`), setting them back to `None`. The piece data is consumed and discarded. For re-download to work, the scheduler must re-request all blocks for this piece.

**Action**: Verify that `Event::PieceVerificationFailed` (sent by the writer on line 36) correctly triggers the scheduler to release and re-request the piece. The commented-out test `reset_piece_after_invalidation` (line 153 in `joiner.rs`) suggests this was considered — re-enable and validate it.

### 6. Remove excessive flushing

**Problem**: `flush()` is called after every piece write (`writer.rs:46`), forcing the kernel to sync data to disk immediately. This significantly reduces write throughput.

**Solution**: Use `BufWriter` or remove the explicit `flush()` and let the OS manage writeback. For a balance between data safety and throughput, consider periodic (timer-based) flushing rather than per-piece flushing.

```rust
use tokio::io::BufWriter;

let mut file = BufWriter::new(
    OpenOptions::new()
        .write(true)
        .open(&self.download.config.download_path)
        .await?
);
// Remove explicit flush() - let buffer manage it
```

### 7. Consider memory-mapped I/O

**Problem**: Traditional read/write syscalls add overhead, especially with many small operations.

**Solution**: Use `memmap2::MmapMut` to map the download file into memory. The OS handles page faults and writebacks transparently.

```rust
use memmap2::MmapMut;

// Map file into memory, write directly to mapped region
// OS handles page faults and writebacks
```

**Pros**: Very fast, simple code.
**Cons**: Requires careful error handling (I/O errors surface as signals, not Result types), less portable.

### 8. Batch piece writes

**Problem**: Writing each completed piece immediately results in many small file operations.

**Solution**: Accumulate N completed pieces (or use a timeout) and write them together in a single batch. This reduces the number of file operations significantly.

```rust
// Accumulate completed pieces
// Flush when:
// - N pieces accumulated (e.g., 10)
// - Timeout reached (e.g., 1 second)
// - Download completing
```

**Impact**: Can reduce file operations by 90%+.

### 9. True async I/O with io_uring (Linux)

**Problem**: Tokio's file I/O uses a blocking thread pool, not true async I/O. This limits throughput and adds latency.

**Solution**: Use `tokio-uring` for zero-copy, truly non-blocking file I/O.

```rust
// Use tokio-uring for truly non-blocking file I/O
// Cargo.toml: tokio-uring = "0.5"
use tokio_uring::fs::File;
```

**Pros**: Best performance, truly async, zero-copy.
**Cons**: Linux-only, requires a different async runtime. Long-term consideration only.

## Implementation Priority

### High Priority (Immediate)
- **File handle reuse** (#1) — simple change, major impact (50–80% reduction in open/close overhead)
- **Remove Mutex from FileWriter** (#2) — eliminates serialization bottleneck
- **Handle I/O errors** (#4) — prevents silent failures

### Medium Priority
- **Remove excessive flushing / BufWriter** (#6) — 2–5x write throughput improvement
- **SHA-1 offloading** (#3) — prevents async runtime blocking, better p99 latency

### Low Priority (Advanced)
- **Memory-mapped I/O** (#7) — consider for specific use cases
- **io_uring** (#9) — only if targeting Linux and need maximum performance
- **Batch piece writes** (#8) — additional optimization after other changes

## Expected Performance Gains

- **File handle reuse**: 50–80% reduction in file open/close overhead
- **Remove excessive flush**: 2–5x write throughput improvement
- **SHA-1 offloading**: Eliminates async runtime blocking (better p99 latency)
- **Write buffering**: Additional 30–50% throughput gain
- **io_uring (Linux)**: 2–10x overall I/O throughput (vs blocking thread pool)
