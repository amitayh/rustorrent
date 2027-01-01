# Client (`src/client/`)

- **Client** (`client/mod.rs`): `start` binds the port, checks the files, and spawns the event loop; `stats` is a `watch` channel of `Stats`; `stop` ends everything and returns why the client failed, if it did
  - A client that is dropped, or whose event loop panics, tells no tracker that it stopped
- **Event loop** (`client/event_loop.rs`): Turns whatever happens into an `Event` for the swarm, and carries out its commands, until the swarm says `Finish`
  - Waits for events (one bounded channel for all tasks), incoming connections (a channel of their own, because they carry the socket), the time of `next_wakeup` and `stop`
  - Never waits for a peer, a tracker, the DHT or the disk: connections, reads, stores, announces and searches are tasks that it owns, all in one `JoinSet`. After `Finish` it aborts the ones that are left, and waits until they have ended
  - One task per connection does the dial or the accept, the handshake, and then the session. A `CancellationToken` for each carries out `HangUp`
  - A dial, an accept, an announce and a search report their end exactly once, also when they fail or panic. So does a read or a store that panics. A session always reports `Disconnected` as its last event, even after a panic
  - Before a `WakeUp`, it handles the events that are waiting already, so that a late tick doesn't blame a peer
  - Publishes the stats when the swarm says so

## Tests

- **Event loop** (`client/event_loop/tests.rs` with the harness, and `client/event_loop/tests/`): Whole downloads over an in-memory `Transport` and over TCP, of one file and of several. `FakeDiscovery` plays the trackers and the DHT
- **Client** (`client/tests.rs`): `Client` with a mock tracker
- **No real network**: Client tests call `Client::start_with`, which takes a builder of the DHT node as an argument, because `Client::start` searches the real DHT. Most of them pass one for a node that knows no other. The one that finds a peer through the DHT, and the DHT's own tests, run on `mainline` nodes on loopback

## Adding a Transport
1. Implement `Transport` in `transport.rs`. It can wrap another one, for example to encrypt
2. Whatever waits for something that the peer has to say, such as an exchange of keys, belongs in `complete`, and for peers that we dial in `dial`. In `accept`, one silent peer would keep all the others out. `connect_timeout` limits `dial` and `complete`, but not `accept`
3. If `complete` has something to do, make `Incoming` a type of its own that is not a byte stream. Only then does the compiler notice when a wrapper forgets to call the inner transport's `complete`
4. Use it in the place of `Tcp` in `Client::start_with`. The port comes from `Tcp::port`, which is not part of the trait, so read it before wrapping the `Tcp`

## Configuration

`Config` in `client/config.rs`:
- `folder`: Folder the files are saved in (`<folder>/<name>`, or `<folder>/<name>/...` for many files)
- `port`: Server listening port (default: 6881; 0 picks a free one)
- `peer_id`: What we call ourselves (default: random). Two clients of the same torrent need different ones, or they refuse each other. A cloned `Config` has the same one

`NetworkConfig` in `client/config.rs`, as `Config::network`:
- `accept_retry`: The wait after an error while accepting (default: 1 s)
- `read_buffer_size`: The most bytes one read takes from a connection, unless a message is longer (default: 256 KiB)
