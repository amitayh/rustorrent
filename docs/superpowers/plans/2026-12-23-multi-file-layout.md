# Multi-file Torrents Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Download multi-file torrents into their real files under a download folder, and seed from them.

**Architecture:** A new `Storage` (`src/storage/files.rs`) holds every file of the torrent open, in torrent order, with each file's start offset; `read_at` / `write_at` split one torrent-wide range into one positional read or write per file it covers. `FileReader` and `PieceWriter` take `Arc<Storage>` in place of `Arc<File>`; nothing above storage changes. Unsafe paths are rejected while parsing the metainfo.

**Tech Stack:** Rust 2024 edition, rustc 1.87, Tokio, `std::os::unix::fs::{FileExt, MetadataExt}`.

**Spec:** `docs/superpowers/specs/2026-12-23-multi-file-layout-design.md`

## Global Constraints

- Builds with rustc 1.87 (comfy-table is pinned for it): no std APIs newer than 1.87.
- Positional I/O stays Unix-only (`FileExt::read_exact_at` / `write_all_at`); no locks around file handles.
- No new dependencies (test temp folders use a small helper, like today's `TempFile`).
- `config.download_path` is a folder for every torrent: single file → `<folder>/<name>`, multi-file → `<folder>/<directory_name>/<path...>`.
- Every file stays open for the whole run.
- Leeching creates or truncates every file and pre-allocates it with `set_len` (no resume).
- Picker, event handler, peer sessions and messages do not change.
- Errors from opening storage name the file that failed.

## Review Focus

- A peer requests a block past the end of the torrent (no bounds check exists above storage): `read_at` returns an `io::Error`, never panics on an index. Pinned in Task 2.
- Seeding from a file whose length differs from the torrent's: `Storage::open` fails naming the file, instead of failing later on every upload. Pinned in Task 2.
- A multi-file entry whose `path` list is empty (it would resolve to the torrent's folder itself): parsing fails. Pinned in Task 1.
- The download folder does not exist yet: `Storage::create` creates it along with nested directories. Pinned in Task 2.
- A regular file sits where the torrent needs a directory: `Storage::create` fails with the entry's path in the message, no panic. Pinned in Task 2.

---

### Task 1: Validate paths and list the torrent's files

**Files:**
- Modify: `src/metainfo/file_layout.rs`
- Modify: `src/metainfo/info.rs`
- Test: `src/metainfo/file_layout.rs` (new `#[cfg(test)] mod tests`), `src/metainfo/info.rs` (new `#[cfg(test)] mod tests`)

**Interfaces:**
- Produces: `pub struct TorrentFile { pub path: PathBuf, pub size: usize }` in `info.rs` (re-exported from `metainfo` by the existing `pub use info::*`).
- Produces: `Info::files(&self) -> Vec<TorrentFile>`: torrent order; relative paths; single file → `[name]`, multi-file → `directory_name.join(entry.path)` per entry.
- Produces: `FileLayout::try_from(Value)` fails on unsafe names and paths (below).

- [ ] **Step 1: Write the failing tests** in `file_layout.rs`. Build values with `Value::dictionary().with_entry(...)` as in `metainfo/mod.rs` tests; a helper `fn multi(name: &str, paths: &[&[&str]]) -> Value` (each file length 1) keeps them short.

```rust
const UNSAFE: &[&str] = &["", ".", "..", "a/b", "/etc", "a\\b", "a\0b"];

#[test]
fn rejects_unsafe_single_file_name() {
    for name in UNSAFE {
        let value = Value::dictionary()
            .with_entry("name", Value::string(name))
            .with_entry("length", Value::Integer(1));
        assert!(FileLayout::try_from(value).is_err(), "accepted {name:?}");
    }
}

#[test]
fn rejects_unsafe_directory_name() {
    for name in UNSAFE {
        assert!(FileLayout::try_from(multi(name, &[&["a"]])).is_err(), "accepted {name:?}");
    }
}

#[test]
fn rejects_unsafe_path_component() {
    for part in UNSAFE {
        assert!(FileLayout::try_from(multi("root", &[&["dir", part]])).is_err(), "accepted {part:?}");
    }
}

#[test]
fn rejects_empty_path() {
    assert!(FileLayout::try_from(multi("root", &[&[]])).is_err());
}

#[test]
fn rejects_empty_file_list() {
    assert!(FileLayout::try_from(multi("root", &[])).is_err());
}

#[test]
fn rejects_duplicate_paths() {
    assert!(FileLayout::try_from(multi("root", &[&["a", "b"], &["a", "b"]])).is_err());
}

#[test]
fn accepts_paths_differing_only_in_case() {
    assert!(FileLayout::try_from(multi("root", &[&["README"], &["readme"]])).is_ok());
}
```

And in `info.rs`:

```rust
#[test]
fn files_of_single_file_torrent() {
    let info = crate::client::tests::test_metainfo().info;
    assert_eq!(info.files(), vec![TorrentFile { path: "alice_in_wonderland.txt".into(), size: 170597 }]);
}

#[test]
fn files_of_multi_file_torrent() {
    // Info with FileLayout::MultiFile { directory_name: "root", files: dir/file1 (12), dir/file2 (34) }
    assert_eq!(info.files(), vec![
        TorrentFile { path: "root/dir/file1".into(), size: 12 },
        TorrentFile { path: "root/dir/file2".into(), size: 34 },
    ]);
}
```

- [ ] **Step 2: Run to see them fail**

Run: `cargo test metainfo::`
Expected: compile error (`TorrentFile` / `files` missing); after stubbing, the `rejects_*` tests FAIL.

- [ ] **Step 3: Implement** in `file_layout.rs` a private `fn validate_component(part: &str) -> Result<()>`: error `"invalid path component {part:?}"` when it is empty, `.` or `..`, or contains `/`, `\` or `\0`. Call it on `name` in both branches and on every `path` part in `FileEntry::try_from`; `FileEntry` fails with `"empty path"` on an empty list; `MultiFile` fails with `"no files"` on an empty list and `"duplicate path {}"` (via a `HashSet<&PathBuf>`) on an exact repeat. Then `TorrentFile` and `Info::files()` in `info.rs`.

- [ ] **Step 4: Run to see them pass**

Run: `cargo test metainfo::`
Expected: PASS, including the existing `valid_torrent_metainfo`, `multi_file_torrent_metainfo`, `load_torrent_info_from_file`.

- [ ] **Step 5: Commit**

```bash
git add src/metainfo
git commit -m "Reject unsafe paths in metainfo and list the torrent's files"
```

---

### Task 2: `Storage` over the torrent's files

**Files:**
- Create: `src/storage/files.rs`
- Modify: `src/storage/mod.rs` (add `mod files; pub use files::*;`)
- Modify: `src/client/mod.rs` (test helper `TempDir` in `pub mod tests`)
- Test: `src/storage/files.rs`

**Interfaces:**
- Consumes: `Info::files() -> Vec<TorrentFile>` (Task 1).
- Produces, in `crate::storage`:
  - `pub struct Storage` (private fields: per file its `File`, full path, start offset `u64`, size `u64`)
  - `Storage::create(info: &Info, folder: &Path) -> anyhow::Result<Storage>`: leeching
  - `Storage::open(info: &Info, folder: &Path) -> anyhow::Result<Storage>`: seeding, read-only
  - `Storage::read_at(&self, buf: &mut [u8], offset: u64) -> std::io::Result<()>`
  - `Storage::write_at(&self, buf: &[u8], offset: u64) -> std::io::Result<()>`
- Produces, in `crate::client::tests`: `pub struct TempDir`, `TempDir::new(name: &str) -> TempDir` (makes an empty `temp_dir()/rustorrent-{name}-{pid}`, removing any leftover first), `TempDir::path(&self) -> &Path`; `Drop` removes it recursively, ignoring errors.

- [ ] **Step 1: Write the failing tests** in `files.rs`. Helper `fn info_with(files: &[(&str, usize)]) -> Info`: `FileLayout::MultiFile { directory_name: "t", files }` with `FileEntry { path, size, md5sum: None }`, any `piece_size`, empty `pieces`. Each test uses its own `TempDir::new("storage-<test>")`. Error messages are checked with `format!("{err:#}")`.

  - `write_and_read_within_one_file`: files `[a:10, b:10]`; `write_at(b"xyz", 2)`; `read_at` 3 bytes at 2 gives `xyz`; `t/a` bytes `2..5` are `xyz`.
  - `write_and_read_across_a_boundary`: same files; write `b"abcdef"` at 7; `t/a[7..10] == b"abc"`, `t/b[0..3] == b"def"`; `read_at` 6 at 7 gives it back.
  - `spans_three_files_skipping_an_empty_one`: files `[a:4, empty:0, b:4, c:4]`; write 10 bytes `0..10` at 1; `t/a[1..4] == [0,1,2]`, `t/b == [3,4,5,6]`, `t/c[0..3] == [7,8,9]`; `t/empty` exists with length 0.
  - `reads_up_to_the_end`: files `[a:4, b:4]`; `read_at` 4 bytes at 4 is `Ok`.
  - `io_past_the_end_fails`: files `[a:4, b:4]`; `read_at` 4 at 6 and at 100, and `write_at` 4 at 6, each return `Err` with kind `InvalidInput`; nothing is written.
  - `create_makes_missing_folders`: folder `tmp.path().join("new")` (missing), files `[x/y/z:3]`; `t/x/y/z` exists with length 3.
  - `create_fails_where_a_file_blocks_a_directory`: write a regular file at `<folder>/t/x`; files `[x/y:1]`; `create` fails, message contains `<folder>/t/x/y`.
  - `create_fails_when_two_entries_are_one_file`: create dir `<folder>/t`, symlink `<folder>/t/b` → `<folder>/t/a`; files `[a:1, b:1]`; `create` fails, message contains both `t/a` and `t/b`.
  - `open_fails_naming_a_missing_file`: `create` files `[a:1]` into the folder, then `open` with `[a:1, b:1]`; fails, message contains `t/b`.
  - `open_fails_on_size_mismatch`: `create` `[a:4]`, then `open` with `[a:5]`; fails, message contains `t/a`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test storage::files`
Expected: compile error: `Storage` not found.

- [ ] **Step 3: Implement** `Storage` and `TempDir`.
  - `create`: per `info.files()`: `path = folder.join(file.path)`; `create_dir_all(parent)`; open with create + read + write + truncate; `set_len`. Then compare `(dev, ino)` from `MetadataExt` across files and fail with `"{} and {} are the same file"`. Every error gets `with_context` naming `path`.
  - `open`: `File::open` per file; fail with the path when `metadata().len()` differs from the size.
  - `read_at` / `write_at`: return `InvalidInput` when `offset + buf.len()` exceeds the total size. Otherwise find the first file with `files.partition_point(|f| f.start + f.size <= offset)`, then walk forward: per file, the part of the range inside it (zero for empty files), one `read_exact_at` / `write_all_at` at `pos - f.start`.

- [ ] **Step 4: Run to see them pass**

Run: `cargo test storage::files`
Expected: PASS (10 tests).

- [ ] **Step 5: Commit**

```bash
git add src/storage src/client/mod.rs
git commit -m "Add Storage: one torrent-wide range over the torrent's files"
```

---

### Task 3: Read and write through `Storage`; the download path is a folder

**Files:**
- Modify: `src/storage/reader.rs`, `src/storage/writer.rs` (code and tests)
- Modify: `src/command/executor.rs:38-48`
- Modify: `src/client/mod.rs` (`Client::spawn`, `run`, remove `open_storage`, `one_seeder_one_leecher`)
- Modify: `src/client/config.rs:13` (doc comment: "Folder the torrent's files are saved in")
- Modify: `src/main.rs`
- Modify: `CLAUDE.md` (Storage section, running the client, Configuration)

**Interfaces:**
- Consumes: `Storage`, `TempDir` (Task 2).
- Produces: `FileReader::new(storage: Arc<Storage>, piece_size: usize)`; `PieceWriter::new(context: Arc<TorrentContext>, storage: Arc<Storage>, events: Sender<Event>)`; `CommandExecutor::new(..., storage: Arc<Storage>, cancellation_token)`, all in the place of today's `Arc<File>`.

- [ ] **Step 1: Update the tests to the new interfaces** (they are the proof for this task):
  - `reader.rs` `reads_block_at_piece_offset`: write the 64 bytes to `<TempDir>/t/a`, build `Storage::open` over a one-file `MultiFile` info (`t/a`, 64), `FileReader::new(storage, 16)`; same assertion.
  - `writer.rs`: replace `TempFile` with `TempDir` + `Storage::create(info, dir.path())`; `contents()` reads `dir.path().join("alice_in_wonderland.txt")`. `reports_write_failure` uses `Storage::open(info, Path::new("assets"))` (read-only, so writing fails).
  - `one_seeder_one_leecher`: seeder `test_config("assets")`; leecher `test_config` on a `TempDir::new("leecher-single")`; compare MD5 of `assets/alice_in_wonderland.txt` with `<leecher>/alice_in_wonderland.txt`; drop the `remove_file`.

- [ ] **Step 2: Run to see them fail**

Run: `cargo test`
Expected: compile errors in `reader.rs`, `writer.rs`, `client/mod.rs` (expected `Arc<File>`).

- [ ] **Step 3: Implement**
  - `FileReader::read`: `storage.read_at(&mut data, global_offset)` inside the existing `spawn_blocking`.
  - `verify_and_write(piece, &Storage)`: `file.write_all_at(...)` becomes `storage.write_at(&piece.data, piece.offset)`.
  - `Client::spawn`: `Storage::open` when seeding, else `Storage::create`, with `context.config.download_path`; keep the `with_context` (now "failed to open storage in {folder}"); wrap in `Arc` and pass down through `run` and `CommandExecutor::new`. Delete `open_storage`.
  - `main.rs`: folder from `std::env::args().nth(2)`, default `"."`; `Config::new(folder)`.
  - `CLAUDE.md`: `cargo run -- path/to/file.torrent [download/folder]` (current directory by default); `download_path`: folder the files are saved in (`<folder>/<name>`, or `<folder>/<directory_name>/...`); Storage section: `Storage` (`storage/files.rs`) keeps every file open and splits reads and writes across file boundaries, used by `FileReader` and `PieceWriter`; files are pre-allocated (sparse) at start; replace "The download file is pre-allocated".

- [ ] **Step 4: Run everything**

Run: `cargo test && cargo clippy --all-targets`
Expected: all tests PASS; no new clippy warnings.

- [ ] **Step 5: Commit**

```bash
git add src CLAUDE.md
git commit -m "Read and write pieces through Storage; download path is a folder"
```

---

### Task 4: Multi-file swarm test

**Files:**
- Modify: `src/client/mod.rs` (tests)

**Interfaces:**
- Consumes: `TempDir` (Task 2), the Task 3 client.
- Produces: test helpers `fn multi_file_metainfo(announce_url: Url) -> Metainfo` and `async fn run_swarm(metainfo: fn(Url) -> Metainfo, seeder_folder: &Path, leecher_folder: &Path)` (starts tracker, seeder and leecher, waits for `DownloadComplete`, shuts down and joins both).

- [ ] **Step 1: Write the test.** `multi_file_metainfo` is `test_metainfo_with_announce_url` with the layout replaced by `MultiFile { directory_name: "alice", files }`, `files` = `part1.txt` (40000), `chapters/part2.txt` (100000), `part3.txt` (30597); these sum to 170597, so the existing piece hashes apply, and pieces 1 and 4 cross file boundaries. Move the body of `one_seeder_one_leecher` into `run_swarm`, so that test becomes a call to it.

```rust
#[tokio::test]
async fn multi_file_seeder_leecher() {
    let source = std::fs::read("assets/alice_in_wonderland.txt").unwrap();
    let parts = [("part1.txt", 0..40000), ("chapters/part2.txt", 40000..140000), ("part3.txt", 140000..170597)];
    let seeder = TempDir::new("seeder-multi");
    let leecher = TempDir::new("leecher-multi");
    for (path, range) in &parts {
        // write source[range] to seeder/alice/<path>, creating parent folders
    }

    run_swarm(multi_file_metainfo, seeder.path(), leecher.path()).await;

    for (path, range) in parts {
        let downloaded = std::fs::read(leecher.path().join("alice").join(path)).unwrap();
        assert_eq!(md5::compute(&downloaded), md5::compute(&source[range]), "{path} differs");
    }
}
```

- [ ] **Step 2: Run it**

Run: `cargo test client::tests -- --test-threads=1`
Expected: PASS for `one_seeder_one_leecher` and `multi_file_seeder_leecher`. (It should pass straight away, because Task 3 built the behavior. If it fails, the bug is in `Storage` boundary handling: add the failing range as a `Storage` unit test before fixing.)

- [ ] **Step 3: Run everything**

Run: `cargo test && cargo clippy --all-targets`
Expected: all PASS; no new warnings.

- [ ] **Step 4: Commit**

```bash
git add src/client/mod.rs
git commit -m "Test a multi-file swarm end to end"
```
