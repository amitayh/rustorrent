//! Runs a torrent: tells the swarm what happens, and does what it says.

#[cfg(test)]
mod tests;

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::panic::AssertUnwindSafe;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use futures::FutureExt;
use log::{debug, error, info, warn};
use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};
use tokio::task::{JoinError, JoinSet, spawn_blocking};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep, timeout};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::client::config::Config;
use crate::core::{RateLimit, Stream};
use crate::discovery::Discovery;
use crate::geometry::{Geometry, PieceIndex, PieceSet};
use crate::message::Handshake;
use crate::metainfo::Metainfo;
use crate::piece_data::PieceData;
use crate::session::handshake::{Handshaken, initiate, respond};
use crate::session::{self, SessionContext};
use crate::storage::{PieceStore, Verdict};
use crate::swarm::event::{
    AnnounceEvent, Command, Event, Progress, SessionId, SessionIds, ToPeer, TrackerId,
};
use crate::swarm::stats::{Phase, Stats};
use crate::swarm::{PeerSources, Swarm};
use crate::transport::Transport;

/// How many events of the sessions can wait for the loop. When there are more, the
/// sessions wait, and then the peers.
const EVENTS_BUFFER: usize = 128;

/// 30 years, which is as good as never. The time of a tick has to fit in an [`Instant`].
const MAX_TICK_INTERVAL: Duration = Duration::from_hours(30 * 365 * 24);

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
/// to disk, which is an error. `found` are addresses where a peer may be. Those that
/// `discovery` finds come through there too, when it asks the `sources`.
///
/// Publishes the stats on every tick and when the phase changes. When this returns,
/// the last stats are published, and all the tasks it started have ended. Dropping it
/// ends them too.
///
/// After `stop`, this first writes the pieces that are complete. If some can't be
/// written, it still tries the others, and returns the first error. But when a write
/// fails before `stop`, this returns the error at once, because the disk may take
/// forever for the rest. The pieces that wait for it are lost then, and so they are
/// after a drop. They are downloaded again the next time.
///
/// Reading and writing files can't be stopped halfway. So after this has returned,
/// a block for a peer may still be read. After an error or a drop, pieces may still be
/// written too, if that had started.
pub async fn run<T: Transport, D: Discovery>(
    torrent: OpenTorrent,
    transport: Arc<T>,
    discovery: Arc<D>,
    sources: PeerSources,
    found: mpsc::Receiver<SocketAddr>,
    stats: watch::Sender<Stats>,
    stop: CancellationToken,
) -> Result<()> {
    let mut event_loop = EventLoop::start(torrent, transport, discovery, sources, stats);
    let result = match event_loop.serve(found, stop).await {
        Ok(()) => event_loop.finish().await,
        Err(err) => {
            event_loop.give_up().await;
            Err(err)
        }
    };
    event_loop.publish();
    result
}

/// Dropping this aborts all the tasks in it.
struct EventLoop<T: Transport, D> {
    swarm: Swarm,
    stats: watch::Sender<Stats>,

    discovery: Arc<D>,
    /// The announces and the search in progress. They may wait for room in `found`, which
    /// only the loop makes, so it never waits for them except after aborting them.
    discovering: JoinSet<Event>,

    transport: Arc<T>,
    handshake: Handshake,
    connect_timeout: Duration,
    tick_interval: Duration,

    /// The task that waits for peers to dial us. Accepting may take more than one
    /// step, and in the loop it would start again at every other event.
    accepting: JoinSet<()>,
    accepted: mpsc::Receiver<(T::Incoming, SocketAddr)>,
    handshakes: JoinSet<Attempt<T::Stream>>,
    /// One for each connection that may be open now, from before its handshake until
    /// its session ends
    connection_permits: Arc<Semaphore>,

    session_ids: SessionIds,
    session_context: SessionContext,
    sessions: JoinSet<()>,
    /// Where to send messages for a peer. Removing one ends its session.
    to_peers: HashMap<SessionId, UnboundedSender<ToPeer>>,
    /// For the sessions
    events_tx: mpsc::Sender<Event>,
    events: mpsc::Receiver<Event>,

    stores: JoinSet<Result<Event>>,
    /// One for each store that may run now
    store_permits: Arc<Semaphore>,
}

/// How it went to connect to a peer and shake hands.
enum Attempt<S> {
    Connected(SocketAddr, Handshaken<S>, OwnedSemaphorePermit),
    /// We dialed this address
    DialFailed(SocketAddr),
    /// The peer dialed us, and nobody waits for it
    AcceptFailed,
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
        let mut accepting = JoinSet::new();
        accepting.spawn(accept(
            Arc::clone(&transport),
            accepted_tx,
            config.connections.accept_retry,
        ));
        let (events_tx, events) = mpsc::channel(EVENTS_BUFFER);
        let max_connections = config.connections.max_connections.get();
        let max_stores = config.storage.max_concurrent_stores.get();
        Self {
            swarm: Swarm::new(
                Arc::clone(&geometry),
                config.swarm,
                have,
                config.rates.download,
                sources,
                StdRng::from_os_rng(),
                Instant::now(),
            ),
            stats,
            discovery,
            discovering: JoinSet::new(),
            transport,
            handshake,
            connect_timeout: config.connections.connect_timeout,
            tick_interval: config.tick_interval,
            accepting,
            accepted,
            handshakes: JoinSet::new(),
            connection_permits: Arc::new(Semaphore::new(
                max_connections.min(Semaphore::MAX_PERMITS),
            )),
            session_ids: SessionIds::default(),
            session_context: SessionContext {
                geometry,
                store,
                config: config.session,
                upload_limit: RateLimit::new(config.rates.upload.total),
                upload_rate_per_peer: config.rates.upload.per_peer,
            },
            sessions: JoinSet::new(),
            to_peers: HashMap::new(),
            events_tx,
            events,
            stores: JoinSet::new(),
            store_permits: Arc::new(Semaphore::new(max_stores.min(Semaphore::MAX_PERMITS))),
        }
    }

    /// Handles whatever happens, until `stop` or an error.
    async fn serve(
        &mut self,
        mut found: mpsc::Receiver<SocketAddr>,
        stop: CancellationToken,
    ) -> Result<()> {
        self.handle(Event::Started);
        let tick_interval = self.tick_interval.min(MAX_TICK_INTERVAL);
        let mut ticks = interval_at(Instant::now() + tick_interval, tick_interval);
        // Without this, all the ticks that we missed come at once
        ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut stopped = pin!(stop.cancelled());
        loop {
            // In random order, so nothing that happens all the time holds up the rest
            tokio::select! {
                () = &mut stopped => return Ok(()),
                _ = ticks.tick() => self.tick(),
                Some(addr) = found.recv() => self.handle(Event::PeerFound(addr)),
                Some(event) = self.discovering.join_next() => self.discovered(event),
                Some((incoming, addr)) = self.accepted.recv() => self.respond(incoming, addr),
                Some(attempt) = self.handshakes.join_next() => self.attempted(attempt),
                Some(event) = self.events.recv() => self.handle(event),
                Some(stored) = self.stores.join_next() => self.stored(stored)?,
            }
        }
    }

    /// Ends everything after `stop`, and writes the pieces that are complete. Returns
    /// the error of the first that can't be written.
    async fn finish(&mut self) -> Result<()> {
        self.hang_up().await;
        // Only now, because the last events can complete a piece
        let mut result = Ok(());
        while let Some(stored) = self.stores.join_next().await {
            result = result.and(self.stored(stored));
        }
        result
    }

    /// Ends everything after a write failed, without waiting for the disk.
    async fn give_up(&mut self) {
        self.stores.shutdown().await;
        self.hang_up().await;
        // The last events can have completed a piece
        self.stores.shutdown().await;
    }

    /// Ends all announces, searches and connections, and handles the last events of the
    /// sessions.
    async fn hang_up(&mut self) {
        self.handle(Event::Stopping);
        self.discovering.shutdown().await;
        self.accepting.shutdown().await;
        self.handshakes.shutdown().await;
        // The sessions end now, but may first need room in `events`
        self.to_peers.clear();
        while !self.sessions.is_empty() {
            tokio::select! {
                Some(event) = self.events.recv() => self.handle(event),
                Some(_) = self.sessions.join_next() => {}
            }
        }
        while let Ok(event) = self.events.try_recv() {
            self.handle(event);
        }
    }

    fn tick(&mut self) {
        // If this tick is late, blocks may have arrived in time and still be waiting
        // here. Their peers have not stalled. No more than are here now, because new
        // ones may never stop coming.
        for _ in 0..self.events.len() {
            if let Ok(event) = self.events.try_recv() {
                self.handle(event);
            }
        }
        self.handle(Event::Tick);
        self.publish();
    }

    fn publish(&self) {
        self.stats.send_replace(self.swarm.stats());
    }

    fn handle(&mut self, event: Event) {
        if let Event::Disconnected(id) = event {
            self.to_peers.remove(&id);
            // Forgets the tasks that ended. If this session's is not quite there, it
            // is forgotten after the next one.
            while self.sessions.try_join_next().is_some() {}
        }
        for command in self.swarm.handle(Instant::now(), event) {
            match command {
                Command::Announce {
                    tracker,
                    event,
                    progress,
                } => self.announce(tracker, event, progress),
                Command::SearchDht => self.search_dht(),
                Command::Dial(addr) => self.dial(addr),
                Command::Send(id, message) => {
                    // The session may have ended without the swarm knowing it yet
                    if let Some(to_peer) = self.to_peers.get(&id) {
                        let _ = to_peer.send(message);
                    }
                }
                Command::Store { piece, data } => self.store(piece, data),
                Command::HangUp(id) => {
                    self.to_peers.remove(&id);
                }
            }
        }
    }

    /// Announces us to `tracker`. An error is in the log at once.
    fn announce(&mut self, tracker: TrackerId, event: Option<AnnounceEvent>, progress: Progress) {
        let discovery = Arc::clone(&self.discovery);
        self.discovering.spawn(async move {
            let announcing = async { discovery.announce(tracker, event, progress).await };
            match catch_panic(announcing).await {
                Ok(Ok(interval)) => Event::Announced { tracker, interval },
                Ok(Err(err)) => {
                    warn!("{err:#}");
                    Event::AnnounceFailed(tracker)
                }
                // A bug of our own, unlike a tracker that fails
                Err(panic) => {
                    error!("an announce to {tracker:?} failed: {panic:#}");
                    Event::AnnounceFailed(tracker)
                }
            }
        });
    }

    /// Searches the DHT. An error is in the log at once.
    fn search_dht(&mut self) {
        let discovery = Arc::clone(&self.discovery);
        self.discovering.spawn(async move {
            let searching = async { discovery.search_dht().await };
            if let Err(err) = catch_panic(searching).await.unwrap_or_else(Err) {
                error!("DHT search failed: {err:#}");
            }
            Event::SearchEnded
        });
    }

    /// A task in `discovering` is done.
    fn discovered(&mut self, event: Result<Event, JoinError>) {
        self.handle(event.expect("panics are caught, and nothing aborts it before the end"));
    }

    /// Connects to `addr`, once there is room for one more. Waits for that rather than
    /// fail, because a failed dial counts against the address.
    fn dial(&mut self, addr: SocketAddr) {
        let permits = Arc::clone(&self.connection_permits);
        let transport = Arc::clone(&self.transport);
        let ours = self.handshake.clone();
        let shaking_hands = attempt(self.connect_timeout, async move {
            initiate(transport.dial(addr).await?, &ours).await
        });
        self.handshakes.spawn(async move {
            let permit = permits.acquire_owned().await.expect("nobody closes this");
            info!("connecting to {addr}...");
            match shaking_hands.await {
                Ok(peer) => Attempt::Connected(addr, peer, permit),
                Err(err) => {
                    debug!("failed to connect to {addr}: {err:#}");
                    Attempt::DialFailed(addr)
                }
            }
        });
    }

    /// A peer dialed us from `addr`.
    fn respond(&mut self, incoming: T::Incoming, addr: SocketAddr) {
        let Ok(permit) = Arc::clone(&self.connection_permits).try_acquire_owned() else {
            debug!("refused the connection from {addr}: there are too many");
            return;
        };
        let transport = Arc::clone(&self.transport);
        let ours = self.handshake.clone();
        let shaking_hands = attempt(self.connect_timeout, async move {
            respond(transport.complete(incoming).await?, &ours).await
        });
        self.handshakes.spawn(async move {
            match shaking_hands.await {
                Ok(peer) => Attempt::Connected(addr, peer, permit),
                Err(err) => {
                    debug!("refused the connection from {addr}: {err:#}");
                    Attempt::AcceptFailed
                }
            }
        });
    }

    /// A task in `handshakes` is done.
    fn attempted(&mut self, attempt: Result<Attempt<T::Stream>, JoinError>) {
        match attempt.expect("panics are caught, and nothing aborts it before the end") {
            Attempt::Connected(addr, peer, permit) => self.connected(addr, peer, permit),
            Attempt::DialFailed(addr) => self.handle(Event::DialFailed(addr)),
            Attempt::AcceptFailed => {}
        }
    }

    fn connected(
        &mut self,
        addr: SocketAddr,
        peer: Handshaken<T::Stream>,
        permit: OwnedSemaphorePermit,
    ) {
        let id = self.session_ids.next_id();
        info!("{id:?} connected to {addr}");
        let (to_peer, to_peer_rx) = mpsc::unbounded_channel();
        self.to_peers.insert(id, to_peer);
        // The swarm has to know the session before it hears from it
        self.handle(Event::Connected(id, addr));
        self.sessions.spawn(run_session(
            id,
            peer,
            permit,
            to_peer_rx,
            self.events_tx.clone(),
            self.session_context.clone(),
        ));
    }

    /// Verifies a piece and writes it to disk, when it is its turn. An error is in the
    /// log at once.
    fn store(&mut self, piece: PieceIndex, data: PieceData) {
        let store = Arc::clone(&self.session_context.store);
        let permits = Arc::clone(&self.store_permits);
        self.stores.spawn(async move {
            let _permit = permits.acquire().await.expect("nobody closes this");
            let storing = spawn_blocking(move || store.store(piece, &data));
            // If the loop is dropped while this waits for a thread, it never starts
            let verdict = AbortOnDropHandle::new(storing)
                .await
                // A panic is an error like any other
                .unwrap_or_else(|err| Err(io::Error::other(err)))
                .with_context(|| format!("failed to store piece {piece}"))
                .inspect_err(|err| error!("{err:#}"))?;
            Ok(match verdict {
                Verdict::Stored => Event::PieceStored(piece),
                Verdict::Corrupt => {
                    warn!("piece {piece} is corrupt");
                    Event::PieceCorrupt(piece)
                }
            })
        });
    }

    /// A task in `stores` is done.
    fn stored(&mut self, event: Result<Result<Event>, JoinError>) -> Result<()> {
        self.handle(event??);
        match self.swarm.phase() {
            Phase::Leeching => {}
            // This was the last piece, because there is nothing to store afterwards
            Phase::Seeding => {
                info!("the download is complete");
                self.publish();
            }
        }
        Ok(())
    }
}

/// Sends every peer that dials us to `accepted`, until nobody wants them. Waits for
/// `retry` after an error.
async fn accept<T: Transport>(
    transport: Arc<T>,
    accepted: mpsc::Sender<(T::Incoming, SocketAddr)>,
    retry: Duration,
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
                sleep(retry).await;
            }
        }
    }
}

/// Fails if `connecting` takes longer than `limit`, or panics.
async fn attempt<P>(limit: Duration, connecting: impl Future<Output = Result<P>>) -> Result<P> {
    // Drops `connecting` inside, because that can panic too
    let limited = async move {
        timeout(limit, connecting)
            .await
            .unwrap_or_else(|_| Err(anyhow!("it took longer than {limit:?}")))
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

/// Runs a session, and always reports its end. By then, `permit` is free again.
async fn run_session<S: Stream>(
    id: SessionId,
    peer: Handshaken<S>,
    permit: OwnedSemaphorePermit,
    to_peer: UnboundedReceiver<ToPeer>,
    events: mpsc::Sender<Event>,
    context: SessionContext,
) {
    let session = session::run(id, peer, to_peer, events.clone(), context);
    match catch_panic(session).await {
        Ok(end) => info!("{id:?} ended: {end}"),
        Err(err) => error!("{id:?} ended: {err}"),
    }
    drop(permit);
    // Through the same channel as the peer's last blocks, so it can't overtake them.
    // Without a loop there is nobody to tell.
    let _ = events.send(Event::Disconnected(id)).await;
}
