//! Runs a torrent, and finds peers for it.

pub mod config;
mod event_loop;
#[cfg(test)]
mod tests;

use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use log::{error, info};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinError, JoinSet, spawn_blocking};
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::core::MaxRate;
use crate::discovery::{dht, tiers, tracker};
use crate::metainfo::{Metainfo, Visibility};
use crate::swarm::stats::Stats;
use crate::transport::Tcp;
use config::Config;
use event_loop::{OpenTorrent, catch_panic};

/// How many addresses can wait for the event loop. When there are more, the trackers
/// and the DHT wait.
const FOUND_BUFFER: usize = 128;

/// Downloads a torrent and uploads it to others, until [`Self::stop`] or until it
/// fails.
///
/// Dropping it ends that too, but then the pieces that wait for the disk are lost,
/// and the trackers are not told.
pub struct Client {
    stats: watch::Receiver<Stats>,
    /// Tells the event loop to stop. Discovery stops after it.
    stop: CancellationToken,
    /// Owns all the other tasks, and returns why the event loop ended
    running: AbortOnDropHandle<Result<()>>,
}

impl Client {
    /// Opens or creates the torrent's files, finds the pieces that are there, and
    /// starts to look for peers. Returns after all the files are checked, which can
    /// take long.
    ///
    /// Later, a piece that can't be written ends the client at once: see
    /// [`Self::stats`].
    ///
    /// Reading files can't be stopped halfway. So if this is dropped before it
    /// returns, a check that has started goes on in the background. Nothing comes
    /// after it.
    pub async fn start(metainfo: Metainfo, config: Config) -> Result<Self> {
        Self::start_with(metainfo, config, dht::search).await
    }

    /// [`Self::start`] with `search_dht` in the place of [`dht::search`].
    async fn start_with<Searching>(
        metainfo: Metainfo,
        config: Config,
        search_dht: impl FnOnce(
            dht::Announcement,
            watch::Receiver<Stats>,
            mpsc::Sender<SocketAddr>,
            CancellationToken,
        ) -> Searching,
    ) -> Result<Self>
    where
        Searching: Future<Output = ()> + Send + 'static,
    {
        ensure!(!config.tick_interval.is_zero(), "the tick interval is 0");
        ensure!(
            !config.tracker.first_retry.is_zero(),
            "the wait to retry announcing is 0"
        );
        ensure!(
            !config.tracker.first_resend.is_zero(),
            "the wait to send a request again is 0"
        );
        ensure!(
            !config.dht.first_retry.is_zero(),
            "the wait to retry the DHT search is 0"
        );
        ensure!(
            !config.connections.accept_retry.is_zero(),
            "the wait to retry accepting is 0"
        );
        ensure!(
            !config.swarm.first_redial.is_zero(),
            "the wait to dial again is 0"
        );
        let rates = &config.rates;
        for (limit, rate) in [
            ("total download", rates.total.download),
            ("total upload", rates.total.upload),
            ("download per peer", rates.per_peer.download),
            ("upload per peer", rates.per_peer.upload),
        ] {
            match rate {
                MaxRate::Unlimited => (),
                MaxRate::AtMost(rate) => ensure!(
                    rate.bytes_per_second() >= 1.0,
                    "the limit on the {limit} is below 1 byte per second"
                ),
            }
        }
        // Before the files, so that nobody waits for the check to hear of a port
        // that is taken
        let transport = Tcp::bind(config.port)
            .await
            .with_context(|| format!("failed to listen on port {}", config.port))?;
        let port = transport.port()?;
        info!("listening on port {port}");

        let info_hash = metainfo.info.info_hash.clone();
        let visibility = metainfo.info.visibility;
        let tracker_groups = tiers::groups(metainfo.trackers.clone(), visibility, &mut rand::rng());
        let http = reqwest::Client::builder()
            .build()
            .context("failed to set up HTTP")?;
        let to_trackers = tracker::Announcement {
            info_hash: info_hash.clone(),
            peer_id: config.peer_id.clone(),
            port,
            config: config.tracker.clone(),
        };
        let to_dht = dht::Announcement {
            info_hash,
            port,
            config: config.dht.clone(),
        };
        let opening = spawn_blocking(move || OpenTorrent::open(metainfo, config));
        // If this is dropped while the check waits for a thread, it never starts
        let torrent = AbortOnDropHandle::new(opening).await??;

        let (stats_tx, stats) = watch::channel(torrent.stats());
        let (found_tx, found) = mpsc::channel(FOUND_BUFFER);
        let stop = CancellationToken::new();
        let stop_discovery = CancellationToken::new();
        let mut discovery = JoinSet::new();
        for trackers in tracker_groups {
            discovery.spawn(tracker::announce(
                trackers,
                to_trackers.clone(),
                http.clone(),
                stats.clone(),
                found_tx.clone(),
                stop_discovery.clone(),
            ));
        }
        match visibility {
            Visibility::Public => {
                discovery.spawn(search_dht(
                    to_dht,
                    stats.clone(),
                    found_tx,
                    stop_discovery.clone(),
                ));
            }
            Visibility::Private => info!("the torrent is private, so it stays off the DHT"),
        }
        let event_loop =
            event_loop::run(torrent, Arc::new(transport), found, stats_tx, stop.clone());
        let running = tokio::spawn(async move {
            let mut event_loop = pin!(catch_panic(event_loop));
            let ended = loop {
                tokio::select! {
                    ended = &mut event_loop => break ended,
                    Some(ended) = discovery.join_next() => log_panic(ended),
                }
            };
            // A panic is an error like any other
            let result = ended.unwrap_or_else(|err| {
                error!("the event loop failed: {err:#}");
                Err(err.context("the event loop failed"))
            });
            // Only now, so that the trackers get the last stats
            stop_discovery.cancel();
            while let Some(ended) = discovery.join_next().await {
                log_panic(ended);
            }
            result
        });
        Ok(Self {
            stats,
            stop,
            running: AbortOnDropHandle::new(running),
        })
    }

    /// How the torrent is doing, starting with the pieces that were on disk. When
    /// the client fails, `changed` does too, and [`Self::stop`] says why.
    pub fn stats(&self) -> watch::Receiver<Stats> {
        self.stats.clone()
    }

    /// Stops everything. Returns when the trackers are told, or didn't answer in time.
    ///
    /// Before that, the pieces that are complete are written, however long the disk
    /// takes. If one can't be written, returns the error, after trying the others. If
    /// the client failed before this, returns why. The pieces that waited for the disk
    /// then are lost, and will be downloaded again.
    pub async fn stop(self) -> Result<()> {
        self.stop.cancel();
        self.running.await?
    }
}

/// A task that looks for peers ended. The client goes on without it.
fn log_panic(ended: Result<(), JoinError>) {
    if let Err(err) = ended {
        error!("looking for peers failed: {err}");
    }
}
