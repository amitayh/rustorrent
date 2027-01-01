# Discovery (`src/discovery/`)

- Does what the swarm asks for, when the swarm says so. It uses a few of the swarm's types, such as `Announce`. The swarm knows nothing of discovery
- **Discovery** (`discovery/mod.rs`): A trait, like `Transport`, so that the event loop's tests can play the trackers and the DHT. `Sources` is the real one. The answer of an announce becomes `Announced`, and the DHT sends `PeerFound` into the channel of all events
- **Tiers** (`discovery/tiers.rs`): Decides which trackers are in a group. Every tier is a group, but all tiers of a private torrent make one together (BEP 27). The order within a tier is random. A tracker that is neither HTTP(S) nor UDP is left out
- **Tracker** (`discovery/tracker.rs`): `Trackers` sends one announce to the tracker of a `TrackerId`, within the time that the swarm gives it. URLs, which may hold a passkey, stay here. The log names a tracker by its host only
- **HTTP** (`discovery/http.rs`): Sends one announce over HTTP(S), and reads the answer
- **UDP** (`discovery/udp.rs`): The same over UDP (BEP 15). Every announce has its own socket and connection id. A request that isn't answered is sent again, and packets that can't be the answer are ignored
- **DHT** (`discovery/dht.rs`): Announces us on the mainline DHT and looks up peers, once for each search. One node does all the searches. If it can't reach the DHT, the next search starts a new one, because a node looks up its entry points only when it starts

## Adding a Source of Peers
1. Write the work in `discovery/`. It sends each address that it finds as `Event::PeerFound` into the channel of all events, like `dht::Node::search`. It may be dropped at any `await`, when the client stops
2. The swarm decides when: add a `Command` and the `Event` that answers it in `swarm/event.rs`, send it from `Finder` in `swarm/finding.rs`, through a method of `Swarm` that asks only while running, like `Swarm::search`, and keep the waits in the swarm, like `SearchWaits`. The new command is sent only if the swarm asks for it on `Started` and in `Swarm::tick`, and the compiler doesn't point there. A private torrent may use only its trackers, so never ask for it then. Once stopping, don't ask either, and make `has_ended` in `swarm/shutdown.rs` wait for the answer, which the compiler doesn't point to
3. Add a method to `Discovery` and `Sources`, and spawn it in the event loop, like `search_dht`: it ends at `StopDiscovery`, and reports its end even when it panics
4. If it leaves the machine, pass it into `start_with` from `Client::start`, as the builder of the DHT node is. Made inside, it would make the client tests use the real network

## Adding Tracker Features
- Modify `discovery/request.rs` for new announce parameters, and send them in `discovery/http.rs`
- Update `discovery/response.rs` for additional fields in the answer, and parse them in `discovery/http.rs`
- For another protocol, add a variant to `TrackerUrl` in `discovery/tracker.rs`, and a file next to `discovery/udp.rs`
- When to announce, and to which tracker of a group, is in `swarm/tracker_group.rs`
- What goes into an announce: the swarm says the event, the progress, the token and the time limit, in `Announce` in `swarm/event.rs`. `discovery/tracker.rs` adds the rest
- What the swarm has to know of the answer goes to it in `Event::Announced`, which the event loop makes of what `Discovery::announce` returns
- Which trackers are used, and which of them at the same time, is in `discovery/tiers.rs`

## Configuration

`TrackerConfig` in `discovery/config.rs`, as `Config::tracker`:
- `first_resend`: The first wait for an answer over UDP, before the request is sent again. It doubles each time (default: 3 s)
- `max_answer_bytes`: The longest answer we read from a tracker over HTTP (default: 1 MiB)
