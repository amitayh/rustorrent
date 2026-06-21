# Rustorrent Concurrency: Visual Findings Summary

## Architecture Diagram

```
┌──────────────────────────────────────────────────────────────┐
│                    MAIN EVENT LOOP                           │
│              (single-threaded, event-driven)                 │
│                                                               │
│  while running:                                              │
│    select! {                                                 │
│      event = timers.tick()    // Timer events               │
│      event = rx.recv()        // Network/file events        │
│      _,socket = listener.accept() // Incoming connections   │
│    }                                                          │
│    commands = handler.handle(event)                          │
│    for cmd in commands:                                      │
│      executor.execute(cmd)                                   │
└──────────────────────────────────────────────────────────────┘
        │              │              │
        ▼              ▼              ▼
    ┌────────┐   ┌──────────┐   ┌──────────┐
    │Choker  │   │Scheduler │   │Sweeper   │
    │ (peer  │   │(piece    │   │(idle     │
    │ uplink)│   │ selection)   │ detection)
    └────────┘   └──────────┘   └──────────┘
```

## Task Spawning Diagram

```
┌─────────────────────────────────────────────────────────────┐
│ Client::spawn() - Main task (runs forever)                  │
│   - Owns: EventHandler, CommandExecutor, Timers            │
│   - Lifecycle: Manual shutdown via cancellation token      │
├─────────────────────────────────────────────────────────────┤
│ Tracker::spawn() - Peer discovery task                      │
│   - Owned by: CommandExecutor                              │
│   - Duration: Until shutdown                               │
│   - Watch channel: Syncs download progress                 │
├─────────────────────────────────────────────────────────────┤
│ Connection::spawn() x N - Per-peer I/O tasks               │
│   - Owned by: ConnectionManager                            │
│   - Duration: Until peer disconnects                       │
│   - Spawns: Send/receive loop with framing                │
├─────────────────────────────────────────────────────────────┤
│ FileReader::read() - Spawn on every upload request         │
│   - Owned by: Fire-and-forget tokio::spawn                │
│   - Duration: Until block read completes                  │
│   - Risk: O(n) task explosion with n upload requests      │
├─────────────────────────────────────────────────────────────┤
│ FileWriter::write() - Spawn on every block completion      │
│   - Owned by: Fire-and-forget tokio::spawn                │
│   - Serialized by: Arc<Mutex<FileWriter>>                 │
│   - Duration: Until piece verification                    │
│   - Risk: BOTTLENECK - all blocks contend for single lock │
└─────────────────────────────────────────────────────────────┘
```

## Channel Map

```
           Sources                Channel              Sinks
           ────────                ───────              ────

Connection tasks ─────────────────────────────────────────────▶ EventHandler
(MessageReceived)    mpsc: events_buffer=128              (processes)
                                                                │
                                                                ▼
                     Timers (tokio::time)             CommandExecutor
                          │                                 (executes)
                          ▼                                    │
EventHandler ────────────────────────────────────────────────┐│
  │                  mpsc: 16 (small)                        ││
  │      ┌─────────────────────────────────────┐           ││
  │      │ Peer messages (per connection)      │           ││
  │      │ Notifications (to user app)         │           ││
  │      │ Events from writer                  │           ││
  │      └─────────────────────────────────────┘           ││
  │                                                          ││
  │      PROBLEM: 3 channels share 16-byte buffer!         ││
  │      - Peer::send() kills connections on full buffer   ││
  │      - Notifications fail silently with try_send()    ││
  │      - Writer events may never arrive                  ││
  │                                                         ││
  └──────────────────────────────────────────────────────────┘│
                                                               │
Tracker ◄───────watch: DownloadProgress ────────────────────┘
(peers/stats)  (send_modify avoids cloning)
```

## Lock Contention Diagram

```
CURRENT: Arc<Mutex<FileWriter>>

Block 1 arrives:     executor.execute(IntegrateBlock(b1))
                         │
                         ├─▶ tokio::spawn(async {
                         │       writer.lock().await  [LOCKED FOR 10ms]
                         │       |
                         │       | [writing to disk]
                         │       |
                         │       write completes
                         │   })
                         │

Block 2 arrives:     executor.execute(IntegrateBlock(b2))
                         │
                         ├─▶ tokio::spawn(async {
                                 ??? WAIT FOR BLOCK 1'S LOCK ???
                                 
                                 Eventually...
                                 writer.lock().await  [LOCKED FOR 10ms]
                         │   })
                         │
                    [Task explosion: 1000s of spawn() calls]


RECOMMENDED: Channel to dedicated writer task

Block 1-1000 arrive:   for each block: writer_tx.send(block)  [instant]
                                │
                                ▼
                        ┌───────────────┐
                        │ WriterTask    │
                        │               │
                        │ rx.recv() {   │
                        │   process     │
                        │   sequentially│
                        │ }             │
                        └───────────────┘
                        
        [No contention! No mutex! Single writer task processes sequentially]
```

## State Ownership Diagram

```
┌──────────────────────────────────────────────────────────────┐
│ READ-ONLY SHARED STATE (Arc<T>)                            │
│                                                              │
│  Arc<Download> (20+ references)                            │
│    ├─▶ Arc<Torrent>          Immutable torrent metadata    │
│    │   ├─ pieces hashes                                    │
│    │   ├─ info_hash                                        │
│    │   └─ piece_size                                       │
│    │                                                        │
│    └─▶ Arc<Config>           Immutable settings            │
│        ├─ client_id                                        │
│        ├─ download_path                                    │
│        └─ timeouts                                         │
│                                                              │
│ ✓ Correct usage (zero-copy shared read-only data)         │
│ ✓ No interior mutability needed                           │
│ ✗ Could be split for clarity: Arc<Config> + Arc<Torrent> │
└──────────────────────────────────────────────────────────────┘

┌──────────────────────────────────────────────────────────────┐
│ MUTABLE SHARED STATE (Mutex/RwLock)                         │
│                                                              │
│  Arc<Mutex<FileWriter>>         [BOTTLENECK]               │
│    └─▶ Joiner                   Piece assembly logic       │
│        └─▶ Piece hashes verification                       │
│                                                              │
│  ✓ Safe for concurrent access                             │
│  ✗ All writes contend for single lock                     │
│  ✗ Inefficient: spawns task per block                     │
│  → FIX: Replace with channel to dedicated task             │
└──────────────────────────────────────────────────────────────┘

┌──────────────────────────────────────────────────────────────┐
│ SINGLE-THREADED MUTABLE STATE (No synchronization)          │
│                                                              │
│  EventHandler (lives on main task only)                    │
│    ├─ Choker                    Peer selection             │
│    ├─ Scheduler                 Piece selection            │
│    ├─ Sweeper                   Timeout detection          │
│    ├─ GlobalStats               Download progress          │
│    └─ BitSet has_pieces         Owned pieces              │
│                                                              │
│  ✓ Safe because: Single event loop task owns and mutates  │
│  ✗ Not documented as intentionally !Send                  │
│  → FIX: Add explicit documentation                         │
└──────────────────────────────────────────────────────────────┘
```

## Error Handling: Panic Points

```
PANIC POINTS IN PRODUCTION CODE:

1. Scheduler::block_downloaded() (line 85)
   ├─ .expect("invalid peer")          [Network input triggers panic]
   └─ assert!(remove_block)            [Could fail if state diverges]

2. Sweeper::block_downloaded() (line 45)
   └─ .expect("block not found")       [Could fail if state diverges]

3. Scheduler state access (5 locations)
   ├─ peers.get_mut().expect()
   ├─ peers.remove().expect()
   └─ active_pieces operations

4. Connection shutdown (line 50)
   └─ .expect("channel should be open") [Panics if event loop died]

5. Storage operations
   └─ All file I/O errors propagated (OK)
   └─ But unhandled in CommandExecutor (silent drop)


TRUST-BUT-VERIFY VERIFICATION:

EventHandler::handle_message() (line 231)
  if !self.scheduler.block_in_flight(&addr, &block) {
      warn!(...);
      return Vec::new();  // Silently ignore
  }

✗ Problem: Verification happens AFTER trusting
✗ If state diverges, panic occurs in Scheduler

✓ Solution: Return Result<Vec<Command>, Error>
             Let handler decide: warn vs. disconnect
```

## Performance Hotspots

```
HOTSPOT 1: Scheduler::try_assign()
┌─────────────────────────────────────────────────────┐
│ Complexity: O(active_pieces × peers_per_piece)      │
│ Called: Every block completion + unchoke event     │
│ Impact: MEDIUM for small swarms, HIGH for large    │
│                                                     │
│ for each active_piece:                             │
│   check if peer has it (set lookup)                │
│   if yes: assign blocks (queue operations)         │
│   elif no: check available_pieces (heap ops)       │
└─────────────────────────────────────────────────────┘

HOTSPOT 2: Global stats accumulation
┌─────────────────────────────────────────────────────┐
│ Complexity: O(1)                                    │
│ Called: Every peer stats update (~1000/sec @ 100 p)│
│ Issue: Simple += doesn't decay old data            │
│        Rate skewed toward old transfers             │
│ Fix: Use exponential moving average (EMA)          │
└─────────────────────────────────────────────────────┘

HOTSPOT 3: Sweeper priority queue
┌─────────────────────────────────────────────────────┐
│ Complexity: O(log n) per block                      │
│ Called: Every block request + completion           │
│ Scale: 100 peers × 10 blocks = 1000 queue ops      │
│ Impact: LOW - not critical but could optimize      │
│ Fix: Use HashMap for tracking + separate list      │
└─────────────────────────────────────────────────────┘

HOTSPOT 4: Message encoding/decoding
┌─────────────────────────────────────────────────────┐
│ Complexity: O(message_size)                         │
│ Called: Every peer interaction                      │
│ Impact: LOW - Tokio's codec handles efficiently   │
│ No optimization needed                             │
└─────────────────────────────────────────────────────┘
```

## Allocation Overhead

```
UNNECESSARY ALLOCATIONS:

1. BitSet clone per new connection
   └─ Size: 125 bytes per peer (1000-piece torrent)
   └─ Fix: Send reference, encode on demand

2. BlockData vec before file check
   └─ Size: block_size (16KB) even if file doesn't exist
   └─ Fix: Check file first, then allocate

3. Vec<Command> per event
   └─ Count: 1000+ per second during download
   └─ Fix: Use SmallVec or enum for single command

4. BinaryHeap allocations in Choker
   └─ Size: TOP_PEERS (3) per choking tick
   └─ Fix: LOW impact, acceptable trade-off
```

## Issue Severity Matrix

```
       ╔════════════════╦══════════════════════════════════╗
       ║   Severity    ║        Issues by Category         ║
╠══════╬════════════════╬══════════════════════════════════╣
║ HIGH ║ Bottlenecks   │ • FileWriter Mutex contention    ║
║      ║ Resilience    │ • Scheduler state panics         ║
║      ║               │ • Untrusted network input → panic║
╠══════╬════════════════╬══════════════════════════════════╣
║MEDIUM║ Architecture  │ • Channel buffer asymmetry       ║
║      ║ Error Handling│ • Silent notification drops      ║
║      ║ Shutdown      │ • Panic on channel close         ║
║      ║               │ • Priority inversion in timers   ║
╠══════╬════════════════╬══════════════════════════════════╣
║ LOW  ║ Performance   │ • Stats accumulation algorithm   ║
║      ║ Allocation    │ • BitSet cloning                 ║
║      ║ Complexity    │ • Vec allocations                ║
║      ║               │ • Queue complexity               ║
╚══════╩════════════════╩══════════════════════════════════╝
```

## Recommended Fixes by Phase

```
┌─────────────────────────────────────────────────────────────┐
│ PHASE 1: SAFETY (Week 1) - Fix panics                      │
│                                                             │
│ 1. Replace Scheduler panics with Result<T, Error>         │
│    Files: scheduler/mod.rs (5 locations)                  │
│    Time: 1-2 hours                                        │
│    Risk: LOW (error handling)                             │
│                                                             │
│ 2. Fix peer disconnect panic                              │
│    File: peer/connection.rs:50                            │
│    Time: 30 minutes                                       │
│    Risk: NONE (shutdown cleanup)                          │
│                                                             │
│ 3. Improve notification reliability                       │
│    File: command/executor.rs:102                          │
│    Time: 1 hour                                           │
│    Risk: LOW (channel tuning)                             │
│                                                             │
│ Estimated: 3 hours / Benefit: HIGH / Risk: LOW            │
└─────────────────────────────────────────────────────────────┘

┌─────────────────────────────────────────────────────────────┐
│ PHASE 2: PERFORMANCE (Week 2) - Fix bottlenecks            │
│                                                             │
│ 1. Replace FileWriter Mutex with channel                  │
│    Files: command/executor.rs, storage/writer.rs          │
│    Time: 4-5 hours                                        │
│    Risk: MEDIUM (architectural change)                    │
│    Benefit: MASSIVE (removes lock contention)             │
│                                                             │
│ 2. Separate channel buffer sizes                          │
│    Files: client/config.rs                                │
│    Time: 1-2 hours                                        │
│    Risk: LOW (config tuning)                              │
│                                                             │
│ 3. Add metrics/tracing                                    │
│    Files: client/mod.rs                                   │
│    Time: 2-3 hours                                        │
│    Risk: NONE (optional feature)                          │
│                                                             │
│ Estimated: 8 hours / Benefit: VERY HIGH / Risk: MEDIUM    │
└─────────────────────────────────────────────────────────────┘

┌─────────────────────────────────────────────────────────────┐
│ PHASE 3: CLARITY (Week 3) - Refactor structure             │
│                                                             │
│ 1. Document single-threaded requirements                  │
│    Files: event/handler.rs                                │
│    Time: 1 hour                                           │
│    Risk: NONE (documentation only)                        │
│                                                             │
│ 2. Extract event handlers to impl blocks                  │
│    Files: event/handler.rs                                │
│    Time: 2-3 hours                                        │
│    Risk: LOW (refactoring)                                │
│                                                             │
│ 3. Create Config profiles/presets                         │
│    Files: client/config.rs                                │
│    Time: 2-3 hours                                        │
│    Risk: LOW (additive)                                   │
│                                                             │
│ Estimated: 6 hours / Benefit: MEDIUM / Risk: LOW          │
└─────────────────────────────────────────────────────────────┘
```

---

## Key Takeaways

✅ **Strengths:**
- Clean event-driven architecture
- Good separation of concerns (Handler → Executor → Network)
- Proper use of Tokio (mostly)
- Per-peer connection isolation
- Watch channels for progress sync

⚠️ **Weaknesses:**
- FileWriter Mutex creates lock contention bottleneck
- Scheduler panics on untrusted network input
- Silent notification drops
- Channel buffer sizing mismatch
- Biased timer fairness

🎯 **Quick Wins:**
1. Remove 5 `expect()` calls from Scheduler (30 min)
2. Add error type for Scheduler operations (1 hour)
3. Fix peer disconnect panic (15 min)
4. Document single-threaded guarantees (30 min)

🚀 **High-Impact Changes:**
1. Channel-based FileWriter instead of Mutex (4-5 hours)
2. Separate buffer sizes per channel (1 hour)
3. Add concurrency stress tests (2 hours)

📊 **Expected Outcomes After Refactoring:**
- No panics on malformed network input
- 10-100x improvement in peak block throughput (Mutex removal)
- Better error visibility
- Clearer code documentation
