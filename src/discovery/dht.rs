//! Finds peers through the DHT.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Result, bail};
use log::{error, info};
use mainline::Dht;
use mainline::Id;
use mainline::async_dht::AsyncDht;
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep};
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;

use super::config::DhtConfig;
use crate::core::Sha1;
use crate::swarm::stats::{Phase, Stats};

/// The torrent that we announce on the DHT and search for there.
#[derive(Debug, Clone)]
pub struct Announcement {
    pub info_hash: Sha1,
    /// Where we listen for peers
    pub port: u16,
    pub config: DhtConfig,
}

/// Announces us and searches for peers until `stop`: on the interval that the config
/// says, and sooner while no peer is connected. The peers it finds go into `found`.
pub async fn search(
    announcement: Announcement,
    stats: watch::Receiver<Stats>,
    found: mpsc::Sender<SocketAddr>,
    stop: CancellationToken,
) {
    search_from(Dht::client, announcement, stats, found, stop).await
}

/// [`search`] through the nodes that `start` creates.
async fn search_from(
    start: impl FnOnce() -> io::Result<Dht> + Clone + Send + 'static,
    announcement: Announcement,
    stats: watch::Receiver<Stats>,
    found: mpsc::Sender<SocketAddr>,
    stop: CancellationToken,
) {
    tokio::select! {
        biased;
        () = stop.cancelled() => info!("DHT search stopped"),
        () = keep_searching(start, announcement, stats, found) => {}
    }
}

/// Never returns: it is dropped to stop it, whatever it is waiting for.
async fn keep_searching(
    start: impl FnOnce() -> io::Result<Dht> + Clone + Send + 'static,
    announcement: Announcement,
    mut stats: watch::Receiver<Stats>,
    found: mpsc::Sender<SocketAddr>,
) {
    let config = &announcement.config;
    let mut node = None;
    let mut retry = config.first_retry;
    loop {
        node = match look_up(node, start.clone(), &announcement, &found).await {
            Ok(dht) => Some(dht),
            Err(err) => {
                error!("DHT search failed: {err:#}");
                // A node resolves the bootstrap hosts only when it starts. One that
                // started offline would never reach the DHT.
                None
            }
        };
        retry = pause(config, retry, &mut stats).await;
    }
}

/// Waits from the end of a search until the next one is due: after `retry`, or after
/// the interval while a peer is connected. Returns the `retry` for the next time.
async fn pause(
    config: &DhtConfig,
    mut retry: Duration,
    stats: &mut watch::Receiver<Stats>,
) -> Duration {
    let searched = Instant::now();
    let interval = config.interval.max(config.first_retry);
    loop {
        let latest = stats.borrow_and_update().clone();
        let (wait, next_retry) = if latest.connected_peers > 0 {
            match latest.phase() {
                Phase::Leeching => retry = config.first_retry,
                // It may be another seeder, which we hang up on. The next search would
                // find it again, and so on.
                Phase::Seeding => {}
            }
            (interval, retry)
        } else {
            (retry, retry.saturating_mul(2).min(interval))
        };
        tokio::select! {
            () = sleep(wait.saturating_sub(searched.elapsed())) => return next_retry,
            Ok(()) = stats.changed() => {}
        }
    }
}

/// Searches once, through `node` or else through a new one. Returns the node, unless
/// it can't reach the DHT.
async fn look_up(
    node: Option<AsyncDht>,
    start: impl FnOnce() -> io::Result<Dht> + Send + 'static,
    announcement: &Announcement,
    found: &mpsc::Sender<SocketAddr>,
) -> Result<AsyncDht> {
    let dht = match node {
        Some(dht) => dht,
        None => {
            info!("starting DHT node...");
            // Blocks until the node's thread has resolved the bootstrap hosts
            tokio::task::spawn_blocking(start).await??.as_async()
        }
    };
    if !dht.bootstrapped().await {
        bail!("DHT node failed to bootstrap");
    }

    let info_hash = Id::from(announcement.info_hash.0);
    match dht.announce_peer(info_hash, Some(announcement.port)).await {
        Ok(_) => info!("announced on DHT for info_hash {info_hash:?}"),
        Err(err) => error!("failed to announce on DHT: {err}"),
    }

    let mut results = dht.get_peers(info_hash);
    while let Some(peers) = results.next().await {
        info!("DHT discovered {} peer(s)", peers.len());
        for peer in peers {
            if found.send(SocketAddr::from(peer)).await.is_err() {
                return Ok(dht);
            }
        }
    }
    info!("DHT search ended");
    Ok(dht)
}

/// The searches run on a network of nodes on loopback, never on the real DHT.
#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::sync::{Arc, Mutex};

    use mainline::Testnet;
    use tokio::task::JoinHandle;
    use tokio::time::{sleep_until, timeout};

    use super::*;
    use crate::swarm::stats::Traffic;

    const INFO_HASH: Sha1 = Sha1([7; 20]);
    const PORT: u16 = 6881;
    const US: &str = "127.0.0.1:6881";
    const OTHER_PORT: u16 = 7000;
    const OTHER: &str = "127.0.0.1:7000";
    const SHORT: Duration = Duration::from_millis(50);
    /// For what should happen: long, so that a starved machine passes too
    const PATIENCE: Duration = Duration::from_secs(10);
    const MINUTE: Duration = Duration::from_mins(1);

    fn stats(connected_peers: usize) -> Stats {
        Stats {
            total_pieces: 6,
            completed_pieces: 0,
            connected_peers,
            left: 100,
            download: Traffic::EMPTY,
            upload: Traffic::EMPTY,
        }
    }

    fn seeding(connected_peers: usize) -> Stats {
        Stats {
            completed_pieces: 6,
            left: 0,
            ..stats(connected_peers)
        }
    }

    fn testnet() -> Testnet {
        Testnet::builder(10).build().expect("no testnet")
    }

    /// Every lookup takes as long as its timeout, because some node never answers.
    fn node_of(testnet: &Testnet) -> Dht {
        Dht::builder()
            .bootstrap(&testnet.bootstrap)
            .bind_address(Ipv4Addr::LOCALHOST)
            .request_timeout(Duration::from_millis(300))
            .build()
            .expect("no node")
    }

    async fn announce_other(testnet: &Testnet) -> AsyncDht {
        let other = node_of(testnet).as_async();
        other
            .announce_peer(Id::from(INFO_HASH.0), Some(OTHER_PORT))
            .await
            .expect("announce failed");
        other
    }

    /// Starts these nodes one after the other. There are no more after that.
    fn in_turn<const N: usize>(
        nodes: [io::Result<Dht>; N],
    ) -> impl FnOnce() -> io::Result<Dht> + Clone + Send + 'static {
        let nodes = Arc::new(Mutex::new(nodes.into_iter()));
        move || {
            let next = nodes.lock().unwrap().next();
            next.unwrap_or_else(|| Err(io::Error::other("one node too many")))
        }
    }

    /// Starts no node, but tells when it was asked to.
    fn offline() -> (
        impl FnOnce() -> io::Result<Dht> + Clone + Send + 'static,
        mpsc::UnboundedReceiver<Instant>,
    ) {
        let (tell, attempts) = mpsc::unbounded_channel();
        let start = move || {
            tell.send(Instant::now()).unwrap();
            Err(io::Error::other("offline"))
        };
        (start, attempts)
    }

    struct Searching {
        task: JoinHandle<()>,
        found: mpsc::Receiver<SocketAddr>,
        stats: watch::Sender<Stats>,
        stop: CancellationToken,
    }

    impl Searching {
        /// Nobody is connected yet.
        fn start(
            start: impl FnOnce() -> io::Result<Dht> + Clone + Send + 'static,
            config: DhtConfig,
        ) -> Self {
            let announcement = Announcement {
                info_hash: INFO_HASH,
                port: PORT,
                config,
            };
            let (stats, stats_rx) = watch::channel(stats(0));
            let (found_tx, found) = mpsc::channel(1);
            let stop = CancellationToken::new();
            let task = tokio::spawn(search_from(
                start,
                announcement,
                stats_rx,
                found_tx,
                stop.clone(),
            ));
            Self {
                task,
                found,
                stats,
                stop,
            }
        }

        async fn finds(&mut self, peer: &str) {
            let peer = peer.parse().unwrap();
            timeout(PATIENCE, async {
                while self.found.recv().await.expect("the search ended") != peer {}
            })
            .await
            .expect("not found")
        }

        async fn stop(self) {
            self.stop.cancel();
            timeout(PATIENCE, self.task)
                .await
                .expect("the search did not stop")
                .expect("the search panicked");
        }
    }

    #[tokio::test]
    async fn finds_a_peer_and_announces_us() {
        let testnet = testnet();
        let other = announce_other(&testnet).await;

        let node = in_turn([Ok(node_of(&testnet))]);
        let mut searching = Searching::start(node, DhtConfig::default());
        searching.finds(OTHER).await;

        let mut announced = other.get_peers(Id::from(INFO_HASH.0));
        let us = US.parse().unwrap();
        timeout(PATIENCE, async {
            while let Some(peers) = announced.next().await {
                if peers.contains(&us) {
                    return;
                }
            }
            panic!("we were not announced");
        })
        .await
        .expect("no answer from the testnet");
        searching.stop().await;
    }

    #[tokio::test]
    async fn searches_again_through_the_same_node_while_nobody_is_connected() {
        let testnet = testnet();
        let config = DhtConfig {
            first_retry: SHORT,
            ..DhtConfig::default()
        };
        let node = in_turn([Ok(node_of(&testnet))]);
        let mut searching = Searching::start(node, config);
        searching.finds(US).await;

        announce_other(&testnet).await;

        searching.finds(OTHER).await;
        searching.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn searches_get_further_apart_until_a_peer_connects() {
        let testnet = testnet();
        let node = in_turn([Ok(node_of(&testnet))]);
        let mut searching = Searching::start(node, DhtConfig::default());
        let started = Instant::now();

        // Not a `timeout`: during a search, the clock would jump to it
        let stop = searching.stop.clone();
        std::thread::spawn(move || {
            std::thread::sleep(3 * PATIENCE);
            stop.cancel();
        });

        let mut minutes = Vec::new();
        while minutes.len() < 5 {
            searching.found.recv().await.expect("not found");
            minutes.push(started.elapsed().as_secs() / 60);
            // One search finds us several times
            minutes.dedup();
            // From the third search to the fourth
            let connected_peers = if minutes.len() == 3 { 1 } else { 0 };
            searching.stats.send_replace(stats(connected_peers));
        }

        assert_eq!(minutes, [0, 1, 3, 18, 19]);
        searching.stop().await;
    }

    #[tokio::test]
    async fn gets_over_nodes_that_cant_reach_the_dht() {
        let testnet = testnet();
        // What a node is like when it starts offline
        let lonely = Dht::builder()
            .no_bootstrap()
            .bind_address(Ipv4Addr::LOCALHOST)
            .build();
        let config = DhtConfig {
            first_retry: SHORT,
            ..DhtConfig::default()
        };
        let nodes = in_turn([
            Err(io::Error::other("no socket")),
            lonely,
            Ok(node_of(&testnet)),
        ]);

        let mut searching = Searching::start(nodes, config);

        searching.finds(US).await;
        searching.stop().await;
    }

    #[tokio::test]
    async fn stopping_interrupts_a_search_that_nobody_reads() {
        let testnet = testnet();
        let node = in_turn([Ok(node_of(&testnet))]);
        let searching = Searching::start(node, DhtConfig::default());
        // There is room for one address, and every node of the testnet sends some
        timeout(PATIENCE, async {
            while searching.found.is_empty() {
                sleep(SHORT).await;
            }
        })
        .await
        .expect("nothing found");

        searching.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_interrupts_the_wait() {
        let (start, mut attempts) = offline();
        let searching = Searching::start(start, DhtConfig::default());
        attempts.recv().await.unwrap();
        sleep(SHORT).await;

        searching.stop().await;
    }

    /// The minutes when it searches, if it never reaches the DHT. `changes` are the stats
    /// from some minutes on. Before that, nobody is connected.
    async fn searches(config: DhtConfig, changes: &[(u32, Stats)]) -> Vec<u64> {
        let (start, mut attempts) = offline();
        let searching = Searching::start(start, config);
        let started = Instant::now();
        for (minute, stats) in changes {
            sleep_until(started + *minute * MINUTE).await;
            searching.stats.send_replace(stats.clone());
        }

        let mut minutes = Vec::new();
        for _ in 0..7 {
            let attempt = attempts.recv().await.unwrap();
            minutes.push((attempt - started).as_secs() / 60);
        }
        searching.stop().await;
        minutes
    }

    #[tokio::test(start_paused = true)]
    async fn failed_searches_get_further_apart_up_to_the_interval() {
        let nobody = searches(DhtConfig::default(), &[]).await;

        assert_eq!(nobody, [0, 1, 3, 7, 15, 30, 45]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_connects_during_the_wait_starts_the_waits_over() {
        let stays = searches(DhtConfig::default(), &[(10, stats(1))]).await;
        let leaves = searches(DhtConfig::default(), &[(10, stats(1)), (12, stats(0))]).await;

        assert_eq!(stays, [0, 1, 3, 7, 22, 37, 52]);
        assert_eq!(leaves, [0, 1, 3, 7, 12, 14, 18]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_peer_that_comes_and_goes_while_we_seed_doesnt_start_the_waits_over() {
        let changes = [(10, seeding(1)), (12, seeding(0))];
        let minutes = searches(DhtConfig::default(), &changes).await;

        assert_eq!(minutes, [0, 1, 3, 7, 15, 30, 45]);
    }

    #[tokio::test(start_paused = true)]
    async fn searches_are_never_closer_than_the_first_retry() {
        let config = DhtConfig {
            interval: Duration::ZERO,
            first_retry: 5 * MINUTE,
        };

        for changes in [&[][..], &[(1, stats(1))], &[(1, stats(1)), (2, stats(0))]] {
            let minutes = searches(config.clone(), changes).await;
            assert_eq!(minutes, [0, 5, 10, 15, 20, 25, 30], "{changes:?}");
        }
    }
}
