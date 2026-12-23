# Multi-file torrents

## Intent

The client can parse a multi-file torrent (`FileLayout::MultiFile`) but stores
every torrent as one file: `open_storage` opens `config.download_path`, and
`FileReader` / `PieceWriter` read and write it at `piece * piece_size + offset`.
A multi-file torrent, such as `assets/Fedora-Budgie-Live-x86_64-43.torrent`
(an ISO plus a CHECKSUM file), ends up as one concatenated blob.

Download multi-file torrents into their real files, and seed from them.

## Goals

- Leeching writes each file of the torrent to its own path; pieces that span
  file boundaries are split across the files they cover.
- Seeding (after the download completes, or starting with `seeding = true`)
  reads blocks back across file boundaries.
- Single-file and multi-file torrents go through one code path.
- A malicious `.torrent` cannot write outside the download folder.

## Non-goals

- Choosing which files to download (needs piece priorities in the picker).
- Checking per-file `md5sum`.
- Per-file progress in the UI.
- Resuming a partial download (leeching truncates existing files, as today).
- Torrents with more files than the process may keep open (see Constraints).

## Anti-goals

- Any change above storage: picker, event handler, peer sessions and messages
  stay as they are.
- Copying or moving data after the download (no "download a blob, then split").

## Constraints

- Every file is kept open for the whole run. macOS allows 256 open files per
  process by default, shared with peer sockets, so a torrent with hundreds of
  files may fail to open. Accepted for now; all file handling is inside
  `Storage`, so an LRU of open handles can replace it later without touching
  anything else.
- Positional I/O (`FileExt::read_exact_at` / `write_all_at`) stays Unix-only, as
  today, so the reader and writer keep sharing handles without a lock.

## Approaches

Considered, all with a `Storage` type replacing today's `Arc<File>`:

1. **Open every file at start and keep it open.** Least code; works like
   today's single file. Limited by the open-file limit.
2. **Open the file on every read and write.** No file-count limit; one extra
   syscall per block, plus open errors on every I/O.
3. **A small LRU of open handles.** Bounded and cheap per block; most code,
   and a lock shared by uploads and the writer.

Also rejected: keep writing one blob and split it into files on completion.
Seeding still needs reads across files (after the split, and on a seeding
start), so it saves only the write side; it adds a copy (up to twice the disk
space), a window where the files don't exist yet, and a half-split state after
a crash.

**Picked: 1.** The torrents in view have a handful of files, and the choice is
contained in `Storage`.

## Design

### Where files go (decided)

`config.download_path` is a folder, for every torrent:

- single file: `<download_path>/<name>`
- multi-file: `<download_path>/<directory_name>/<path components...>`

This changes its meaning for single-file torrents (today it is the file
itself).

### File list from `Info`

`Info` gains a method returning the torrent's files in torrent order, each as
a relative path and a size (one entry for a single file). `Storage` and the
tests use it; nothing else needs the layout.

### Path validation (in metainfo parsing)

Parsing a `.torrent` fails if any name or path component:

- is empty, `.` or `..`;
- contains `/`, `\` or NUL (a component with a `/` would split, and one
  starting with `/` would replace the whole path on `PathBuf::push`).

It also fails if a multi-file torrent has no files, or two files with the same
path. Validation lives in `FileLayout` / `FileEntry` parsing, so a `Metainfo`
that exists is safe to join onto the download folder.

### `Storage` (`src/storage/files.rs`)

Holds the files in torrent order, each with its handle, path, start offset in
the torrent and size.

- `Storage::create(info, folder)` (leeching): for each file, create its parent
  directories, create or truncate it, and `set_len` to its size (sparse).
- `Storage::open(info, folder)` (seeding): open each file read-only.
- After opening, fail if two entries are the same file on disk (same device
  and inode). Parsing only catches exact duplicates; on a case-insensitive
  filesystem (macOS default) `README` and `readme` are one file, and pieces
  would silently overwrite each other. Case variants stay valid in parsing,
  since they are distinct files on Linux. *(Builder's call.)*
- Errors name the file that failed.
- `read_at(&self, buf: &mut [u8], offset: u64)` and
  `write_at(&self, buf: &[u8], offset: u64)`: find the first file containing
  `offset` by binary search on start offsets, then walk forward doing one
  positional read or write per file the range covers. Zero-length files are
  created but cover no range, so they are never touched by I/O.
- Both are blocking; callers already run them in `spawn_blocking`.

### Callers

- `client/mod.rs`: `open_storage` becomes `Storage::create` / `Storage::open`;
  `run` and `CommandExecutor` pass `Arc<Storage>` instead of `Arc<File>`.
- `FileReader` and `PieceWriter` take `Arc<Storage>` and call `read_at` /
  `write_at` with the same offsets as today.

### Binary

`main.rs` takes the download folder as an optional second argument, defaulting
to the current directory (replacing the hardcoded `/tmp/foo`).

## Testing

- `Storage` unit tests: read and write within one file; across a boundary;
  across three files with a zero-length one in the middle; ending exactly at
  the end of the torrent. `create` makes nested directories; `open` fails
  naming a missing file; `create` fails when two entries resolve to the same
  file (e.g. case variants, where the filesystem is case-insensitive).
- Metainfo tests: each rejected component kind; duplicate paths; empty file
  list; a valid multi-file torrent maps to the right paths.
- `FileReader` / `PieceWriter` tests use a one-file `Storage` in a temp folder.
- `one_seeder_one_leecher`: the seeder's folder is `assets/` (so it reads
  `assets/alice_in_wonderland.txt`), the leecher's a fresh temp folder.
- New `multi_file_seeder_leecher`: the Alice text split into three files of
  uneven sizes, so pieces cross boundaries. The piece hashes are those of the
  concatenation, so the existing test hashes apply unchanged. The seeder's
  files are written to a temp folder from the source text; each downloaded
  file must match its part by MD5.

## Docs

CLAUDE.md: the Storage section (`Storage` and what it holds), Configuration
(`download_path` is a folder), and running the client (the folder argument).

## Left to the builder

- Names of the `Info` method and the `Storage` fields.
- Whether `Storage` keeps paths for anything beyond error messages.
- How the integration tests make and clean up temp folders.
