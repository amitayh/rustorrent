# Swarm (`src/swarm/`)

- **Swarm** (`swarm/mod.rs`): A state machine that knows every connection, peer, piece and group of trackers. `handle(now, event)` returns the commands, and `next_wakeup` says when the next `WakeUp` is due: at the next tick, or before that when a rate limit has room again. Its parts are `Connections`, `Peers`, `Finder`, `Downloading`, `Uploading` and `Shutdown`. `Swarm` itself hands each event to them, and does what takes more than one, such as connecting and disconnecting, ticks, and stats
- **Ticks** (`tick` in `swarm/mod.rs`): The regular work, such as rates, timeouts, choking rounds, stalls and looking for peers. The first `WakeUp` that comes `tick_interval` after the last tick, or later, is the next one. No other event is a tick, and ticks that were missed are not made up for
- **Events and commands** (`swarm/event.rs`): `Event`, `Command` (`Announce`, `SearchDht`, `Dial`, `Accept`, `Refuse`, `Send`, `Read`, `Store`, `HangUp`, `StopDiscovery`, `Publish`, `Finish`), and the messages from and to a peer (`FromPeer`, `ToPeer`)
  - `Started` starts the search for peers. `Announce` is answered by `Announced`, with the peers that the tracker knows, or by `AnnounceFailed`. `SearchDht` is answered by `SearchEnded`, and the peers that it finds come as `PeerFound` as it goes
  - The swarm makes every `SessionId`. An id names one connection, from its dial or accept to its end, which is `ConnectFailed` or `Disconnected`
  - `Incoming` says that a peer dialed us. It is the event that asks the swarm a question, and `Accept` or `Refuse` answers it
  - `Dial` and `Accept` are answered by `Connected` or `ConnectFailed`. `Send` is followed by `Sent`, which says how many messages are written. `Read` is answered by `BlockRead` or `ReadFailed`, and `Store` by `PieceStored`, `PieceCorrupt` or `StoreFailed`
  - `Dial`, `Accept` and `Announce` carry their time limit
  - The swarm knows a tracker only by its `TrackerId`, and by the `TrackerToken` that the tracker calls us, which it only stores and hands back
- **Connections** (`swarm/connections.rs`): Every connection, with its address and how far it is, and the `Addresses`. Decides whom to dial and whom to let in. At most `max_connections` at once, with those that are not ready yet. A free place goes to an address that is due before it goes to a peer that dials us. `close` hangs up on the ones that are not ready, and from then on there is no room for any. A connection that was hung up on keeps its place until it has ended, and what its peer sent still counts
- **Peers** (`swarm/peers.rs`): The sessions that have not ended. Sends `HangUp`, once for each, notes in their outboxes what is sent, and checks the timeouts. A session that was hung up on stays until it has ended
- **Timeouts** (`check_timeouts` in `swarm/peers.rs`): On each tick, the swarm hangs up on a peer that sent nothing for `idle_timeout`, or took no message of ours for that long while some wait, and sends a keep-alive to one that got nothing for `keep_alive_interval`. `idle_timeout` has to be over at the tick before already, so that a process that was paused doesn't blame every peer
- **Outbox** (`swarm/outbox.rs`): What a session was told to send and has not reported as sent. With more than `max_unsent_messages` of that, besides a `Have` for every piece, the swarm hangs up at once
- **Finder** (`swarm/finding.rs`): The `TrackerGroup`s and the `SearchWaits`. Says which announces and searches are due, takes their answers, and says what the trackers hear when we stop
- **TrackerGroup** (`swarm/tracker_group.rs`): The trackers of one group. Announces to one of them at a time, on the interval that the tracker asks for. When it fails, the next one is tried at once, and the one that answers goes to the front. The growing delays come only when all of them have failed
- **SearchWaits** (`swarm/search_waits.rs`): When the next DHT search is due: on an interval, and sooner while no peer is connected. While we seed, a peer that connects doesn't make it hurry again: it may be a seeder, which we hang up on. A private torrent stays off the DHT, because the swarm never asks for a search then
- **Backoff** (`swarm/backoff.rs`): A wait that doubles each time, up to a maximum. `TrackerGroup` and `SearchWaits` use it
- **Downloading** (`swarm/downloading.rs`): The pieces on their way from the peers to the disk: what to ask whom for, and what came of it. It owns the `PieceStates`, the `Stores`, the `Availability`, the total download limit, and what was downloaded
- **PieceStates** (`swarm/piece_states.rs`): Which pieces we have, which are active, who was asked for each block, and how many blocks each peer still owes us and since when
- **PieceOrder** (`swarm/order.rs`): Ranks the pieces: `RarestFirst` or `InOrder`. Active pieces always go before new ones
- **Stores** (`swarm/stores.rs`): Complete pieces on their way to the disk. At most `max_concurrent_stores` are there at once, and the others wait here
- **Addresses** (`swarm/addresses.rs`): Where peers were found, and when to dial each one. `Connections` owns them. An address is lost when its last session ends, or a dial to it fails while it has none. An address that is due stays due while there is no room. One that fails is dialed again later and later, and then forgotten. Peers that dial us are not in there, unless their address was found too
- **Availability** (`swarm/availability.rs`): Which pieces each connected peer has, and how many peers have each piece
- **Peer** (`swarm/peer.rs`): What the swarm knows about the peer of one session
- **Uploading** (`swarm/uploading.rs`): Whom we serve, and the blocks that we read and send for them: the `Choker`, the total upload limit, and what was uploaded. In each choking round it ranks the interested peers by what they give us while leeching, and by what they take while seeding
- **Choker** (`swarm/choker.rs`): Says when a choking round is due, and chooses whom to serve: the fastest interested peers, plus a random one that changes every few rounds
- **Customer** (`swarm/customer.rs`): The upload side of a `Peer`: its interest, whether we serve it, its `Uploads`, upload rate and limit
- **Uploads** (`swarm/uploads.rs`): What each peer asked us for, until its session has sent it
  - Only pieces that we have are queued, without repeats, at most `max_requests` of them waiting to be read, and nothing from a peer that we choke
  - At most `reads_ahead` blocks of a peer are between `Read` and `Sent`. A read that was cancelled counts until the disk answers
  - A peer gets its blocks in the order it asked. When the total limit holds blocks back, the peer whose last read is the longest ago goes first
  - A cancel and a choke drop what waits or is being read. A block that the session already has still goes out
  - A block that can't be read is skipped, with one warning per session
- **Rate limits** (`swarm/rate_limit.rs`): `RateLimit` is arithmetic: a rate, and the time at which it is full again. Each peer has one, and a `SharedLimit` is the one for all peers, for downloads and for uploads. A block goes when both have room, any room is enough, and it counts for both. A second's worth can be saved up
  - A request takes its size from the download limits, and gives it back when we stop waiting for the block. What arrives unasked takes from them too
  - A read takes its size from the upload limits, and nothing gives it back, or a peer could make the disk read any amount by asking and cancelling
  - Each `SharedLimit` remembers when what it held back may go, and `next_wakeup` is no later than that. The first `handle` at that time or later offers the room to everyone, whatever its event is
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

## Tests

- **Swarm** (`swarm/tests.rs` with the harness, and `swarm/tests/` with a file for each topic): Single events and their commands. The time is made up. The types of the swarm, such as `TrackerGroup`, `Uploads`, `Outbox`, `RateLimit` and `SharedLimit`, have tests of their own
- **Simulation** (`swarm/simulation.rs`): 500 random downloads for each piece order and each way to end: told to stop when done, early, or while storing, or by a write that fails. Simulated peers download and upload, go silent or stop reading, and dial us; the disk answers late and fails. `Rules` in `swarm/simulation/rules.rs` checks what must always hold, with more rules for customers, places, the disk and stopping next to it. The simulated peers are in `swarm/simulation/peers.rs`

## Adding a Piece Order
1. Add a variant to `PieceOrder` in `swarm/order.rs`, and its arm in `rank`: the lowest rank goes first
2. Add its test to `swarm/simulation.rs`, next to `every_random_download_finishes_in_order`
3. Select it with `DownloadConfig::piece_order`. The app uses the default config, so `main.rs` has to set it in `Config::swarm`

An order that follows something that changes, such as a playback position, also needs an `Event` and a way to send it in through `Client`.

## Changing Who Is Unchoked
- `Choker::rechoke` in `swarm/choker.rs` gets the interested peers with their rates, and returns the ones to serve
- `Uploading::rechoke` in `swarm/uploading.rs` says which peers those are, and which rate counts

## Configuration

`SwarmConfig` in `swarm/config.rs`, as `Config::swarm`:
- `announcing`, `searching`, `connecting`, `downloading`, `uploading`: The groups below
- `rate_window`: Transfer rates are averages over this long (default: 10 s)
- `tick_interval`: How often the stats are published, and time-based decisions are made (default: 1 s). The times in those groups are only as exact as this, but for `connect_timeout` and the timeouts of announces. With `NonZeroDuration::MAX`, silent peers are never hung up on and no keep-alive goes out. The speed limits don't wait for ticks

`AnnounceConfig` in `swarm/config.rs`, as `SwarmConfig::announcing`:
- `first_retry`: The wait after all trackers of a group failed for the first time, and the shortest wait after an announce that was answered (default: 15 s)
- `max_retry`: The wait doubles each time that all of them fail again, up to this (default: 30 min)
- `max_interval`: The longest wait a tracker can ask for (default: 3 h)
- `timeout`: Time allowed for each announce but the last (default: 15 s)
- `stop_timeout`: Time allowed for the last announce, "stopped", which holds up shutdown (default: 5 s)

`SearchConfig` in `swarm/config.rs`, as `SwarmConfig::searching`:
- `interval`: The time from one search to the next, while a peer is connected (default: 15 min)
- `first_retry`: The first wait while no peer is connected. It doubles up to `interval`, and no other wait is shorter. A peer that connects starts the waits over, but not while we seed (default: 1 min)

`ConnectConfig` in `swarm/config.rs`, as `SwarmConfig::connecting`:
- `max_connections`: The most connections at once, with those that are not ready yet. With this many, a peer that dials us is refused, and our own dials wait for the next free place. Keep it above `max_peers`, or there may be no room for peers that dial us (default: 150)
- `max_peers`: Nobody is dialed while this many peers are connected or being dialed. Peers that dial us count, but are refused only when there are `max_connections` (default: 100)
- `connect_timeout`: Time allowed to connect and complete the handshake (default: 10 s)
- `first_redial`: The wait before a lost or failed address is dialed again. It doubles with every failure in a row, and a connection that is lost sooner than this is one too (default: 1 min)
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

`Rates` in `core/transfer_rate.rs`. Only block data counts, and the limits hold on average: after a pause, a second's worth goes at once, and up to a block more:
- `total`: The limit for all peers together (default: no limit)
- `per_peer`: The limit for each peer by itself (default: no limit)
