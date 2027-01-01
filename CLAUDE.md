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

# Print the log of the tests that run a client
RUST_LOG=debug cargo test client::

# Time a download of 2 GiB over loopback (writes 4 GB to the temp folder)
cargo test --release loopback_speed -- --ignored --nocapture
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

Stop it with Ctrl-C. Started again with the same folder, it checks the files and downloads only what is missing.

On a terminal, progress is a table redrawn in place and logs go to `rustorrent.log` in the working directory. When stdout is piped or redirected, progress is one line per update and logs go to stderr. Without `RUST_LOG`, only errors are logged.

### Code Quality
```bash
# Check code without building
cargo check

# Format code
cargo fmt

# Run clippy linter, tests included
cargo clippy --all-targets

# Check the entire workspace
cargo check --all
```

## Architecture Overview

### Crate Layout

- **Library** (`src/lib.rs`): the core. Its modules are private; it exports only what an application needs: `Client`, `Config` with its `TrackerConfig`, `NetworkConfig`, `StorageConfig` and `SwarmConfig`, `AnnounceConfig`, `SearchConfig`, `ConnectConfig`, `DownloadConfig` and `UploadConfig` of `SwarmConfig`, `Rates`, `PieceOrder`, `PeerId`, `NonZeroDuration`, `Metainfo`, `Stats`, `Traffic`, `Phase`, `TransferRate`, `MaxRate` and `RateCap`.
- **Binary** (`src/main.rs`, `src/ui/`): parses arguments, sets up logging, runs the client and shows its progress. It uses only the library's public API, so the core knows nothing of the UI.

### High-Level Design

The client runs one torrent. All decisions about peers, pieces and trackers are made in one place, the `Swarm`, which does no I/O: it is told what happened (an `Event`) and returns what to do (`Command`s). What depends on the time or on a limit that tasks share is its decision too. Only the details of one job of I/O stay in its task, such as when UDP sends a request again, or the pause after a failed accept. The event loop around it does the work, with tasks that each do one thing they were told and report how it went. The core workflow is:

1. **Metainfo Parsing** → **Checking the Files on Disk** → **Peer Discovery** (tracker and DHT) → **Block Downloading** → **Verifying and Storing Pieces** → **Seeding**

### Key Components

Each folder's `CLAUDE.md` has its details, how to change it, its tests and its config. Read it before you plan or change anything there.

- **Client** (`src/client/CLAUDE.md`): `Client` and the event loop, which turns what happens into events for the swarm and carries out its commands. Also how to add a transport
- **Swarm** (`src/swarm/CLAUDE.md`): the state machine that makes every decision, without I/O
- **Session** (`src/session/CLAUDE.md`): one connection to a peer
- **Discovery** (`src/discovery/CLAUDE.md`): trackers and the DHT
- **Storage** (`src/storage/CLAUDE.md`): checking, writing and reading the files
- **Message Protocol** (`src/message/CLAUDE.md`): the wire messages and handshake

#### **Geometry** (`src/geometry.rs`)
- Which piece, block or bytes: `PieceIndex`, `BlockId`, `ByteRange`, `PieceSet`. Only `Geometry` makes these, from checked numbers, so they always name something that the torrent has
- `WireRange` is the unchecked form, as sent by a peer. The bytes themselves are always called `data`

#### **Transport** (`src/transport.rs`)
- **Transport**: Dials and accepts peers, and hands out byte streams. **Tcp** is the real one. It listens on IPv6 and IPv4, or only on IPv4 where there is no IPv6
- Accepting has two steps: `accept` waits for the next peer, and `complete` gets it ready to talk. The event loop accepts one peer after the other, and asks the swarm about each. It completes the ones that the swarm takes, each in its own task, together with the handshake

#### **Metainfo** (`src/metainfo/`) and **Bencoding** (`src/bencoding/`)
- **Metainfo**: The parsed `.torrent` file: the tiers of trackers, from `announce-list` or else `announce`, and `Info`. A tracker that can't be read is left out
- **Info**: The info dictionary: info hash, piece length, piece hashes, the `Visibility` (`Public` or `Private`), and the files as a list of `FileEntry`, each with its path in the download folder. Every path starts with the torrent's name
- **Value** (`bencoding/value.rs`): Bencoded data, in `.torrent` files and the answers of HTTP trackers

#### **Core Utilities** (`src/core/`)
- The `Sha1` and `Md5` hash types, `PeerId`, `TransferRate` / `RollingRate` (averaged over a sliding window), `NonZeroDuration` for the waits of a config that can't be 0, and the limits of a config: `MaxRate` (`Unlimited`, or `AtMost` a `RateCap`, a `TransferRate` of at least 1 byte per second) and `Rates`
- **Stream** (`core/stream.rs`): What a connection to a peer is: a byte stream both ways that a task can own. Transports hand these out, and sessions and handshakes run over them

#### **Terminal UI** (`src/ui/`, binary only)
- **UiState** (`ui/mod.rs`): the torrent's name and size, its latest `Stats` once the files are checked, and whether the client is shutting down
- **render / render_line**: pure functions from `UiState` to the progress table (comfy-table) or a plain line; unit-tested without a terminal
- **Screen** (`ui/terminal.rs`): redraws the table in place with crossterm (cursor up, clear down), hiding the cursor until dropped; falls back to plain lines when stdout is not a terminal
- comfy-table is pinned to 7.2.1, the last release that builds with rustc 1.87. With a newer rustc, the pin can go

### Event Flow Diagram

```
 Discovery      Transport      Connections      Reads, stores      Timer       Client
 (answers,      (peers that    (ready, ended,   (blocks,           (wake-ups)  (stop)
  DHT peers)     dial us)       messages, sent)  verdicts)
      │              │               │                │                │           │
      └──────────────┴───────────────┴───────┬────────┴────────────────┴───────────┘
                                             ↓
                                        event loop
                                             ↓ Event
                                  Swarm (decides, without I/O)
                                             ↓ Commands
                                        event loop
     ┌───────────────┬───────────────┬───────┴────────┬────────────────┐
     ↓ Announce,     ↓ Dial, Accept  ↓ Send, HangUp   ↓ Read, Store    ↓ Publish,
     ↓ SearchDht     ↓ Refuse        ↓                ↓                ↓ Finish
     ↓ StopDiscovery ↓               ↓                ↓                ↓
  Discovery      Transport        Session         PieceStore        Client
     ↓               ↓               ↓                ↓
Trackers, DHT     Network           Peer             Disk
```

### Important Design Patterns

1. **One core**: `Swarm` decides, and tasks carry out. It never waits, gets the time as an argument, and sees no channel, socket or file, so tests need no network, disk or clock. A one-off job gets its time limit in the command. A session has no clock and no disk. Rate limits are arithmetic: no `Arc`, no mutex, no waiting
2. **Policy apart from bookkeeping**: `PieceOrder` and `Choker` only rank or choose. A bad one can slow the download down, but can't request a block twice or lose one
3. **Checked once**: Numbers from a peer or a `.torrent` file are checked at the edge, and become types that can't be wrong
4. **Dependencies point one way**: `core` ← `bencoding`, `message` ← `metainfo` ← `geometry` ← `storage`, `swarm` ← `session`, `discovery` ← `client`. A module uses only those to its left. Below `client`, a part gets its own config, like `SwarmConfig`, or the values it needs, and never the whole `Config`
5. **Bounded queues**: When the event loop falls behind, sessions wait for it, and then their peers do. What waits to be written to a peer is limited by the swarm
6. **Tasks have owners**: Dropping a `Client` ends all its tasks. A `CancellationToken` asks for a graceful stop
7. **No `_` arm for events, commands, messages and config enums**: A new variant makes the compiler list the places to update
8. **A `bool` only answers a yes/no question**: a function may return one if its name asks the question, like `contains`, or if the standard library does the same, like `insert`. Arguments, fields and outcomes with names of their own are enums

## Testing Strategy

- **Mock tracker**: Uses `wiremock` to stub tracker HTTP responses. For a UDP tracker, the test says what `UdpTracker` in the fixtures answers
- **Fixtures** (`src/fixtures.rs`): What several modules' tests share, such as temp folders and the "Alice in Wonderland" torrent with 6 pieces (32 KiB each)
- **Speed** (`client::tests::loopback_speed`, ignored by default): Results vary a lot between runs, so compare medians of several
- **CI** (`.github/workflows/ci.yml`): Formatting, clippy with warnings as errors, and all the tests, on Linux and macOS. The tests need IPv6 on loopback, and a user other than root

## Common Development Tasks

### Debugging Peer Communications
- Set `RUST_LOG=debug` to see all message exchanges: `<` is from the peer, `>` is to it. The keep-alives that we send are not logged
- With `RUST_LOG=info`, the log says who connects, why each session ends, and what the trackers and the DHT find
- Messages are read in `session/reader.rs` and written in `session/writer.rs`

### Performance Profiling
- Run `loopback_speed` before and after a change, several times each
- Monitor upload/download rates in `Stats`. They count block data only, averaged over `rate_window`
- Adjust the config values below

## Configuration

The app uses the defaults for everything but the folder. `Config` has a config for each part of the client, and `SwarmConfig` groups what the swarm needs by what it decides. A new value goes into one of those, unless several parts need it, like `port` and `peer_id`.

`Duration::MAX` and `NonZeroDuration::MAX` mean never, and `NonZeroUsize::MAX` or `usize::MAX` means no limit, as `MaxRate::Unlimited` does for a rate. The exceptions:
- `requests_per_peer`: Every request is a message, and with more than `max_unsent_messages` (10,000) waiting the swarm hangs up
- `read_buffer_size`: Every session allocates this much when it starts
- `rate_window`: Without a limit, it takes more and more memory
- `check_threads`: Without a limit, there is a thread for each piece

The waits that can't be 0 are `NonZeroDuration`s, and the rate in `MaxRate::AtMost` is a `RateCap` of at least 1 byte per second.

`Rates` in `core/transfer_rate.rs`. Only block data counts, and the limits hold on average: after a pause, a second's worth goes at once, and up to a block more:
- `total`: The limit for all peers together (default: no limit)
- `per_peer`: The limit for each peer by itself (default: no limit)
