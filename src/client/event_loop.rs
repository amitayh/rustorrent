//! Runs a torrent: tells the swarm what happens, and does what it says.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io;
use std::mem;
use std::net::SocketAddr;
use std::ops::ControlFlow;
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use futures::FutureExt;
use log::{debug, error, info, warn};
use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::watch;
use tokio::task::{JoinSet, spawn_blocking};
use tokio::time::{Instant, sleep, sleep_until, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::client::config::Config;
use crate::core::{NonZeroDuration, Stream};
use crate::discovery::{AnnounceResponse, Discovery};
use crate::geometry::{ByteRange, Geometry, PieceIndex, PieceSet};
use crate::message::Handshake;
use crate::metainfo::Metainfo;
use crate::piece_data::PieceData;
use crate::session::handshake::{Handshaken, initiate, respond};
use crate::session::{self, SessionContext};
use crate::storage::{PieceStore, Verdict};
use crate::swarm::event::{Announce, AnnounceEvent, Command, Event, SessionId, StoreError, ToPeer};
use crate::swarm::stats::Stats;
use crate::swarm::{PeerSources, Swarm};
use crate::transport::Transport;

/// How many events can wait for the loop. When there are more, all tasks wait, and then
/// the peers.
const EVENTS_BUFFER: usize = 128;

/// A torrent whose files are open and checked, ready to [`run`].
pub struct OpenTorrent {
    geometry: Arc<Geometry>,
    store: Arc<PieceStore>,
    /// The pieces that were on disk already
    have: PieceSet,
    /// What we send to every peer
    handshake: Handshake,
    config: Config,
}

impl OpenTorrent {
    /// Opens or creates the torrent's files, and finds the pieces that are there.
    /// Blocks the thread until that is done.
    pub fn open(metainfo: Metainfo, config: Config) -> Result<Self> {
        let info = metainfo.info;
        let geometry = Arc::new(Geometry::new(&info)?);
        let handshake = Handshake::new(info.info_hash.clone(), config.peer_id.clone());
        let (store, have) = PieceStore::open(
            info,
            Arc::clone(&geometry),
            &config.folder,
            config.storage.clone(),
        )?;
        Ok(Self {
            geometry,
            store: Arc::new(store),
            have,
            handshake,
            config,
        })
    }

    /// How things are until [`run`] publishes something newer.
    pub fn stats(&self) -> Stats {
        Stats::new(&self.geometry, &self.have)
    }
}

/// Downloads and uploads `torrent` until `stop`, or until a piece can't be written
/// to disk, which is an error. `discovery` finds the peers, by asking the `sources`.
///
/// Publishes the stats on every tick and when the phase changes. When this returns,
/// the last stats are published, and all the tasks it started have ended. Dropping it
/// ends them too, and then no tracker hears of it.
///
/// After `stop`, this first writes the pieces that are complete, and then tells the
/// trackers. If some pieces can't be written, it still tries the others, and returns the
/// first error. But when a write fails before `stop`, this only tells the trackers and
/// returns the error, because the disk may take forever for the rest. The pieces that wait
/// for it are lost then, and so they are after a drop. They are downloaded again the next
/// time.
///
/// Reading and writing files can't be stopped halfway. So after this has returned,
/// a block for a peer may still be read. After an error or a drop, pieces may still be
/// written too, if that had started.
pub async fn run<T: Transport, D: Discovery>(
    torrent: OpenTorrent,
    transport: Arc<T>,
    discovery: Arc<D>,
    sources: PeerSources,
    stats: watch::Sender<Stats>,
    stop: CancellationToken,
) -> Result<()> {
    EventLoop::start(torrent, transport, discovery, sources, stats)
        .run(stop)
        .await
}

struct EventLoop<T: Transport, D> {
    swarm: Swarm,
    stats: watch::Sender<Stats>,

    /// All that goes on beside the loop. Dropping this aborts it.
    tasks: JoinSet<()>,
    /// For all tasks but the one that accepts peers
    events_tx: mpsc::Sender<Event>,
    events: mpsc::Receiver<Event>,

    discovery: Arc<D>,
    /// Ends the announces and the search in progress
    stop_discovery: CancellationToken,

    transport: Arc<T>,
    handshake: Handshake,
    accepted: mpsc::Receiver<(T::Incoming, SocketAddr)>,
    /// From a peer that dialed us, until the swarm says what to do about it
    incoming: Option<T::Incoming>,

    session_context: SessionContext,
    /// Of the connections that have not ended
    handles: HashMap<SessionId, ConnectionHandle>,

    store: Arc<PieceStore>,
}

/// The loop's end of a connection, ready or not.
struct ConnectionHandle {
    to_peer: UnboundedSender<ToPeer>,
    hang_up: CancellationToken,
}

/// The other end, for the task of the connection.
struct Connection {
    id: SessionId,
    to_peer: UnboundedReceiver<ToPeer>,
    hang_up: CancellationToken,
    events: mpsc::Sender<Event>,
    context: SessionContext,
}

impl<T: Transport, D: Discovery> EventLoop<T, D> {
    fn start(
        torrent: OpenTorrent,
        transport: Arc<T>,
        discovery: Arc<D>,
        sources: PeerSources,
        stats: watch::Sender<Stats>,
    ) -> Self {
        let OpenTorrent {
            geometry,
            store,
            have,
            handshake,
            config,
        } = torrent;
        let (accepted_tx, accepted) = mpsc::channel(1);
        let mut tasks = JoinSet::new();
        // In the loop, accepting would start again at every other event, and it may take
        // more than one step
        tasks.spawn(accept_all(
            Arc::clone(&transport),
            accepted_tx,
            config.network.accept_retry,
        ));
        let (events_tx, events) = mpsc::channel(EVENTS_BUFFER);
        Self {
            swarm: Swarm::new(
                Arc::clone(&geometry),
                config.swarm,
                have,
                sources,
                StdRng::from_os_rng(),
                Instant::now(),
            ),
            stats,
            tasks,
            events_tx,
            events,
            discovery,
            stop_discovery: CancellationToken::new(),
            transport,
            handshake,
            accepted,
            incoming: None,
            session_context: SessionContext {
                geometry,
                read_buffer_size: config.network.read_buffer_size,
            },
            handles: HashMap::new(),
            store,
        }
    }

    /// Handles whatever happens, until the swarm has finished.
    async fn run(mut self, stop: CancellationToken) -> Result<()> {
        let mut flow = self.handle(Event::Started);
        // Ready only once, or the loop would never wait again
        let mut stopped = pin!(stop.cancelled().fuse());
        let result = loop {
            if let ControlFlow::Break(result) = flow {
                break result;
            }
            // In random order, so nothing that happens all the time holds up the rest
            flow = tokio::select! {
                () = &mut stopped => self.handle(Event::Stop),
                () = sleep_until(self.swarm.next_wakeup()) => self.wake_up(),
                Some((incoming, addr)) = self.accepted.recv() => {
                    self.incoming = Some(incoming);
                    self.handle(Event::Incoming(addr))
                }
                Some(event) = self.events.recv() => self.handle(event),
            };
        };
        self.tasks.shutdown().await;
        Ok(result?)
    }

    fn wake_up(&mut self) -> ControlFlow<Result<(), StoreError>> {
        // If this is late, blocks may have arrived in time and still be waiting here. Their
        // peers have not stalled. No more than are here now, because new ones may never
        // stop coming.
        for _ in 0..self.events.len() {
            if let Ok(event) = self.events.try_recv() {
                self.handle(event)?;
            }
        }
        self.handle(Event::WakeUp)
    }

    /// Breaks with the result once the swarm has finished.
    fn handle(&mut self, event: Event) -> ControlFlow<Result<(), StoreError>> {
        // The set keeps the tasks that have ended until this
        while self.tasks.try_join_next().is_some() {}
        if let Event::Disconnected(id) | Event::ConnectFailed(id) = event {
            self.handles.remove(&id);
        }
        for command in self.swarm.handle(Instant::now(), event) {
            match command {
                Command::Announce(announce) => self.announce(announce),
                Command::SearchDht => self.search_dht(),
                Command::Dial { id, addr, timeout } => self.dial(id, addr, timeout),
                Command::Accept { id, addr, timeout } => self.accept(id, addr, timeout),
                Command::Refuse(addr) => {
                    debug!("refused the connection from {addr}: we take no more now");
                    self.incoming = None;
                }
                Command::Send(id, message) => {
                    // The session may have ended without the swarm knowing it yet
                    if let Some(handle) = self.handles.get(&id) {
                        let _ = handle.to_peer.send(message);
                    }
                }
                Command::Read { to, range } => self.read(to, range),
                Command::Store { piece, data } => self.store(piece, data),
                Command::HangUp(id) => {
                    if let Some(handle) = self.handles.get(&id) {
                        handle.hang_up.cancel();
                    }
                }
                // The announces that come later get a new token
                Command::StopDiscovery => mem::take(&mut self.stop_discovery).cancel(),
                Command::Publish(stats) => {
                    self.stats.send_replace(stats);
                }
                // The last command
                Command::Finish(result) => return ControlFlow::Break(result),
            }
        }
        ControlFlow::Continue(())
    }

    /// Announces us to one tracker. An error is in the log at once.
    fn announce(&mut self, announce: Announce) {
        let discovery = Arc::clone(&self.discovery);
        let stop = self.stop_discovery.clone();
        let events = self.events_tx.clone();
        self.tasks.spawn(async move {
            let (tracker, about) = (announce.tracker, announce.event);
            let announcing = async { discovery.announce(announce).await };
            let event = match catch_panic(stop.run_until_cancelled(announcing)).await {
                Ok(Some(Ok(AnnounceResponse {
                    interval,
                    token,
                    peers,
                    skipped_peers: _,
                }))) => Event::Announced {
                    tracker,
                    interval,
                    token,
                    peers,
                },
                Ok(Some(Err(err))) => {
                    match about {
                        Some(AnnounceEvent::Stopped) => error!("{err:#}"),
                        Some(AnnounceEvent::Started) | None => warn!("{err:#}"),
                    }
                    Event::AnnounceFailed(tracker)
                }
                Ok(None) => Event::AnnounceFailed(tracker),
                // A bug of our own, unlike a tracker that fails
                Err(panic) => {
                    error!("an announce to {tracker:?} failed: {panic:#}");
                    Event::AnnounceFailed(tracker)
                }
            };
            // Without a loop there is nobody to tell
            let _ = events.send(event).await;
        });
    }

    /// Searches the DHT. An error is in the log at once.
    fn search_dht(&mut self) {
        let discovery = Arc::clone(&self.discovery);
        let stop = self.stop_discovery.clone();
        let events = self.events_tx.clone();
        self.tasks.spawn(async move {
            let searching = async { discovery.search_dht(&events).await };
            match catch_panic(stop.run_until_cancelled(searching)).await {
                Ok(None | Some(Ok(()))) => {}
                Ok(Some(Err(err))) | Err(err) => error!("DHT search failed: {err:#}"),
            }
            // Without a loop there is nobody to tell
            let _ = events.send(Event::SearchEnded).await;
        });
    }

    fn dial(&mut self, id: SessionId, addr: SocketAddr, limit: Duration) {
        info!("connecting to {addr}...");
        let transport = Arc::clone(&self.transport);
        let ours = self.handshake.clone();
        let connection = self.open(id);
        self.tasks.spawn(async move {
            let connecting = async move { initiate(transport.dial(addr).await?, &ours).await };
            let peer = attempt(limit, &connection.hang_up, connecting)
                .await
                .inspect_err(|err| debug!("failed to connect to {addr}: {err:#}"));
            connection.run(addr, peer).await;
        });
    }

    /// Lets the peer in that has just dialed us from `addr`.
    fn accept(&mut self, id: SessionId, addr: SocketAddr, limit: Duration) {
        let incoming = self.incoming.take().expect("nobody has dialed us");
        let transport = Arc::clone(&self.transport);
        let ours = self.handshake.clone();
        let connection = self.open(id);
        self.tasks.spawn(async move {
            let connecting =
                async move { respond(transport.complete(incoming).await?, &ours).await };
            let peer = attempt(limit, &connection.hang_up, connecting)
                .await
                .inspect_err(|err| debug!("refused the connection from {addr}: {err:#}"));
            connection.run(addr, peer).await;
        });
    }

    /// Makes both ends of a new connection, and keeps the loop's.
    fn open(&mut self, id: SessionId) -> Connection {
        let (to_peer, to_peer_rx) = mpsc::unbounded_channel();
        let hang_up = CancellationToken::new();
        let handle = ConnectionHandle {
            to_peer,
            hang_up: hang_up.clone(),
        };
        self.handles.insert(id, handle);
        Connection {
            id,
            to_peer: to_peer_rx,
            hang_up,
            events: self.events_tx.clone(),
            context: self.session_context.clone(),
        }
    }

    /// Reads a block for a peer. If it can't be read, the swarm says so in the log.
    fn read(&mut self, to: SessionId, range: ByteRange) {
        let store = Arc::clone(&self.store);
        let events = self.events_tx.clone();
        self.tasks.spawn(async move {
            let reading = spawn_blocking(move || store.read(range));
            // If the loop is dropped while this waits for a thread, it never starts
            let read = AbortOnDropHandle::new(reading).await;
            // The outer error is a panic
            let event = match read.unwrap_or_else(|err| Err(err.into())) {
                Ok(data) => Event::BlockRead { to, range, data },
                Err(err) => Event::ReadFailed {
                    to,
                    range,
                    reason: err.to_string(),
                },
            };
            // Without a loop there is nobody to tell
            let _ = events.send(event).await;
        });
    }

    /// Verifies a piece and writes it to disk. An error is in the log at once.
    fn store(&mut self, piece: PieceIndex, data: PieceData) {
        let store = Arc::clone(&self.store);
        let events = self.events_tx.clone();
        self.tasks.spawn(async move {
            let storing = spawn_blocking(move || store.store(piece, &data));
            // If the loop is dropped while this waits for a thread, it never starts
            let verdict = AbortOnDropHandle::new(storing).await;
            // A panic is an error like any other
            let event = match verdict.unwrap_or_else(|err| Err(io::Error::other(err))) {
                Ok(Verdict::Stored) => Event::PieceStored(piece),
                Ok(Verdict::Corrupt) => {
                    warn!("piece {piece} is corrupt");
                    Event::PieceCorrupt(piece)
                }
                Err(err) => {
                    let reason = err.to_string();
                    let failure = StoreError { piece, reason };
                    error!("{failure}");
                    Event::StoreFailed(failure)
                }
            };
            // Without a loop there is nobody to tell
            let _ = events.send(event).await;
        });
    }
}

impl Connection {
    /// Runs the session, unless we failed to connect. Always reports the end, and that
    /// only once.
    async fn run<S: Stream>(self, addr: SocketAddr, peer: Result<Handshaken<S>>) {
        let Self {
            id,
            to_peer,
            hang_up,
            events,
            context,
        } = self;
        let end = match peer {
            Ok(peer) => {
                info!("{id:?} connected to {addr}");
                // The swarm has to know the session before it hears from it. Without a loop
                // there is nobody to tell.
                let _ = events.send(Event::Connected(id)).await;
                let session = session::run(id, peer, to_peer, hang_up, events.clone(), context);
                match catch_panic(session).await {
                    Ok(end) => info!("{id:?} ended: {end}"),
                    Err(err) => error!("{id:?} ended: {err}"),
                }
                Event::Disconnected(id)
            }
            Err(_) => Event::ConnectFailed(id),
        };
        // Through the same channel as the peer's last blocks, so it can't overtake them
        let _ = events.send(end).await;
    }
}

/// Sends every peer that dials us to `accepted`, until nobody wants them. Waits for
/// `retry` after an error.
async fn accept_all<T: Transport>(
    transport: Arc<T>,
    accepted: mpsc::Sender<(T::Incoming, SocketAddr)>,
    retry: NonZeroDuration,
) {
    loop {
        // The outer error is a panic
        let next = catch_panic(async { transport.accept().await }).await;
        match next.unwrap_or_else(|err| Err(io::Error::other(err))) {
            Ok(connection) => {
                if accepted.send(connection).await.is_err() {
                    return;
                }
            }
            Err(err) => {
                warn!("failed to accept a connection: {err}");
                sleep(retry.get()).await;
            }
        }
    }
}

/// Fails if `connecting` takes longer than `limit`, or panics, or at `hang_up`.
async fn attempt<P>(
    limit: Duration,
    hang_up: &CancellationToken,
    connecting: impl Future<Output = Result<P>>,
) -> Result<P> {
    // Drops `connecting` inside, because that can panic too
    let limited = async move {
        tokio::select! {
            connected = timeout(limit, connecting) => {
                connected.unwrap_or_else(|_| Err(anyhow!("it took longer than {limit:?}")))
            }
            () = hang_up.cancelled() => Err(anyhow!("we closed the connection")),
        }
    };
    catch_panic(limited).await?
}

/// Fails if `task` panics, and says with what message.
pub async fn catch_panic<R>(task: impl Future<Output = R>) -> Result<R> {
    let caught = AssertUnwindSafe(task).catch_unwind().await;
    caught.map_err(|panic| {
        let literal = panic.downcast_ref::<&str>().copied();
        let message = literal.or(panic.downcast_ref::<String>().map(String::as_str));
        anyhow!("it panicked: {}", message.unwrap_or("(no message)"))
    })
}
