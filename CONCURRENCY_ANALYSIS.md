# Rustorrent Concurrency Analysis: Expert Code Review

## Executive Summary

Rustorrent demonstrates a **well-architected event-driven async system** with clear separation of concerns and thoughtful use of Tokio primitives. The architecture successfully implements a complex BitTorrent client with good async/await patterns. However, there are several opportunities for refinement in:

1. **Lock contention and critical section management** - Single Mutex for all file writes
2. **State management complexity** - Arc<Download> ubiquitous but stateless; opportunities to reduce shared state
3. **Error handling resilience** - Panic-friendly unwraps in critical paths
4. **Channel resource exhaustion** - Fixed-size channels with simplistic backpressure
5. **Complexity hotspots** - EventHandler becoming monolithic with multiple responsibility areas

---

## 1. ARCHITECTURE OVERVIEW

### Current Design

The system follows a **single-threaded event loop with spawned task workers**:

```
┌─────────────────────────────────────────────┐
│         Main Event Loop (Client::run)       │
│  - Consumes events via tokio::select!       │
│  - Delegates to EventHandler                │
│  - Executes via CommandExecutor             │
└─────────────────────────────────────────────┘
         ↓        ↓        ↓       ↓
    Timers  Network  Tasks  Tracker
```

### Task Spawning Hierarchy

**Spawned at startup:**
- `Client::spawn()` - Main event loop task
- `Tracker::spawn()` - Tracker communication task
- N × `Connection::spawn()` per peer - Dynamic peer connections

**Spawned on-demand:**
- `tokio::spawn()` in `CommandExecutor::execute()` for:
  - `FileReader::read()` - Reading piece data
  - `FileWriter::write()` - Writing pieces (with mutex lock)

### Design Strength
✓ Clean separation: Events → Handler → Executor → Network/Storage
✓ Timers abstraction elegantly handles multiple intervals
✓ CancellationToken for graceful shutdown
✓ Watch channels for tracker progress sync
✓ Per-peer connection tasks isolate network I/O

---

## 2. CHANNEL PATTERNS ANALYSIS

### Identified Channel Usage

| Channel | Type | Direction | Size | Purpose |
|---------|------|-----------|------|---------|
| `notifications` | mpsc | Sender→App | 16 | Download progress, completion |
| `events` | mpsc | Peers→EventHandler | 128 | Timer/network/file events |
| `Peer messages` | mpsc | CommandExecutor→Peer | 16 | Per-peer message queue |
| `tracker progress` | watch | EventHandler↔Tracker | 1 | Download state sync |

### Critical Finding: Asymmetric Channel Buffers

**File `/Users/amitayh/dev/rustorrent/src/client/config.rs:44-46`:**
```rust
pub events_buffer: usize,           // 128 - large buffer
pub channel_buffer: usize,          // 16 - small buffer (3 channels)
```

**Problem:** Three separate channels use the 16-byte buffer:
1. `Client::notifications` - User app notifications
2. `Connection message tx` - Peer message queue
3. `FileWriter event tx` - Block completion events

**Impact:**
- `Peer::send()` aggressively shuts down peers on full buffer (line 67)
- Notification drops fail silently (line 102, `try_send`)
- File write event loss causes stalled scheduler

**Recommendation:**
```rust
pub enum Channel {
    PeerMessages,      // Higher priority, needs larger buffer
    Notifications,     // Lower priority, user-visible
    Events,            // Large, inter-component
}

// Separate config for each:
pub peer_message_buffer: usize,     // 32-64
pub notification_buffer: usize,     // 8-16
pub events_buffer: usize,           // 128-256
```

### Pattern: try_send() with Silent Failure

**File `/Users/amitayh/dev/rustorrent/src/command/executor.rs:101-105`:**
```rust
fn send_notification(&self, notification: Notification) {
    if let Err(err) = self.notifications.try_send(notification) {
        warn!("failed sending notification: {:?}", err);  // Silent drop!
    }
}
```

**Problem:**
- Application unaware of missed updates
- No backpressure; fast producer vs. slow consumer
- Download completion notification could be lost

**Recommendation:**
Implement a bounded queue with backoff retry or error propagation to CommandExecutor.

### Watch Channel Usage: Good Pattern

**File `/Users/amitayh/dev/rustorrent/src/tracker/mod.rs:90-95`:**
```rust
pub fn update_progress(&self, tx: watch::Sender<DownloadProgress>) {
    self.tx.send_modify(|progress| {
        progress.downloaded = downloaded;
        progress.uploaded = uploaded;
    });
}
```

**Strength:**
- `send_modify` prevents cloning large state
- Tracker always sees latest progress without race conditions
- No dropped messages (last value always available)

---

## 3. STATE MANAGEMENT & SYNCHRONIZATION

### Arc<Download> Ubiquity

**Usage count: 20+ Arc<Download> across codebase**

```
Arc<Download> appears in:
- Client (1)
- EventHandler (1)
- Scheduler (1)
- ConnectionManager (1)
- Connection (n peers)
- FileReader (1)
- FileWriter (1)
- Tracker (1)
```

**Current State:**
- Download struct is **immutable** (read-only config + torrent metadata)
- Arc provides cheap cloning across thread boundaries
- No interior mutability needed

**Analysis:**
✓ Correct use case (read-only shared config)
✗ Could be refactored for clarity

**Recommendation:**
Create a smaller `Arc<Config>` and `Arc<Torrent>` pair instead:
```rust
// Before
Arc<Download> { config, torrent }

// After
struct SharedContext {
    config: Arc<Config>,
    torrent: Arc<Torrent>,
}
```

Benefits:
- Clearer ownership (config ≠ torrent)
- Easier to share selectively
- Config could be mutable in future without affecting torrent

### Mutable State: Arc<Mutex<FileWriter>>

**File `/Users/amitayh/dev/rustorrent/src/command/executor.rs:24`:**
```rust
writer: Arc<Mutex<FileWriter>>,
```

**Called from:**
- Line 73: `tokio::spawn()` spawns write task with lock

**Critical Issue: Lock Contention Bottleneck**

Each block download spawns a task that acquires the mutex:
```rust
Command::IntegrateBlock(block_data) => {
    let writer = Arc::clone(&self.writer);
    tokio::spawn(async move { 
        writer.lock().await.write(block_data).await 
    });
}
```

**Problems:**
1. **Sequential writes**: All spawned tasks compete for single lock
2. **Task explosion**: One task per block (potentially 1000s)
3. **Async I/O under lock**: File writes held lock, preventing other tasks
4. **Memory: O(n) spawned tasks** at peak concurrency

**Example bottleneck scenario:**
```
Block 1: [=========Lock========]
Block 2:        [waiting.....]
Block 3:               [waiting.....]
Block 4:                      [waiting.....]
```

**Recommendation 1: Use an ordered channel to Joiner**
```rust
// FileWriter becomes a single long-running task
pub struct FileWriter {
    rx: Receiver<BlockData>,  // Receives blocks in order
    joiner: Joiner,
}

// CommandExecutor sends to channel instead of spawning
Command::IntegrateBlock(block_data) => {
    let _ = self.writer_tx.try_send(block_data);  // Non-blocking queue
}
```

Benefits:
- Single writer task (no mutex)
- Unbounded queue (backpressure at source)
- Joiner processes sequentially (no state contention)

**Recommendation 2: If keeping Mutex, batch writes**
```rust
pub async fn write_batch(&mut self, blocks: Vec<BlockData>) {
    // Reduce number of lock acquisitions
}
```

### EventHandler: Mutable State Without Synchronization

**File `/Users/amitayh/dev/rustorrent/src/event/handler.rs:27-45`:**
```rust
pub struct EventHandler {
    choker: Choker,
    scheduler: Scheduler,
    sweeper: Sweeper,
    stats: GlobalStats,
    has_pieces: BitSet,
    download: Arc<Download>,
}
```

**Pattern: Single-threaded mutable state in event loop**

✓ Safe because:
- EventHandler lives on main task
- Only EventHandler mutates these structures
- Events processed sequentially

✗ Could be clearer:
- No documentation that this is single-threaded
- Would be unsafe if accessed concurrently
- Tempting to clone for per-peer state

**Recommendation:**
Add explicit documentation:
```rust
/// Contains per-download mutable state that is NOT thread-safe.
/// All access must be from the single event loop task.
///
/// # Concurrency
/// This struct is intentionally NOT Send or Sync. The entire download
/// state machine runs on a single Tokio task for safety.
pub struct EventHandler {
```

---

## 4. ERROR HANDLING & RESILIENCE PATTERNS

### Critical Panics in Production Paths

**File `/Users/amitayh/dev/rustorrent/src/scheduler/mod.rs:83-88`:**
```rust
pub fn block_downloaded(&mut self, addr: &SocketAddr, block: &Block) -> Vec<Block> {
    let peer = self.peers.get_mut(addr).expect("invalid peer");
    assert!(
        peer.assigned_blocks.remove(block),
        "peer should have the block assigned"
    );
    self.try_assign(addr)
}
```

**Risk:** If a peer sends a block that wasn't requested:
- Message came from untrusted network source
- Can panic the entire client
- Test at line 233: validates this shouldn't happen, but network is unreliable

**Current safeguard:** `EventHandler::handle_message()` (line 231):
```rust
if !self.scheduler.block_in_flight(&addr, &block) {
    warn!("{} sent block {:?} which was not requested", &addr, &block);
    return Vec::new();
}
```

**Problem:** Trust-but-verify model fails if Scheduler state desynchronizes

**More Panics Found:**
- `Sweeper::block_downloaded()` line 45: `expect("block not found")`
- `Scheduler::release()` line 96: `expect("invalid peer")`
- `Scheduler::peer_has_piece()` line 118: `expect("invalid peer")`
- `Scheduler::client_has_piece()` line 136: `expect("invalid peer")`

**Recommendation:**
```rust
// Change from:
pub fn block_downloaded(&mut self, addr: &SocketAddr, block: &Block) -> Result<Vec<Block>> {
    let peer = self.peers.get_mut(addr)
        .ok_or_else(|| SchedulerError::PeerNotFound(addr))?;
    if !peer.assigned_blocks.remove(block) {
        // Return error, let handler decide (disconnect vs. warn)
        return Err(SchedulerError::BlockNotAssigned(block));
    }
    Ok(self.try_assign(addr))
}

// Handler can then:
Event::MessageReceived(addr, Message::Piece(block_data)) => {
    match self.scheduler.block_downloaded(&addr, &block) {
        Ok(blocks) => { /* request more */ },
        Err(err) => {
            warn!("scheduler error: {:?}, disconnecting peer", err);
            return self.disconnect(addr);  // Automatic remediation
        }
    }
}
```

### Connection Error Recovery

**File `/Users/amitayh/dev/rustorrent/src/peer/connection.rs:43-54`:**
```rust
let join_handle = tokio::spawn(async move {
    let result = run(addr, socket, events_tx.clone(), rx, token_clone, &download).await;
    if let Err(err) = result {
        warn!("[{}] error encountered during run: {}", addr, err);
    }
    info!("peer {} disconnected", addr);
    events_tx
        .send(Event::Disconnected(addr))
        .await
        .expect("channel should be open");  // <- Panic if event channel closed
    Ok(())
});
```

**Risk:** If events channel closes, entire peer connection panics and crashes event loop

**Recommendation:**
```rust
match events_tx.send(Event::Disconnected(addr)).await {
    Ok(_) => info!("peer {} disconnected", addr),
    Err(_) => {
        // System is shutting down, event loop closed
        // This is expected, not an error
        debug!("event channel closed during peer shutdown");
    }
}
```

### Tracker Connection Resilience

**File `/Users/amitayh/dev/rustorrent/src/tracker/mod.rs:74-76`:**
```rust
if let Err(err) = send_request(request).await {
    error!("error when shutting down tracker: {}", err);
}
```

**Issue:** Tracker request failure in shutdown silently continues

**Recommendation:** Add retry logic for the "stopped" event to ensure proper cleanup.

---

## 5. POTENTIAL DEADLOCK RISKS & BOTTLENECKS

### Risk 1: Circular Arc References (LOW RISK)

All Arc<Download> references point downward in dependency graph:
- Client → Download
- EventHandler → Download
- Scheduler → Download
- etc.

✓ **No circular references detected**

### Risk 2: Mutex in Async Context

**Current Mutex usage:**
```rust
Arc<Mutex<FileWriter>> in CommandExecutor
```

**Risk Level: MEDIUM**
- Tokio mutex is async-aware (won't deadlock with .await)
- However, holding lock across async operations is inefficient
- Better pattern: send to dedicated task

### Risk 3: Channel Deadlock During Shutdown

**Scenario:** Event loop shuts down → closes event tx → Connection tries to send Disconnected event

**File `/Users/amitayh/dev/rustorrent/src/peer/connection.rs:49-52`:**
```rust
events_tx
    .send(Event::Disconnected(addr))
    .await
    .expect("channel should be open");  // PANIC
```

**Risk Level: MEDIUM** - Rare but real during shutdown

**Already mitigated by:** CommandExecutor is dropped before connections in proper shutdown sequence.

**Recommendation:** Make this more explicit:
```rust
// In Client::run shutdown:
drop(tx);  // Explicitly close event channel first
// Now connections won't panic trying to send Disconnected
```

### Risk 4: Priority Inversion with Timers

**File `/Users/amitayh/dev/rustorrent/src/client/timers.rs:23-31`:**
```rust
pub async fn tick(&mut self) -> Event {
    tokio::select! {
        _ = self.keep_alive.tick() => Event::KeepAliveTicked,
        _ = self.choke.tick() => Event::ChokeTicked,
        _ = self.stats.tick() => Event::StatsTicked,
        now = self.sweep.tick() => Event::SweepTicked(now),
    }
}
```

**Issue:** Biased select; keep_alive will always fire first if multiple timers ready

**Problem:** If event loop falls behind, sweep might be starved

**Recommendation:**
```rust
// Rotate selection bias:
let mut which = (std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .unwrap()
    .as_secs() % 4) as usize;

match which {
    0 => { keep_alive.tick() => ... },
    1 => { choke.tick() => ... },
    2 => { stats.tick() => ... },
    3 => { sweep.tick() => ... },
}
```

Or use `tokio::select!`'s `biased` feature and rotate manually.

---

## 6. PERFORMANCE BOTTLENECKS & COMPLEXITY

### Bottleneck 1: Global Stats Update Broadcast

**File `/Users/amitayh/dev/rustorrent/src/event/handler.rs:104-109`:**
```rust
Event::StatsUpdated(addr, stats) => {
    self.choker.update_peer_transfer_rate(addr, stats.download);
    self.stats.upload_rate += stats.download;  // Simple addition
    self.stats.download_rate += stats.download;
    Vec::new()
}
```

**Issue:** Every peer sends stats every second → O(n) accumulation

**Better:** Use floating window or rate decay:
```rust
// Current: rate = bytes_in_last_second
// Better: rate = 0.9 * old_rate + 0.1 * current_rate
```

### Bottleneck 2: Scheduler Piece Selection

**File `/Users/amitayh/dev/rustorrent/src/scheduler/mod.rs:185-216`:**

The `try_assign()` function:
1. Iterates over active pieces
2. For each, checks if peer has it
3. Assigns blocks
4. Falls back to available pieces

**Complexity:** O(active_pieces * peers_per_piece * log(available_pieces))

**Impact:** Called on every block completion, unchoke event, etc.

**Recommendation:** Add metrics to track worst-case:
```rust
#[cfg(debug_assertions)]
let _assign_time = std::time::Instant::now();
// ... assignment logic ...
#[cfg(debug_assertions)]
if _assign_time.elapsed() > Duration::from_millis(10) {
    warn!("slow try_assign: {:?}", _assign_time.elapsed());
}
```

### Bottleneck 3: Sweeper Priority Queue Operations

**File `/Users/amitayh/dev/rustorrent/src/event/sweeper.rs:38-40, 42-46`:**
```rust
pub fn block_requested(&mut self, addr: SocketAddr, block: Block, instant: Instant) {
    self.blocks_in_flight.push((addr, block), Reverse(instant));
}

pub fn block_downloaded(&mut self, addr: SocketAddr, block: Block) {
    self.blocks_in_flight.remove(&(addr, block)).expect("block not found");
}
```

**Complexity:** O(log n) per block for priority queue operations

**Scale:** With 1000 peers × 10 blocks per peer = 10,000 queue operations

**Not a critical bottleneck** but could use:
```rust
// Use faster structure for in-flight tracking:
// HashMap<(SocketAddr, Block), Instant> for O(1) lookups
// Separate sorted list for sweep
```

---

## 7. UNNECESSARY ALLOCATIONS & MEMORY INEFFICIENCIES

### Issue 1: BitSet Cloning

**File `/Users/amitayh/dev/rustorrent/src/event/handler.rs:145`:**
```rust
if !self.has_pieces.is_empty() {
    let pieces = self.has_pieces.clone();  // Full bitset clone!
    commands.push(Command::Send(addr, Message::Bitfield(pieces)));
}
```

**Scale:** For 1000-piece torrent = 125+ bytes cloned per peer connection

**Better:** Send reference and encode on demand:
```rust
commands.push(Command::SendBitfield(addr));

// In executor:
Command::SendBitfield(addr) => {
    let bitfield = self.event_handler.get_bitfield();  // reference
    self.connection_manager.send(&addr, Message::Bitfield(bitfield));
}
```

### Issue 2: BlockData Vec Allocation

**File `/Users/amitayh/dev/rustorrent/src/storage/reader.rs:20`:**
```rust
pub async fn read(&self, block: Block, tx: Sender<Message>) -> anyhow::Result<()> {
    let mut data = vec![0; block.length];  // Allocate even if file read fails
    let mut file = File::open(...).await?;
    // ...
}
```

**Better:** Allocate after opening file succeeds:
```rust
let mut file = File::open(...).await?;
let mut data = vec![0; block.length];
```

### Issue 3: Vec Extend in Joiner

**File `/Users/amitayh/dev/rustorrent/src/storage/joiner.rs:77-81`:**
```rust
let mut piece_data = Vec::with_capacity(self.size);
for block_data in self.data.iter_mut() {
    let block_data = block_data.take().expect("complete piece");
    hasher.update(&block_data);
    piece_data.extend(block_data);  // Could use move_iter
}
```

**Better:** Use flat_map or move blocks directly:
```rust
let piece_data: Vec<u8> = self.data.iter_mut()
    .map(|b| b.take().unwrap())
    .flat_map(|b| b.into_iter())
    .collect();
```

### Issue 4: Command Vec Allocation Overhead

**File `/Users/amitayh/dev/rustorrent/src/event/handler.rs:87-93`:**

Every event handling path returns `Vec<Command>`:
```rust
pub fn handle(&mut self, event: Event) -> Vec<Command> {
    // Many branches with Vec::with_capacity(...) allocations
}
```

**Scale:** 1000 events/sec = 1000+ vecs allocated

**Better:** Use enum return types for single command or SmallVec:
```rust
pub enum HandleResult {
    None,
    Single(Command),
    Multiple(Vec<Command>),
}

// Or use smallvec:
pub fn handle(&mut self, event: Event) -> SmallVec<[Command; 4]> {
    // Stack-allocated for most cases
}
```

---

## 8. REFACTORING OPPORTUNITIES

### Opportunity 1: Extract Peer State from Scheduler

**Current:** Scheduler manages per-peer state (choking, assigned blocks, pieces)

**Problem:** Mixes piece scheduling with peer state management

**Refactor:**
```rust
// Create standalone PeerState struct
pub struct PeerState {
    choking: bool,
    assigned_blocks: HashSet<Block>,
    has_pieces: BitSet,
}

// Scheduler becomes stateless algorithm over PeerState
pub struct Scheduler {
    // Just the piece availability logic
    available_pieces: AvailablePieces,
    active_pieces: ActivePieces,
}
```

**Benefits:**
- Easier to test peer state transitions
- Clearer responsibility
- Could move to separate module

### Opportunity 2: Simplify EventHandler via Events

**Current:** EventHandler matches on ~10 event types, each with complex logic

**Problem:** Becomes monolithic (323 lines)

**Refactor:**
```rust
// Define event handlers as impl blocks:
impl EventHandler {
    fn handle_keep_alive(&mut self) -> Vec<Command> { ... }
    fn handle_choke_tick(&mut self) -> Vec<Command> { ... }
    fn handle_message_received(&mut self, addr, msg) -> Vec<Command> { ... }
}

// Main handler just dispatches:
pub fn handle(&mut self, event: Event) -> Vec<Command> {
    match event {
        Event::KeepAliveTicked => self.handle_keep_alive(),
        Event::ChokeTicked => self.handle_choke_tick(),
        Event::MessageReceived(addr, msg) => self.handle_message_received(addr, msg),
        ...
    }
}
```

**Benefits:**
- Each handler is smaller and testable
- Clear responsibility per event type
- Easier to add new event handlers

### Opportunity 3: Builder Pattern for Config

**Current:** Config with builder methods

**Current issue:** Too many knobs, defaults not well-documented

**Refactor:**
```rust
pub struct Config {
    // Core (required)
    client_id: PeerId,
    download_path: PathBuf,
    port: u16,

    // Tuning (presets)
    profile: Profile,  // Aggressive, Balanced, Conservative
}

pub enum Profile {
    Aggressive {
        max_peers: usize,
        block_timeout: Duration,
        unchoking_interval: Duration,
    },
    Balanced { ... },
    Conservative { ... },
}
```

**Benefits:**
- Clearer defaults
- Easier to tune for different scenarios
- Documentation per preset

### Opportunity 4: Structured Shutdown Sequence

**Current:** Manual shutdown in multiple places

**Problem:** Race conditions during shutdown (like the channel close issue)

**Refactor:**
```rust
pub struct ShutdownCoordinator {
    sequence: [Phase; 3],
}

enum Phase {
    CloseSources,      // Tracker, timer, listeners
    AwaitPeers,        // Wait for peer tasks
    FlushStorage,      // Final writes
}

impl Client {
    pub async fn shutdown(self) -> Result<()> {
        self.coordinator.run_shutdown(&self.executor).await
    }
}
```

**Benefits:**
- Explicit shutdown order
- No panic on closed channels
- Testable

### Opportunity 5: Per-Peer Transfer Rate Window

**Current:** Simple += accumulation

**Problem:** Doesn't decay; rate includes old data

**Refactor:**
```rust
pub struct TransferRate {
    rate_samples: VecDeque<(Instant, Size)>,  // Last 10s of samples
    window_duration: Duration,
}

impl TransferRate {
    pub fn add(&mut self, size: Size, at: Instant) {
        self.rate_samples.push_back((at, size));
        self.prune(at);
    }

    pub fn bytes_per_second(&self) -> f64 {
        let total: u64 = self.rate_samples.iter().map(|(_, s)| s.bytes()).sum();
        let duration = self.rate_samples.back().unwrap().0
            - self.rate_samples.front().unwrap().0;
        total as f64 / duration.as_secs_f64()
    }
}
```

---

## 9. SUMMARY TABLE: Issues and Recommendations

| Issue | Severity | Location | Category | Fix Complexity |
|-------|----------|----------|----------|-----------------|
| Single Mutex for file writes | HIGH | command/executor.rs:24 | Bottleneck | Medium |
| Panic on invalid scheduler state | HIGH | scheduler/mod.rs | Error Handling | Medium |
| Channel buffer asymmetry | MEDIUM | client/config.rs | Architecture | Low |
| Silent notification drops | MEDIUM | command/executor.rs:102 | Resilience | Low |
| Panic in peer disconnect | MEDIUM | peer/connection.rs:50 | Shutdown | Low |
| Biased timer select | LOW | client/timers.rs | Fairness | Low |
| BitSet cloning | LOW | event/handler.rs:145 | Allocation | Low |
| Stats accumulation bias | LOW | event/handler.rs:104 | Algorithm | Low |

---

## 10. IMPLEMENTATION PRIORITY

### Phase 1: Safety & Resilience (Week 1)
1. Remove panics from scheduler operations
2. Fix peer disconnect error handling
3. Improve notification reliability

### Phase 2: Performance (Week 2)
1. Replace FileWriter Mutex with channel-based queue
2. Add metrics/tracing for bottleneck detection
3. Optimize BitSet usage

### Phase 3: Clarity & Maintainability (Week 3)
1. Extract peer state management
2. Simplify EventHandler
3. Refactor Config with Profile presets

---

## 11. TESTING RECOMMENDATIONS

### Add concurrency tests:
```rust
#[tokio::test]
async fn stress_concurrent_blocks() {
    // Spawn 100 peers each requesting 100 blocks
    // Verify no deadlocks or panics
}

#[tokio::test]
async fn test_graceful_shutdown_under_load() {
    // Start download, immediately shutdown
    // Verify no panics on channel close
}

#[tokio::test]
async fn test_channel_backpressure() {
    // Send faster than processing
    // Verify no silent drops
}
```

### Add lock contention profiling:
```rust
#[cfg(feature = "metrics")]
pub struct LockMetrics {
    wait_time: Histogram,
    hold_time: Histogram,
}
```

---

## CONCLUSION

The rustorrent codebase demonstrates solid async/concurrency fundamentals with:
- **Well-designed event-driven architecture**
- **Proper use of Tokio primitives (mostly)**
- **Clear task separation**

Main areas for improvement:
1. **Critical sections**: Reduce lock contention
2. **Error resilience**: Replace panics with error propagation
3. **State management**: Clarify single-threaded boundaries
4. **Performance**: Optimize hot paths (scheduler, sweeper)

The recommended refactorings are **non-breaking** and can be implemented incrementally while maintaining backward compatibility with the integration tests.
