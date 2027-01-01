# Rustorrent

An async BitTorrent client in Rust, built on [Tokio](https://tokio.rs). It downloads one torrent, and then seeds it.

## Architecture

```mermaid
flowchart TB
    app["App"]
    client["Client"]
    subgraph loop["Event loop"]
        swarm["Swarm<br/>decides, without I/O"]
    end
    discovery["Discovery<br/>trackers and DHT"]
    transport["Transport<br/>dials and accepts peers"]
    session["Sessions<br/>one for each peer"]
    store["PieceStore<br/>checks, writes and reads pieces"]
    network(["Network"])
    disk[("Disk")]

    app <-- "↓ start, stop<br/>↑ Stats" --> client
    client --> loop
    loop <-- "↓ Announce, SearchDht, StopDiscovery<br/>↑ Announced, AnnounceFailed<br/>↑ SearchEnded, PeerFound" --> discovery
    loop <-- "↓ Dial, Accept, Refuse<br/>↑ Incoming<br/>↑ Connected, ConnectFailed" --> transport
    loop <-- "↓ Send, HangUp<br/>↑ Received, Sent<br/>↑ Disconnected" --> session
    loop <-- "↓ Read, Store<br/>↑ BlockRead, ReadFailed<br/>↑ PieceStored, PieceCorrupt, StoreFailed" --> store
    discovery <--> network
    transport <--> network
    session <--> network
    store <--> disk
```

One state machine, the `Swarm`, makes all the decisions: when to look for peers, whom to connect to and when to hang up, which blocks to ask for and from whom, whom to serve, how fast, and how to stop. It does no I/O. It is told what happened, and returns what to do:

```rust
fn handle(&mut self, now: Instant, event: Event) -> Vec<Command>
```

The event loop carries out the commands (↓ in the diagram). It doesn't wait for peers, trackers, the DHT or the disk. Tasks do that, and what comes of it is the next event (↑). The event loop also tells the swarm about the time and the app's `stop`, and publishes the `Stats` for the app.

| Part | Where | What it does |
| --- | --- | --- |
| App | `src/main.rs`, `src/ui/` | The binary. It shows the progress, and uses only the public API of the library, which is everything below |
| Client | `src/client/` | Finds the pieces that are on disk already, then starts the event loop, and tells it to stop |
| Discovery | `src/discovery/` | Announces us and finds peers, through HTTP(S) and UDP trackers and the DHT, when the swarm asks for it. A private torrent uses only its trackers |
| Event loop | `src/client/event_loop.rs` | Turns whatever happens into events, and owns the tasks that announce, search, connect, talk to peers, and read and store pieces |
| Swarm | `src/swarm/` | Knows every peer and every piece. `TrackerGroup` and `SearchWaits` say when to look for peers, `PieceOrder` ranks the pieces, `Choker` chooses whom to serve, and `RateLimit` keeps to the speed limits |
| Transport | `src/transport.rs` | A trait that hands out byte streams to peers. `Tcp` is the only one so far |
| Session | `src/session/` | Checks what the peer sends and passes it on to the swarm, and writes what the swarm sends. It has no clock and no disk |
| PieceStore | `src/storage/` | Writes a piece only if it matches its hash, and reads the blocks to upload. It sees the torrent's files as one range of bytes |

### Design

- **Decisions apart from I/O**: Even the time is an argument, so the swarm's tests need no network, disk or clock. A simulation runs hundreds of random downloads for each piece order, and checks the rules that must always hold.
- **Policy apart from bookkeeping**: `PieceOrder` and `Choker` only rank or choose. A bad one can slow a download down, but can't lose a block.
- **Checked once**: Numbers from a peer or a `.torrent` file are checked where they come in, and become types that can't be wrong, such as `PieceIndex` and `BlockId`.
- **Bounded queues**: When the event loop falls behind, sessions stop reading, and their peers have to wait. When the disk does, no new piece is started.
- **Limits at two levels**: Downloads and uploads can each have a limit for all peers together, and one for each peer. A block goes only when both have room. To keep to them, the swarm waits before it asks a peer for a block, or reads one for a peer.
- **Stopping in steps**: The swarm ends the connections, waits for the complete pieces to be written, and then tells the trackers that we stopped. A `Client` that is dropped, or whose event loop panics, tells nobody.
- **Tasks have owners**: Dropping a `Client` ends all its tasks.
- **Dependencies point one way**: `core` ← `bencoding`, `message` ← `metainfo` ← `geometry` ← `storage`, `swarm` ← `session`, `discovery` ← `client`. A module uses only those to its left, and gets only its own config, such as `SwarmConfig`, or the values it needs.

## Contributing

Contributions are welcome! Please feel free to submit a Pull Request. For major changes, please open an issue first to discuss what you would like to change.

Please make sure to update tests as appropriate.

## Testing

Run the test suite:

```bash
cargo test
```

For more verbose output:

```bash
RUST_LOG=debug cargo test
```

## License

[MIT License](LICENSE)

## Status

This project is under active development. While it implements the core BitTorrent protocol, some advanced features are still in progress.

## Future Plans

- [ ] UPnP port mapping
- [ ] WebTorrent support
- [ ] Magnet link support
- [ ] Web interface
- [ ] Encryption support

## Contact

If you have any questions or feedback, please open an issue on the GitHub repository.
