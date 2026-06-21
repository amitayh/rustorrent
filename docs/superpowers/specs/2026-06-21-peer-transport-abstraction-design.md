# Peer Transport Abstraction — Design

**Date:** 2026-06-21
**Status:** Approved (pending implementation plan)

## Goal

Remove the hardcoded reliance on `tokio::net::TcpStream` / `TcpListener` in the
peer-wire layer and replace it with a small trait abstraction. This gives us:

- **Testability** — peer/connection logic can run over an in-memory stream
  (e.g. `tokio::io::duplex()`) instead of real sockets.
- **Alternative real transports** — a future adapter (uTP, encrypted, etc.) can
  be added without touching core logic.
- **Decoupling** — core logic no longer depends on `tokio::net` concretely.

Explicitly **not** a goal: runtime-pluggable / multiple-simultaneous transports.
A single concrete transport is chosen at construction (`main`/tests).

## Scope

**In scope — the "peer transport" unit:**
- The per-peer byte stream (currently `TcpStream`, carried in `Event`/`Command`).
- The outbound connector (`TcpStream::connect`).
- The inbound listener (`TcpListener::accept`).

**Out of scope:** Tracker (HTTP) and DHT (UDP) — different protocols, left as-is.
Also out of scope: actually migrating the integration test to an in-memory
transport (the seam is created; migration is a later change).

## Chosen approach

Two distinct things are abstracted, with different mechanisms:

- **The stream** (baked into enum variants) → **trait object** `Box<dyn PeerStream>`.
  `AsyncRead`/`AsyncWrite` are poll-based and `dyn`-safe; `Framed` and the generic
  `Handshake` codec already accept any such type, so the ripple is mechanical.
  Keeping the enums non-generic avoids infecting `EventHandler`, `Timers`, etc.

- **The connector + listener** (touched only at the edges) → **generics**
  (`C: PeerConnector`, `L: PeerListener`) with native `async fn` in traits.
  Zero-cost, **no new dependency** (no `async_trait`). The generic spread is
  bounded (see below).

Rejected: generics for the stream (would infect every enum/component — large
readability tax). Rejected: trait-object connector/listener (`Arc<dyn ...>`) —
would require `async_trait` for `dyn`-safe async methods.

## Components

### 1. New module `src/peer/transport.rs` (exported via `src/peer/mod.rs`)

```rust
use std::io;
use std::net::SocketAddr;
use tokio::io::{AsyncRead, AsyncWrite};

/// A bidirectional byte stream to a peer. Blanket impl: any AsyncRead+AsyncWrite
/// stream (TcpStream, DuplexStream, ...) is a PeerStream automatically.
pub trait PeerStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> PeerStream for T {}

pub type BoxedStream = Box<dyn PeerStream>;

/// Establishes outbound connections to peers.
/// Note: connect-timeout is applied by the caller (establish_connection), so
/// implementations only perform the raw dial.
pub trait PeerConnector: Send + Sync + 'static {
    async fn connect(&self, addr: SocketAddr) -> io::Result<BoxedStream>;
}

/// Accepts inbound connections from peers. `&self` matches TcpListener::accept
/// and is usable inside tokio::select!.
pub trait PeerListener: Send + 'static {
    async fn accept(&self) -> io::Result<(BoxedStream, SocketAddr)>;
}
```

TCP implementations in the same file:

```rust
pub struct TcpConnector;

impl PeerConnector for TcpConnector {
    async fn connect(&self, addr: SocketAddr) -> io::Result<BoxedStream> {
        let stream = tokio::net::TcpStream::connect(addr).await?;
        Ok(Box::new(stream))
    }
}

pub struct TcpListenerAdapter(pub tokio::net::TcpListener);

impl PeerListener for TcpListenerAdapter {
    async fn accept(&self) -> io::Result<(BoxedStream, SocketAddr)> {
        let (stream, addr) = self.0.accept().await?;
        Ok((Box::new(stream), addr))
    }
}
```

### 2. Enum changes (`src/event/mod.rs`, `src/command/mod.rs`)

- `Event::ConnectionAccepted(SocketAddr, TcpStream)` → `(SocketAddr, BoxedStream)`
- `Command::EstablishConnection(SocketAddr, Option<TcpStream>)` → `(SocketAddr, Option<BoxedStream>)`

**Debug handling:** `Box<dyn PeerStream>` is not `Debug`.
- `Event` currently uses `#[derive(Debug)]` (works only because `TcpStream: Debug`).
  Replace with a **manual `Debug` impl** that prints a `<stream>` placeholder for
  the `ConnectionAccepted` variant and forwards the rest.
- `Command` already has a manual `Debug` impl; change the `EstablishConnection`
  arm to print a placeholder instead of `{:?}` on the socket. Its `PartialEq`
  already ignores the socket — no change needed there.

### 3. Connector threading (Approach C) — `C: PeerConnector`

The connector is needed inside the spawned connection task (for outbound dials):

- `Connection::spawn<C: PeerConnector>(addr, socket: Option<BoxedStream>, connector: Arc<C>, events_tx, download, token)`
  — moves `Arc<C>` into the spawned task. The `Connection` struct stays
  non-generic (only holds `tx`/`join_handle`/etc.).
- `run(addr, socket, connector: Arc<C>, events_tx, rx, token, download)` — passes
  the connector to `establish_connection`.
- `establish_connection(addr, socket: Option<BoxedStream>, connector: &C, handshake, connect_timeout)`:
  - `Some(stream)` branch: handshake decode/encode over the boxed stream
    (`Box<dyn PeerStream>` is `AsyncRead+AsyncWrite+Unpin`).
  - `None` branch: `let stream = timeout(connect_timeout, connector.connect(addr)).await??;`
    then handshake. **Connect-timeout stays here**, transport-agnostic.
- `ConnectionManager<C>` — gains a `connector: Arc<C>` field; `start()` passes a
  clone to each `Connection::spawn`.
- `CommandExecutor<C>` — holds `ConnectionManager<C>`; `new()` accepts the connector.

The `Framed` I/O loop in `connection.rs` is otherwise unchanged — it already
operates on a generic `AsyncRead+AsyncWrite` stream.

### 4. Listener threading + edges

- `Client::spawn` and `run` become generic:
  `run<L: PeerListener, C: PeerConnector>(listener: L, connector: C, ...)`.
  The `Client` **struct stays non-generic** (only holds the `JoinHandle`), so
  `L`/`C` live only on the spawn/run functions.
- Run loop arm unchanged in shape:
  `Ok((socket, addr)) = listener.accept() => Event::ConnectionAccepted(addr, socket)`.
- `src/main.rs`: bind `TcpListener`, wrap in `TcpListenerAdapter`, pass it plus a
  `TcpConnector` into `Client::spawn`.
- `src/client/mod.rs` tests: wrap both seeder and leecher listeners in
  `TcpListenerAdapter` and pass `TcpConnector`.

## Data flow (after refactor)

**Inbound:** `TcpListenerAdapter::accept()` → `BoxedStream` →
`Event::ConnectionAccepted(addr, BoxedStream)` → `EventHandler` →
`Command::EstablishConnection(addr, Some(BoxedStream))` → `ConnectionManager<C>::start`
→ `Connection::spawn` → `establish_connection` (uses the provided stream).

**Outbound:** tracker/DHT → `Event::ConnectionRequested(addr)` →
`Command::EstablishConnection(addr, None)` → `ConnectionManager<C>::start` →
`Connection::spawn(connector)` → `establish_connection` → `connector.connect(addr)`.

## Error handling

Unchanged. `PeerConnector::connect` / `PeerListener::accept` return
`io::Result`; connect-timeout and handshake validation remain in
`establish_connection`; connection-task errors continue to surface via
`Event::Disconnected`.

## Testing strategy

- **Regression:** existing `one_seeder_one_leecher` integration test continues to
  run over real TCP (via the adapters) and validates the refactor end-to-end
  (MD5 checksum match).
- **Seam created (not yet used):** because `tokio::io::DuplexStream` satisfies
  `PeerStream`, a future `MockConnector` + in-memory listener can hand out
  pre-wired duplex pairs, enabling peer-logic tests with no real sockets. Adding
  those tests is a follow-up, out of scope here.
- **Verification commands:** `cargo build`, `cargo clippy`, `cargo test`.

## Migration order (compiles at each step)

1. Add `src/peer/transport.rs` (traits + TCP impls); wire into `src/peer/mod.rs`.
2. Flip the two enum variants to `BoxedStream`; replace `Event`'s derived `Debug`
   with a manual impl and adjust `Command`'s `Debug` arm.
3. Thread `C: PeerConnector` through `Connection::spawn` / `establish_connection`
   / `ConnectionManager<C>` / `CommandExecutor<C>`.
4. Make `Client::spawn` / `run` generic over `L`/`C`; update `main.rs` and the
   `client` tests to pass `TcpListenerAdapter` + `TcpConnector`.
5. Verify with `cargo build`, `cargo clippy`, `cargo test`.

## Affected files

- `src/peer/transport.rs` (new)
- `src/peer/mod.rs` (export)
- `src/event/mod.rs` (enum variant + manual Debug)
- `src/command/mod.rs` (enum variant + Debug arm)
- `src/peer/connection.rs` (spawn/run/establish_connection generics + boxed stream)
- `src/peer/connection_manager.rs` (`ConnectionManager<C>`, connector field)
- `src/command/executor.rs` (`CommandExecutor<C>`, connector wiring)
- `src/client/mod.rs` (generic `spawn`/`run`; tests pass adapters)
- `src/event/handler.rs` (signature: `Option<BoxedStream>` instead of `Option<TcpStream>`)
- `src/main.rs` (wrap listener, pass connector)
