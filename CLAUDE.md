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

- **Library** (`src/lib.rs`): the core. Its modules are private; it exports only what an application needs: `Client`, `Config` with its `TrackerConfig`, `NetworkConfig`, `StorageConfig` and `SwarmConfig`, `AnnounceConfig`, `SearchConfig`, `ConnectConfig`, `DownloadConfig` and `UploadConfig` of `SwarmConfig`, `Rates`, `PieceOrder`, `PeerId`, `Metainfo`, `Stats`, `Traffic`, `Phase`, `TransferRate` and `MaxRate`.
- **Binary** (`src/main.rs`, `src/ui/`): parses arguments, sets up logging, runs the client and shows its progress. It uses only the library's public API, so the core knows nothing of the UI.

### High-Level Design

The client runs one torrent. All decisions about peers, pieces and trackers are made in one place, the `Swarm`, which does no I/O: it is told what happened (an `Event`) and returns what to do (`Command`s). What depends on the time or on a limit that tasks share is its decision too. Only the details of one job of I/O stay in its task, such as when UDP sends a request again, or the pause after a failed accept. The event loop around it does the work, with tasks that each do one thing they were told and report how it went. The core workflow is:

1. **Metainfo Parsing** → **Checking the Files on Disk** → **Peer Discovery** (tracker and DHT) → **Block Downloading** → **Verifying and Storing Pieces** → **Seeding**

### Key Components

#### 1. **Client** (`src/client/`)
- **Client** (`client/mod.rs`): `start` checks the config, binds the port, checks the files, and spawns the event loop; `stats` is a `watch` channel of `Stats`; `stop` ends everything and returns why the client failed, if it did
  - A client that is dropped, or whose event loop panics, tells no tracker that it stopped
- **Event loop** (`client/event_loop.rs`): Turns whatever happens into an `Event` for the swarm, and carries out its commands, until the swarm says `Finish`
  - Waits for events (one bounded channel for all tasks), incoming connections (a channel of their own, because they carry the socket), the time of `next_wakeup` and `stop`
  - Never waits for a peer, a tracker, the DHT or the disk: connections, reads, stores, announces and searches are tasks that it owns, all in one `JoinSet`. After `Finish` it aborts the ones that are left, and waits until they have ended
  - One task per connection does the dial or the accept, the handshake, and then the session. A `CancellationToken` for each carries out `HangUp`
  - A dial, an accept, an announce and a search report their end exactly once, also when they fail or panic. So does a read or a store that panics. A session always reports `Disconnected` as its last event, even after a panic
  - Before a `WakeUp`, it handles the events that are waiting already, so that a late tick doesn't blame a peer
  - Publishes the stats when the swarm says so

#### 2. **Swarm** (`src/swarm/`)
- **Swarm** (`swarm/mod.rs`): A state machine that knows every connection, peer, piece and group of trackers. `handle(now, event)` returns the commands, and `next_wakeup` says when the next `WakeUp` is due: at the next tick, or before that when a rate limit has room again
- **Ticks** (`tick` in `swarm/mod.rs`): The regular work, such as rates, timeouts, choking rounds, stalls and looking for peers. The first `WakeUp` that comes `tick_interval` after the last tick, or later, is the next one. No other event is a tick, and ticks that were missed are not made up for
- **Events and commands** (`swarm/event.rs`): `Event`, `Command` (`Announce`, `SearchDht`, `Dial`, `Accept`, `Refuse`, `Send`, `Read`, `Store`, `HangUp`, `StopDiscovery`, `Publish`, `Finish`), and the messages from and to a peer (`FromPeer`, `ToPeer`)
  - `Started` starts the search for peers. `Announce` is answered by `Announced`, with the peers that the tracker knows, or by `AnnounceFailed`. `SearchDht` is answered by `SearchEnded`, and the peers that it finds come as `PeerFound` as it goes
  - The swarm makes every `SessionId`. An id names one connection, from its dial or accept to its end, which is `ConnectFailed` or `Disconnected`
  - `Incoming` says that a peer dialed us. It is the event that asks the swarm a question, and `Accept` or `Refuse` answers it
  - `Dial` and `Accept` are answered by `Connected` or `ConnectFailed`. `Send` is followed by `Sent`, which says how many messages are written. `Read` is answered by `BlockRead` or `ReadFailed`, and `Store` by `PieceStored`, `PieceCorrupt` or `StoreFailed`
  - `Dial`, `Accept` and `Announce` carry their time limit
  - The swarm knows a tracker only by its `TrackerId`, and by the `TrackerToken` that the tracker calls us, which it only stores and hands back
- **Connections** (`swarm/connections.rs`): Whom to dial, whom to let in, and when to hang up. At most `max_connections` at once, with those that are not ready yet. A free place goes to an address that is due before it goes to a peer that dials us. A connection that was hung up on keeps its place until it has ended, and what its peer sent still counts
- **Timeouts** (`check_connections` in `swarm/connections.rs`): On each tick, the swarm hangs up on a peer that sent nothing for `idle_timeout`, or took no message of ours for that long while some wait, and sends a keep-alive to one that got nothing for `keep_alive_interval`. `idle_timeout` has to be over at the tick before already, so that a process that was paused doesn't blame every peer
- **Outbox** (`swarm/outbox.rs`): What a session was told to send and has not reported as sent. With more than `max_unsent_messages` of that, besides a `Have` for every piece, the swarm hangs up at once
- **Finding peers** (`swarm/finding.rs`): Sends the announces and searches that are due
- **TrackerGroup** (`swarm/tracker_group.rs`): The trackers of one group. Announces to one of them at a time, on the interval that the tracker asks for. When it fails, the next one is tried at once, and the one that answers goes to the front. The growing delays come only when all of them have failed
- **SearchWaits** (`swarm/search_waits.rs`): When the next DHT search is due: on an interval, and sooner while no peer is connected. While we seed, a peer that connects doesn't make it hurry again: it may be a seeder, which we hang up on. A private torrent stays off the DHT, because the swarm never asks for a search then
- **Backoff** (`swarm/backoff.rs`): A wait that doubles each time, up to a maximum. `TrackerGroup` and `SearchWaits` use it
- **PieceStates** (`swarm/piece_states.rs`): Which pieces we have, which are active, and who was asked for each block
- **PieceOrder** (`swarm/order.rs`): Ranks the pieces: `RarestFirst` or `InOrder`. Active pieces always go before new ones
- **Stores** (`swarm/stores.rs`): Complete pieces on their way to the disk. At most `max_concurrent_stores` are there at once, and the others wait here
- **Addresses** (`swarm/addresses.rs`): Where peers were found, and when to dial each one. An address that is due stays due while there is no room. One that fails is dialed again later and later, and then forgotten. Peers that dial us are not in there, unless their address was found too
- **Availability** (`swarm/availability.rs`): How many connected peers have each piece
- **Peer** (`swarm/peer.rs`): What the swarm knows about the peer of one session
- **Choker** (`swarm/choker.rs`): Chooses whom to serve: the fastest interested peers, plus a random one that changes every few rounds. Peers are ranked by what they give us while leeching, and by what they take while seeding
- **Uploads** (`swarm/uploads.rs`, with `swarm/serving.rs` for the reads): What each peer asked us for, until its session has sent it
  - Only pieces that we have are queued, without repeats, at most `max_requests` of them waiting to be read, and nothing from a peer that we choke
  - At most `reads_ahead` blocks of a peer are between `Read` and `Sent`. A read that was cancelled counts until the disk answers
  - A peer gets its blocks in the order it asked. When the total limit holds blocks back, the peer whose last read is the longest ago goes first
  - A cancel and a choke drop what waits or is being read. A block that the session already has still goes out
  - A block that can't be read is skipped, with one warning per session
- **Rate limits** (`swarm/rate_limit.rs`): `RateLimit` is arithmetic: a rate, and the time at which it is full again. There is one for all peers and one for each peer, for downloads and for uploads. A block goes when both have room, any room is enough, and it counts for both. A second's worth can be saved up
  - A request takes its size from the download limits, and gives it back when we stop waiting for the block. What arrives unasked takes from them too
  - A read takes its size from the upload limits, and nothing gives it back, or a peer could make the disk read any amount by asking and cancelling
  - When a limit holds something back, `next_wakeup` is no later than the time at which it has room. The first `handle` at that time or later offers the room to everyone, whatever its event is
- **Stats** (`swarm/stats.rs`): Torrent-wide progress and rates, and the `Phase`: `Leeching` or `Seeding`. The swarm decides when to publish them, with `Publish`: at every tick, when the download is complete, and right before `Finish`
- **Stalls**: A peer that delivers nothing for `stall_timeout` loses its requests to others, and gets one at a time until it delivers again
- **Seeders**: Once we have every piece, the swarm hangs up on every peer that has them too, and forgets its address until it is found again. Neither side needs the other, and the peer would take the place of one that needs us
- **End game**: Once every missing block is requested, peers with free slots are asked for copies of blocks in flight at others. The first to arrive wins, and the others are cancelled
- **Stopping** (`swarm/shutdown.rs`): One step after the other
  1. `Stop`: `HangUp` for every connection, and `StopDiscovery`. From here on whoever dials is refused, nothing new is dialed, searched or uploaded, and nothing is announced before step 4
  2. Every connection ends, and every announce and search answers. Blocks that had arrived still count, and a tracker whose answer had arrived counts as one that has answered
  3. Complete pieces are written. If one fails, the others are still tried, and the first error is the result
  4. Every tracker that has ever answered hears "stopped" with the last numbers, all at once, within `stop_timeout`
  5. `Finish`, the last command, right after the last stats
  - A piece that can't be written ends the client, with an error that names the file. If it fails before `Stop`, the same steps follow, but the pieces that wait for the disk, and those that are completed later, are given up

#### 3. **Session** (`src/session/`)
- One connection to a peer, over any byte stream: translates between the wire and the swarm. It has no clock and no disk, and decides nothing
- Two loops over the two halves of the stream, in one task, so that each goes on while the other waits. A hang-up ends both
- **Handshake** (`session/handshake.rs`): Refuses a peer with another torrent, and ourselves: whoever tells us about peers may know our own address too
- **Reader** (`session/reader.rs`): Checks every message against the torrent. A `Have`, bitfield or block that can't belong to it ends the session. A `Port`, or a request or cancel for a range that the torrent doesn't have, only shows that the peer is there, like a keep-alive
- **Writer** (`session/writer.rs`): Writes what the swarm sends, all that is ready at once, and reports with `Sent` how many messages are written. After a failed write the reader goes on: the peer may have hung up after its last blocks

#### 4. **Discovery** (`src/discovery/`)
- Does what the swarm asks for, when the swarm says so. It uses a few of the swarm's types, such as `Announce`. The swarm knows nothing of discovery
- **Discovery** (`discovery/mod.rs`): A trait, like `Transport`, so that the event loop's tests can play the trackers and the DHT. `Sources` is the real one. The answer of an announce becomes `Announced`, and the DHT sends `PeerFound` into the channel of all events
- **Tiers** (`discovery/tiers.rs`): Decides which trackers are in a group. Every tier is a group, but all tiers of a private torrent make one together (BEP 27). The order within a tier is random. A tracker that is neither HTTP(S) nor UDP is left out
- **Tracker** (`discovery/tracker.rs`): `Trackers` sends one announce to the tracker of a `TrackerId`, within the time that the swarm gives it. URLs, which may hold a passkey, stay here. The log names a tracker by its host only
- **HTTP** (`discovery/http.rs`): Sends one announce over HTTP(S), and reads the answer
- **UDP** (`discovery/udp.rs`): The same over UDP (BEP 15). Every announce has its own socket and connection id. A request that isn't answered is sent again, and packets that can't be the answer are ignored
- **DHT** (`discovery/dht.rs`): Announces us on the mainline DHT and looks up peers, once for each search. One node does all the searches. If it can't reach the DHT, the next search starts a new one, because a node looks up its entry points only when it starts

#### 5. **Storage** (`src/storage/`)
- **PieceStore** (`storage/piece_store.rs`): Finds the valid pieces at start by hashing the files, writes pieces that match their SHA-1, and reads blocks to upload. Its calls block the thread
- **TorrentFiles** (`storage/torrent_files.rs`): The torrent's files as one range of bytes, across file boundaries. Missing files are created and short ones extended (sparse); one that is too long is an error, and is never cut

#### 6. **Geometry** (`src/geometry.rs`)
- Which piece, block or bytes: `PieceIndex`, `BlockId`, `ByteRange`, `PieceSet`. Only `Geometry` makes these, from checked numbers, so they always name something that the torrent has
- `WireRange` is the unchecked form, as sent by a peer. The bytes themselves are always called `data`

#### 7. **Transport** (`src/transport.rs`)
- **Transport**: Dials and accepts peers, and hands out byte streams. **Tcp** is the real one. It listens on IPv6 and IPv4, or only on IPv4 where there is no IPv6
- Accepting has two steps: `accept` waits for the next peer, and `complete` gets it ready to talk. The event loop accepts one peer after the other, and asks the swarm about each. It completes the ones that the swarm takes, each in its own task, together with the handshake

#### 8. **Message Protocol** (`src/message/`)
- **MessageCodec** and **Handshake**: Encode/decode BitTorrent protocol messages
- **Message Types**: Keep-alive, Choke, Unchoke, Interested, NotInterested, Have, Bitfield, Request, Block (the spec calls it "piece"), Cancel, Port

#### 9. **Metainfo** (`src/metainfo/`) and **Bencoding** (`src/bencoding/`)
- **Metainfo**: The parsed `.torrent` file: the tiers of trackers, from `announce-list` or else `announce`, and `Info`. A tracker that can't be read is left out
- **Info**: The info dictionary: info hash, piece length, piece hashes, the `Visibility` (`Public` or `Private`), and the files as a list of `FileEntry`, each with its path in the download folder. Every path starts with the torrent's name
- **Value** (`bencoding/value.rs`): Bencoded data, in `.torrent` files and the answers of HTTP trackers

#### 10. **Core Utilities** (`src/core/`)
- The `Sha1` and `Md5` hash types, `PeerId`, `TransferRate` / `RollingRate` (averaged over a sliding window), and the limits of a config: `MaxRate` (`Unlimited`, or `AtMost` some `TransferRate`) and `Rates`
- **Stream** (`core/stream.rs`): What a connection to a peer is: a byte stream both ways that a task can own. Transports hand these out, and sessions and handshakes run over them

#### 11. **Terminal UI** (`src/ui/`, binary only)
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

- **Swarm** (`swarm/tests.rs`, and `swarm/tests/` for uploads, timeouts and stopping): Single events and their commands. The time is made up. The types of the swarm, such as `TrackerGroup`, `Uploads`, `Outbox` and `RateLimit`, have tests of their own
- **Simulation** (`swarm/simulation.rs`): 500 random downloads for each piece order and each way to end: told to stop when done, early, or while storing, or by a write that fails. Simulated peers download and upload, go silent or stop reading, and dial us; the disk answers late and fails. `Rules` in `swarm/simulation.rs` checks what must always hold, and `swarm/simulation/` has the rules for customers, places, the disk and stopping
- **Session** (`session/tests.rs`): One session over an in-memory stream, where the test plays the peer and the swarm
- **Event loop** (`client/event_loop/tests.rs`): Whole downloads over an in-memory `Transport` and over TCP, of one file and of several. `FakeDiscovery` plays the trackers and the DHT
- **Client** (`client/tests.rs`): `Client` with a mock tracker
- **Mock tracker**: Uses `wiremock` to stub tracker HTTP responses. For a UDP tracker, the test says what `UdpTracker` in the fixtures answers
- **No real network**: Client tests call `Client::start_with`, which takes a builder of the DHT node as an argument, because `Client::start` searches the real DHT. Most of them pass one for a node that knows no other. The one that finds a peer through the DHT, and the DHT's own tests, run on `mainline` nodes on loopback
- **Fixtures** (`src/fixtures.rs`): What several modules' tests share, such as temp folders and the "Alice in Wonderland" torrent with 6 pieces (32 KiB each)
- **Speed** (`client::tests::loopback_speed`, ignored by default): Results vary a lot between runs, so compare medians of several
- **CI** (`.github/workflows/ci.yml`): Formatting, clippy with warnings as errors, and all the tests, on Linux and macOS. The tests need IPv6 on loopback, and a user other than root

## Common Development Tasks

### Adding a Piece Order
1. Add a variant to `PieceOrder` in `swarm/order.rs`, and its arm in `rank`: the lowest rank goes first
2. Add its test to `swarm/simulation.rs`, next to `every_random_download_finishes_in_order`
3. Select it with `DownloadConfig::piece_order`. The app uses the default config, so `main.rs` has to set it in `Config::swarm`

An order that follows something that changes, such as a playback position, also needs an `Event` and a way to send it in through `Client`.

### Changing Who Is Unchoked
- `Choker::rechoke` in `swarm/choker.rs` gets the interested peers with their rates, and returns the ones to serve

### Adding a Transport
1. Implement `Transport` in `transport.rs`. It can wrap another one, for example to encrypt
2. Whatever waits for something that the peer has to say, such as an exchange of keys, belongs in `complete`, and for peers that we dial in `dial`. In `accept`, one silent peer would keep all the others out. `connect_timeout` limits `dial` and `complete`, but not `accept`
3. If `complete` has something to do, make `Incoming` a type of its own that is not a byte stream. Only then does the compiler notice when a wrapper forgets to call the inner transport's `complete`
4. Use it in the place of `Tcp` in `Client::start_with`. The port comes from `Tcp::port`, which is not part of the trait, so read it before wrapping the `Tcp`

### Adding a Source of Peers
1. Write the work in `discovery/`. It sends each address that it finds as `Event::PeerFound` into the channel of all events, like `dht::Node::search`. It may be dropped at any `await`, when the client stops
2. The swarm decides when: add a `Command` and the `Event` that answers it in `swarm/event.rs`, send it from `swarm/finding.rs`, and keep the waits in the swarm, like `SearchWaits`. The new command is sent only if the swarm asks for it on `Started` and in `Swarm::tick`, and the compiler doesn't point there. A private torrent may use only its trackers, so never ask for it then. Once stopping, don't ask either, and make `has_ended` in `swarm/shutdown.rs` wait for the answer, which the compiler doesn't point to
3. Add a method to `Discovery` and `Sources`, and spawn it in the event loop, like `search_dht`: it ends at `StopDiscovery`, and reports its end even when it panics
4. If it leaves the machine, pass it into `start_with` from `Client::start`, as the builder of the DHT node is. Made inside, it would make the client tests use the real network

### Adding a New Protocol Message
1. Add a variant to `Message` in `message/mod.rs`. The compiler lists the places in `message/codec.rs` and `session/reader.rs`
2. Add its ID and its decoding in `message/codec.rs`, which the compiler doesn't ask for
3. If the swarm has to know of it, add it to `FromPeer` in `swarm/event.rs` and handle it in `Swarm::received`
4. If we send it, add it to `ToPeer` too, and convert it in `session/writer.rs`. The swarm remembers what it sends in `swarm/outbox.rs`
5. Peers exchange the messages of an extension only when the handshake announces it: set its bit in `RESERVED` in `message/handshake.rs`. We don't read the bits of the peer yet
6. `Geometry::max_message_size` limits the length of what a peer may send. Raise it for a message that can be longer than a block and the bitfield

### Adding Tracker Features
- Modify `discovery/request.rs` for new announce parameters, and send them in `discovery/http.rs`
- Update `discovery/response.rs` for additional fields in the answer, and parse them in `discovery/http.rs`
- For another protocol, add a variant to `TrackerUrl` in `discovery/tracker.rs`, and a file next to `discovery/udp.rs`
- When to announce, and to which tracker of a group, is in `swarm/tracker_group.rs`
- What goes into an announce: the swarm says the event, the progress, the token and the time limit, in `Announce` in `swarm/event.rs`. `discovery/tracker.rs` adds the rest
- What the swarm has to know of the answer goes to it in `Event::Announced`, which the event loop makes of what `Discovery::announce` returns
- Which trackers are used, and which of them at the same time, is in `discovery/tiers.rs`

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

`Duration::MAX` means never, and `NonZeroUsize::MAX` or `usize::MAX` means no limit, as `MaxRate::Unlimited` does for a rate. The exceptions:
- `requests_per_peer`: Every request is a message, and with more than `max_unsent_messages` (10,000) waiting the swarm hangs up
- `read_buffer_size`: Every session allocates this much when it starts
- `rate_window`: Without a limit, it takes more and more memory
- `check_threads`: Without a limit, there is a thread for each piece

`Client::start` returns an error for a `tick_interval`, `first_retry`, `first_resend`, `accept_retry` or `first_redial` of 0, and for a rate below 1 byte per second.

`Config` in `client/config.rs`:
- `folder`: Folder the files are saved in (`<folder>/<name>`, or `<folder>/<name>/...` for many files)
- `port`: Server listening port (default: 6881; 0 picks a free one)
- `peer_id`: What we call ourselves (default: random). Two clients of the same torrent need different ones, or they refuse each other. A cloned `Config` has the same one

`SwarmConfig` in `swarm/config.rs`, as `Config::swarm`:
- `announcing`, `searching`, `connecting`, `downloading`, `uploading`: The groups below
- `rate_window`: Transfer rates are averages over this long (default: 10 s)
- `tick_interval`: How often the stats are published, and time-based decisions are made (default: 1 s; 0 is an error). The times in those groups are only as exact as this, but for `connect_timeout` and the timeouts of announces. With `Duration::MAX`, silent peers are never hung up on and no keep-alive goes out. The speed limits don't wait for ticks

`AnnounceConfig` in `swarm/config.rs`, as `SwarmConfig::announcing`:
- `first_retry`: The wait after all trackers of a group failed for the first time, and the shortest wait after an announce that was answered (default: 15 s; 0 is an error)
- `max_retry`: The wait doubles each time that all of them fail again, up to this (default: 30 min)
- `max_interval`: The longest wait a tracker can ask for (default: 3 h)
- `timeout`: Time allowed for each announce but the last (default: 15 s)
- `stop_timeout`: Time allowed for the last announce, "stopped", which holds up shutdown (default: 5 s)

`SearchConfig` in `swarm/config.rs`, as `SwarmConfig::searching`:
- `interval`: The time from one search to the next, while a peer is connected (default: 15 min)
- `first_retry`: The first wait while no peer is connected. It doubles up to `interval`, and no other wait is shorter. A peer that connects starts the waits over, but not while we seed (default: 1 min; 0 is an error)

`ConnectConfig` in `swarm/config.rs`, as `SwarmConfig::connecting`:
- `max_connections`: The most connections at once, with those that are not ready yet. With this many, a peer that dials us is refused, and our own dials wait for the next free place. Keep it above `max_peers`, or there may be no room for peers that dial us (default: 150)
- `max_peers`: Nobody is dialed while this many peers are connected or being dialed. Peers that dial us count, but are refused only when there are `max_connections` (default: 100)
- `connect_timeout`: Time allowed to connect and complete the handshake (default: 10 s)
- `first_redial`: The wait before a lost or failed address is dialed again. It doubles with every failure in a row, and a connection that is lost sooner than this is one too (default: 1 min; 0 is an error)
- `max_failed_dials`: After this many failures in a row, an address is forgotten until it is found again (default: 5)
- `max_addresses`: The most addresses to remember; more are ignored (default: 1000)
- `idle_timeout`: Hang up on a peer that sends nothing, or takes no whole message of what we send, for this long. So a peer has to take each block within it (default: 4 min)
- `keep_alive_interval`: Send a keep-alive after this long without sending anything (default: 2 min)
- `max_unsent_messages`: Hang up when more than this waits to be written, besides a `Have` for every piece (default: 10,000)

`DownloadConfig` in `swarm/config.rs`, as `SwarmConfig::downloading`:
- `rates`: The `Rates` at which peers send us blocks. We ask for no more than that
- `requests_per_peer`: The most blocks one peer is asked for at a time (default: 64). Keep it well below `max_unsent_messages`, 10,000 by default
- `end_game_requesters`: In end game, the most peers one block is requested from at once (default: 2)
- `piece_order`: Which pieces to download first (default: `RarestFirst`)
- `max_storing_bytes`: No piece is started while this much waits for the disk (default: 64 MiB)
- `max_concurrent_stores`: The most pieces hashed and written to disk at once (default: one per core)
- `stall_timeout`: How long a peer may deliver nothing while it has requests (default: 30 s)

`UploadConfig` in `swarm/config.rs`, as `SwarmConfig::uploading`:
- `rates`: The `Rates` at which we send blocks. With a total of less than about 10 KB/s, peers may stop waiting for them
- `slots`: How many of the fastest peers we serve, besides the random one (default: 3)
- `choking_interval`: How often to re-evaluate choking (default: 10 s)
- `rounds_per_rotation`: How many choking rounds the random peer keeps its slot (default: 3)
- `max_requests`: The most upload requests of one peer that wait to be read; more are ignored (default: 250)
- `reads_ahead`: The most blocks read from disk for a peer and not sent yet (default: 4)

`Rates` in `core/transfer_rate.rs`. Only block data counts, and the limits hold on average: after a pause, a second's worth goes at once, and up to a block more. Less than 1 byte per second is an error:
- `total`: The limit for all peers together (default: no limit)
- `per_peer`: The limit for each peer by itself (default: no limit)

`TrackerConfig` in `discovery/config.rs`, as `Config::tracker`:
- `first_resend`: The first wait for an answer over UDP, before the request is sent again. It doubles each time (default: 3 s; 0 is an error)
- `max_answer_bytes`: The longest answer we read from a tracker over HTTP (default: 1 MiB)

`NetworkConfig` in `client/config.rs`, as `Config::network`:
- `accept_retry`: The wait after an error while accepting (default: 1 s; 0 is an error)
- `read_buffer_size`: The most bytes one read takes from a connection, unless a message is longer (default: 256 KiB)

`StorageConfig` in `storage/config.rs`, as `Config::storage`:
- `write_size`: The most bytes one write takes, but at least a block (default: 512 KiB)
- `read_size`: How much of a piece is read at once to hash it at start (default: 256 KiB)
- `check_threads`: How many threads hash the files at start (default: one per core)
