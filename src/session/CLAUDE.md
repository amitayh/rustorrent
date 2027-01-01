# Session (`src/session/`)

- One connection to a peer, over any byte stream: translates between the wire and the swarm. It has no clock and no disk, and decides nothing
- Two loops over the two halves of the stream, in one task, so that each goes on while the other waits. A hang-up ends both
- **Handshake** (`session/handshake.rs`): Refuses a peer with another torrent, and ourselves: whoever tells us about peers may know our own address too
- **Reader** (`session/reader.rs`): Checks every message against the torrent. A `Have`, bitfield or block that can't belong to it ends the session. A `Port`, or a request or cancel for a range that the torrent doesn't have, only shows that the peer is there, like a keep-alive
- **Writer** (`session/writer.rs`): Writes what the swarm sends, all that is ready at once, and reports with `Sent` how many messages are written. After a failed write the reader goes on: the peer may have hung up after its last blocks

## Tests

- **Session** (`session/tests.rs`): One session over an in-memory stream, where the test plays the peer and the swarm
