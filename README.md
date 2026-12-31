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
    store["PieceStore<br/>checks and writes pieces"]
    network(["Network"])
    disk[("Disk")]

    app <-- "↓ start, stop<br/>↑ Stats" --> client
    client --> loop
    client -- "Stopped" --> discovery
    loop <-- "↓ Announce, SearchDht<br/>↑ Announced, AnnounceFailed<br/>↑ SearchEnded, PeerFound" --> discovery
    loop <-- "↓ Dial<br/>↑ Connected<br/>↑ DialFailed" --> transport
    loop <-- "↓ Send, HangUp<br/>↑ Received, Uploaded<br/>↑ Disconnected" --> session
    loop <-- "↓ Store<br/>↑ PieceStored<br/>↑ PieceCorrupt" --> store
    discovery <--> network
    transport <--> network
    session <--> network
    store <--> disk
```

One state machine, the `Swarm`, makes all the decisions: when to look for peers, which blocks to ask for, from whom, and whom to serve. It does no I/O. It is told what happened, and returns what to do:

```rust
fn handle(&mut self, now: Instant, event: Event) -> Vec<Command>
```

The event loop carries out the commands (↓ in the diagram). It doesn't wait for peers, trackers, the DHT or the disk. Tasks do that, and what comes of it is the next event (↑). The event loop also publishes the `Stats` for the app. When the event loop has ended, the client tells the trackers that we stopped.

| Part | Where | What it does |
| --- | --- | --- |
| App | `src/main.rs`, `src/ui/` | The binary. It shows the progress, and uses only the public API of the library, which is everything below |
| Client | `src/client/` | Finds the pieces that are on disk already, then starts the event loop, and stops it |
| Discovery | `src/discovery/` | Announces us and finds peers, through HTTP(S) and UDP trackers and the DHT, when the swarm asks for it. A private torrent uses only its trackers |
| Event loop | `src/client/event_loop.rs` | Turns whatever happens into events, and owns the tasks that announce, search, dial, talk to peers and store pieces |
| Swarm | `src/swarm/` | Knows every peer and every piece. `TrackerGroup` and `SearchWaits` say when to look for peers, `PieceOrder` ranks the pieces, and `Choker` chooses whom to serve |
| Transport | `src/transport.rs` | A trait that hands out byte streams to peers. `Tcp` is the only one so far |
| Session | `src/session/` | Checks what the peer sends, and passes it on to the swarm. It answers upload requests by itself, straight from the `PieceStore` |
| PieceStore | `src/storage/` | Writes a piece only if it matches its hash. It sees the torrent's files as one range of bytes |

### Design

- **Decisions apart from I/O**: Even the time is an argument, so the swarm's tests need no network, disk or clock. A simulation runs hundreds of random downloads for each piece order, and checks the rules that must always hold.
- **Policy apart from bookkeeping**: `PieceOrder` and `Choker` only rank or choose. A bad one can slow a download down, but can't lose a block.
- **Checked once**: Numbers from a peer or a `.torrent` file are checked where they come in, and become types that can't be wrong, such as `PieceIndex` and `BlockId`.
- **Bounded queues**: When the event loop falls behind, sessions stop reading, and their peers have to wait. When the disk does, no new piece is started.
- **Limits at two levels**: Downloads and uploads can each have a limit for all peers together, and one for each peer. A block goes only when both have room. The swarm asks for fewer blocks to keep to them, and uploads wait.
- **Tasks have owners**: Dropping a `Client` ends all its tasks.
- **Dependencies point one way**: `core` ← `bencoding`, `message` ← `metainfo` ← `geometry` ← `storage`, `swarm` ← `session`, `discovery` ← `client`. A module uses only those to its left, and gets only its own config, such as `SwarmConfig`.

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
