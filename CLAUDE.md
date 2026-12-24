# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

Rustorrent is an async BitTorrent client implementation in Rust. The project uses Tokio for async runtime and implements the core BitTorrent protocol for downloading files from peers in a decentralized network.

## Build and Development Commands

### Building the Project
```bash
cargo build
```

### Running Tests
```bash
# Run all tests
cargo test

# Run a single test
cargo test test_name -- --test-threads=1

# Run tests with debug logging
RUST_LOG=debug cargo test

# Run a specific integration test
cargo test --test integration_test_name
```

### Running the Client
```bash
# Run the torrent client with a .torrent file
cargo run -- path/to/file.torrent [download/folder]

# The download folder defaults to the current directory

# Run with logging enabled
RUST_LOG=info cargo run -- path/to/file.torrent
RUST_LOG=debug cargo run -- path/to/file.torrent
```

On a terminal, progress is a table redrawn in place and logs go to `rustorrent.log` in the working directory. When stdout is piped or redirected, progress is one line per update and logs go to stderr.

### Code Quality
```bash
# Check code without building
cargo check

# Format code
cargo fmt

# Run clippy linter
cargo clippy

# Check the entire workspace
cargo check --all
```

## Architecture Overview

### Crate Layout

- **Library** (`src/lib.rs`): the core. Its modules are private; it exports only what an application needs: `Client`, `Config`, `TorrentContext`, `Notification`, `TorrentStats`, `TransferRate`, `Metainfo` and the TCP transport adapters.
- **Binary** (`src/main.rs`, `src/ui/`): parses arguments, sets up logging, runs the client and shows its progress. It uses only the library's public API, so the core knows nothing of the UI.

### High-Level Design

The client follows an **event-driven architecture** where all operations flow through a central event loop. The core workflow is:

1. **Metainfo Parsing** → **Announcing to the Tracker** → **Peer Discovery** → **Block Downloading** → **Piece Assembly**

### Key Components

#### 1. **Client** (`src/client/`)
- Central orchestrator that spawns the main async task (`client/mod.rs`)
- Manages the event loop using `tokio::select!`
- Coordinates between `EventHandler`, `CommandExecutor`, and `Timers`
- Sends notifications (`Stats`, `DownloadComplete`, `ShuttingDown`) to the application
- **TorrentContext** (`client/context.rs`): The fixed `Metainfo` and `Config` for the run, shared by every component through `Arc`
- **TorrentStats** (`client/stats.rs`): Torrent-wide progress and rates, the payload of the `Stats` notification

#### 2. **Event System** (`src/event/`)
- **EventHandler** (`event/handler.rs`): A pure state machine that turns events into commands
  - Owns three decision makers: `Choker`, `PiecePicker`, and `Watchdog`
  - Keeps the table of peers (connected, or closing until they report `Disconnected`) and gates peer events on it
  - Maintains `TorrentStats`
- **Event Types**: Keep-alive, choke, stats and watchdog ticks; message received; peer traffic updated; piece completed or failed verification; storage failed; connection requested or accepted; disconnected; shutdown
- **Watchdog** (`event/watchdog.rs`): Reports idle peers and block requests that have been in flight too long; cancelled requests stop being timed

#### 3. **PiecePicker** (`src/picker/`)
- **Purpose**: Picks which pieces to download and hands out their blocks to peers
- **Ownership**: The picker owns what is in flight (`ActivePieces`, and each peer's assigned blocks); the strategy owns the pieces not started yet
- **Strategy** (`picker/strategy/`): A `PickStrategy` tracks the pieces not started yet (announced, orphaned when their last peer disconnects, failed) and chooses which to start and which blocks to request; the picker records them as requests. `Strategy` is an enum of the two:
  - **RarestFirst**: Owns the orphan set and the pieces some peer has (`AvailablePieces`). Hands out blocks nobody is asked for, from active pieces first, then from the rarest piece the peer has
  - **EndGame**: Every missing piece is active, so it owns no pieces: a failed piece is started again at once. Hands out blocks nobody is asked for, then copies of blocks in flight at other peers (fewest requesters first, capped by `end_game_max_requesters`)
  - The picker switches to end game, one way, once every missing piece is started and every active piece has all its blocks requested
- **Components**:
  - **ActivePieces**: Pieces currently being downloaded, with their unassigned and released blocks, and the requesters of each block in flight
  - **AvailablePieces** (in `rarest_first/`): Pieces that some peer has, as a count per piece and each peer's pieces as a bitset; picks the lowest count among the asking peer's pieces, ties to the lowest index
  - **BlockIter**: Iterates over the blocks of one piece
- **Invariant**: A block is in a peer's assigned blocks exactly when the peer is one of the block's requesters; a block is released only when its last requester lets go
- **Key Methods** (named after what happened): `peer_unchoked()` and `block_downloaded()` assign blocks, `block_timed_out()` hands a block out again, `piece_completed()`, `piece_failed()` (the piece is requested again at once), `peer_choked()`, `peer_disconnected()`. They return `Requests`: blocks to request and requests to cancel, for any peer

#### 4. **Peer Management** (`src/peer/`)
- **PeerSessions** (`peer/sessions.rs`): The sessions of all connected peers, by address
  - Starts sessions, closes them, and routes messages to them
- **PeerSession** (`peer/session.rs`): Handle to the task that owns one peer
  - Connects, does the handshake, then reads and writes messages and reports traffic
  - Keeps the peer's open requests (`OpenRequests`), at most `max_requests_from_peer`; a request past that, or one already open, is ignored and never reaches the handler
  - Uploads blocks itself: once the handler approves a request, the session reads it from disk (a few blocks ahead) and writes it straight to the socket, so uploads never fill the message queue. A block is sent only if the peer has not cancelled it and we have not choked the peer since
  - Closing cancels its token; the task always reports `Disconnected` as its last event, even after a panic
- **Transport** (`peer/transport.rs`): `PeerStream`, `PeerConnector` and `PeerListener` abstract TCP for tests
- **Choker** (`peer/choke.rs`): Implements BitTorrent choking/unchoking algorithm
  - Unchokes the 3 fastest interested peers every 10 seconds
  - Plus one optimistic unchoke of a random peer, rotated every few rounds
  - Tracks peer download rates for peer selection
- **PeerTraffic** (`peer/stats.rs`): One peer's traffic over one stats interval

#### 5. **Message Protocol** (`src/message/`)
- **Codec**: Encodes/decodes BitTorrent protocol messages
- **Handshake**: Peer handshake with info_hash and peer_id validation
- **Message Types**: Keep-alive, Choke, Unchoke, Interested, NotInterested, Have, Bitfield, Request, Piece, Cancel, Reject

#### 6. **Bencoding** (`src/bencoding/`)
- Encodes/decodes bencoded data (used in .torrent files and tracker responses)
- **Value Types**: Integer, Byte string, List, Dictionary
- Used by the metainfo parser and the announcer

#### 7. **Metainfo** (`src/metainfo/`)
- **Metainfo**: The parsed `.torrent` file: announce URL and `Info`
- **Info**: The info dictionary: info hash, piece size, piece hashes and `FileLayout`
- **FileLayout**: `SingleFile` or `MultiFile` (a directory of `FileEntry`)

#### 8. **Storage** (`src/storage/`)
- **PieceWriter** (`storage/writer.rs`): Assembles blocks into pieces; each finished piece is verified and written to disk on its own blocking task, at most `max_concurrent_piece_writes` at once
- **PieceAssembler** (`storage/assembler.rs`): Collects blocks into pieces; a finished `AssembledPiece` checks itself against its SHA-1
- **TorrentFiles** (`storage/torrent_files.rs`): Keeps every file of the torrent open and splits reads and writes across file boundaries; used by `FileReader` and `PieceWriter`
- **FileReader** (`storage/reader.rs`): Reads blocks from disk to upload to peers; each peer session holds a copy
- The torrent's files are pre-allocated (sparse) at start

#### 9. **Announcer** (`src/announcer/`)
- **Purpose**: Announces to the torrent's tracker to discover peers
- **Workflow**: Sends `AnnounceRequest`s with download progress, parses `AnnounceResponse`s for peers
- **Events**: Sends "started", periodic announces on the tracker's interval, and "stopped" (on shutdown)
- **Progress Tracking**: Uses watch channel to sync download state with announces

#### 10. **Core Utilities** (`src/core/`)
- **Codec**: Low-level encoding/decoding for protocol messages
- **Crypto**: MD5 and SHA-1 hashing
- **PeerId**: Random peer identifier generation
- **TransferRate / RollingRate**: Transfer speeds, and rates averaged over a sliding window
- **AsyncDecoder**: Async file reading for bencoding

#### 11. **Command Execution** (`src/command/`)
- **CommandExecutor**: Executes commands from EventHandler; returns `ControlFlow::Break` on shutdown
- **Command Types**:
  - `EstablishConnection`: Start a session with a peer
  - `Send` / `Broadcast`: Send a message to one peer or all peers
  - `Upload`: Read a block from disk and send it to a peer
  - `IntegrateBlock`: Hand a downloaded block to the piece writer
  - `Disconnect`: Ask a peer's session to close
  - `RemovePeer`: Forget a session that has reported `Disconnected`
  - `UpdateStats`: Publish statistics
  - `DownloadComplete`: Notify the application once
  - `Shutdown`: Stop the client

#### 12. **Terminal UI** (`src/ui/`, binary only)
- **UiState** (`ui/mod.rs`): the torrent's name and size, its latest `TorrentStats`, and whether it is shutting down
- **render / render_line**: pure functions from `UiState` to the progress table (comfy-table) or a plain line; unit-tested without a terminal
- **Screen** (`ui/terminal.rs`): redraws the table in place with crossterm (cursor up, clear down), hiding the cursor until dropped; falls back to plain lines when stdout is not a terminal
- comfy-table is pinned to 7.2.1, the last release that builds with rustc 1.87

### Event Flow Diagram

```
Timer Events          Network Events
    ↓                      ↓
    └──→ Timers ←────────────┘
         ↓
    EventHandler (processes event)
         ↓
    Choker | PiecePicker | Watchdog (make decisions)
         ↓
    Commands (what to do)
         ↓
    CommandExecutor (executes)
         ↓
    PeerSessions | PieceWriter | Announcer
         ↓
    Peers (network I/O)
```

### Important Design Patterns

1. **Arc-wrapped shared state**: `TorrentContext` (metainfo and config) is Arc'd for sharing across tasks
2. **Channel-based communication**: Events flow through mpsc channels between components
3. **Async/await with Tokio**: All I/O is non-blocking
4. **Task spawning**: Each peer session runs as a separate spawned task
5. **Watch channels**: The announcer uses a watch channel to sync download progress
6. **CancellationToken**: Graceful shutdown coordination, and closing a single peer session

## Testing Strategy

- **Integration test** (`client::tests::one_seeder_one_leecher`): Tests seeder-leecher scenario with mock tracker
- **Multi-file integration test** (`client::tests::multi_file_seeder_leecher`): The Alice text split into three files of uneven sizes, so pieces cross file boundaries; each file is checked by MD5
- **Mock tracker**: Uses `wiremock` to stub tracker HTTP responses
- **MD5 validation**: Tests verify downloaded files match source via MD5 checksum
- Test torrent with 6 pieces (32KB each) of "Alice in Wonderland" text

## Common Development Tasks

### Adding a New Protocol Message
1. Define message in `message/mod.rs`
2. Update `Codec` in `message/codec.rs` for encoding/decoding
3. Handle in `EventHandler::handle()` if it triggers state changes
4. Update the peer session if it affects peer state

### Debugging Peer Communications
- Set `RUST_LOG=trace` to see all message exchanges
- Check `peer/session.rs` for handshake and message I/O
- Use `message/codec.rs` to trace protocol compliance

### Adding Tracker Features
- Modify `announcer/request.rs` for new announce parameters
- Update `announcer/response.rs` for parsing additional fields
- Watch channel in `Announcer::spawn()` manages state syncing

### Performance Profiling
- Monitor upload/download rates via `Stats` notifications
- Adjust config constants in `client/config.rs` (intervals, timeouts, buffer sizes)
- `transfer_rate.rs` calculates rolling rates for optimization analysis

## Configuration

Edit `client/config.rs` to adjust:
- `port`: Server listening port (default: 6881)
- `download_path`: Folder the files are saved in (`<folder>/<name>`, or `<folder>/<directory_name>/...`)
- `events_buffer` / `channel_buffer`: Event channel and per-peer message channel sizes
- `keep_alive_interval`: How often to send keep-alives
- `choking_interval`: How often to re-evaluate choking
- `watchdog_interval`: How often to check for idle peers and stalled blocks
- `idle_peer_timeout`: Disconnect peers after inactivity
- `block_timeout`: Consider block request stalled after timeout
- `connect_timeout`: Time allowed to connect and complete the handshake
- `optimistic_choking_cycle`: How often to optimistically unchoke a random peer
- `end_game_max_requesters`: In end game, the most peers one block is requested from at once (default: 2)
- `max_requests_from_peer`: The most block requests one peer may have open with us; more are ignored (default: 250)
- `max_concurrent_piece_writes`: The most pieces hashed and written to disk at once (default: one per core)
