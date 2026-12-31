//! Runs a torrent, and finds peers for it.

pub mod config;
mod event_loop;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use log::{error, info};
use mainline::{Dht, DhtBuilder};
use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::sync::{mpsc, watch};
use tokio::task::spawn_blocking;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::core::MaxRate;
use crate::discovery::tracker::{self, Trackers};
use crate::discovery::{Sources, dht, tiers};
use crate::metainfo::Metainfo;
use crate::swarm::PeerSources;
use crate::swarm::event::Progress;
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
    /// Tells the event loop to stop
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
        Self::start_with(metainfo, config, Dht::builder()).await
    }

    /// [`Self::start`] with `dht` to build the node, in the place of the one on the real
    /// DHT
    async fn start_with(metainfo: Metainfo, config: Config, dht: DhtBuilder) -> Result<Self> {
        ensure!(!config.tick_interval.is_zero(), "the tick interval is 0");
        for (wait, what) in [
            (config.swarm.announcing.first_retry, "retry announcing"),
            (config.tracker.first_resend, "send a request again"),
            (config.swarm.searching.first_retry, "retry the DHT search"),
            (config.connections.accept_retry, "retry accepting"),
            (config.swarm.first_redial, "dial again"),
        ] {
            ensure!(!wait.is_zero(), "the wait to {what} is 0");
        }
        let rates = &config.rates;
        for (limit, rate) in [
            ("total download", rates.download.total),
            ("total upload", rates.upload.total),
            ("download per peer", rates.download.per_peer),
            ("upload per peer", rates.upload.per_peer),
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
        let tracker_groups = tiers::groups(
            metainfo.trackers.clone(),
            visibility,
            &mut StdRng::from_os_rng(),
        );
        let http = reqwest::Client::builder()
            .build()
            .context("failed to set up HTTP")?;
        let to_trackers = tracker::Announcement {
            info_hash: info_hash.clone(),
            peer_id: config.peer_id.clone(),
            port,
            config: config.tracker.clone(),
        };
        let (found_tx, found) = mpsc::channel(FOUND_BUFFER);
        let node = dht::Node::new(dht, info_hash, port, found_tx.clone());
        let opening = spawn_blocking(move || OpenTorrent::open(metainfo, config));
        // If this is dropped while the check waits for a thread, it never starts
        let torrent = AbortOnDropHandle::new(opening).await??;

        let (stats_tx, stats) = watch::channel(torrent.stats());
        let stop = CancellationToken::new();
        let (trackers, tracker_groups) = Trackers::new(tracker_groups, to_trackers, http, found_tx);
        let trackers = Arc::new(trackers);
        let discovery = Sources {
            trackers: Arc::clone(&trackers),
            node,
        };
        let event_loop = event_loop::run(
            torrent,
            Arc::new(transport),
            Arc::new(discovery),
            PeerSources {
                tracker_groups,
                visibility,
            },
            found,
            stats_tx,
            stop.clone(),
        );
        let last_stats = stats.clone();
        let running = tokio::spawn(async move {
            // A panic is an error like any other
            let result = catch_panic(event_loop).await.unwrap_or_else(|err| {
                error!("the event loop failed: {err:#}");
                Err(err.context("the event loop failed"))
            });
            // Only now, so that the trackers get the last stats
            let progress = Progress::from(&*last_stats.borrow());
            if let Err(err) = catch_panic(trackers.announce_stopped(progress)).await {
                error!("failed to tell the trackers we stopped: {err:#}");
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
