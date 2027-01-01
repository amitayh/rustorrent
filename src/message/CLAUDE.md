# Messages (`src/message/`)

- **MessageCodec** and **Handshake**: Encode/decode BitTorrent protocol messages
- **Message Types**: Keep-alive, Choke, Unchoke, Interested, NotInterested, Have, Bitfield, Request, Block (the spec calls it "piece"), Cancel, Port

## Adding a New Protocol Message
1. Add a variant to `Message` in `message/mod.rs`. The compiler lists the places in `message/codec.rs` and `session/reader.rs`
2. Add its ID and its decoding in `message/codec.rs`, which the compiler doesn't ask for
3. If the swarm has to know of it, add it to `FromPeer` in `swarm/event.rs` and handle it in `Swarm::received`
4. If we send it, add it to `ToPeer` too, and convert it in `session/writer.rs`. The swarm remembers what it sends in `swarm/outbox.rs`
5. Peers exchange the messages of an extension only when the handshake announces it: set its bit in `RESERVED` in `message/handshake.rs`. We don't read the bits of the peer yet
6. `Geometry::max_message_size` limits the length of what a peer may send. Raise it for a message that can be longer than a block and the bitfield
