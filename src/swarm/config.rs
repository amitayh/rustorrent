use std::num::{NonZeroU32, NonZeroUsize};
use std::thread::available_parallelism;
use std::time::Duration;

use crate::core::Rates;
use crate::geometry::Geometry;
use crate::swarm::order::PieceOrder;

/// When to look for peers, whom to connect to, how to download, and whom to serve.
#[derive(Debug, Clone)]
pub struct SwarmConfig {
    pub announcing: AnnounceConfig,
    pub searching: SearchConfig,
    pub connecting: ConnectConfig,
    pub downloading: DownloadConfig,
    pub uploading: UploadConfig,
    /// The rates in the stats, and those that say which peers are the fastest, are
    /// averages over this long. With 0, they are all 0.
    ///
    /// Every tick in this time takes a little memory for each peer. With
    /// `Duration::MAX` the rates are averages over the whole connection, and that
    /// memory never stops growing.
    pub rate_window: Duration,
    /// How often the stats are published. The times in the groups above are only as exact
    /// as this, but for those that a task keeps by itself: `connect_timeout`, and the
    /// timeouts of announces. With 0, [`Client::start`](crate::Client::start) returns an
    /// error.
    ///
    /// `Duration::MAX` means never, and then we don't serve any peer, ask the trackers and
    /// the DHT for peers only at the start, and may not dial anyone again. We also send no
    /// keep-alives, and don't hang up on a peer that is silent or doesn't read. The limits
    /// on the rates don't wait for this.
    pub tick_interval: Duration,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            announcing: AnnounceConfig::default(),
            searching: SearchConfig::default(),
            connecting: ConnectConfig::default(),
            downloading: DownloadConfig::default(),
            uploading: UploadConfig::default(),
            // Follows a peer's speed, but not every pause
            rate_window: Duration::from_secs(10),
            tick_interval: Duration::from_secs(1),
        }
    }
}

/// When to announce to a tracker. `Duration::MAX` means never.
#[derive(Debug, Clone)]
pub struct AnnounceConfig {
    /// The first wait after all trackers of a tier have failed, or all trackers of a
    /// private torrent. As long as there is another one to try, there is no wait. No
    /// other wait is shorter than this, whatever the tracker asks for and the limits
    /// below say. With 0, [`Client::start`](crate::Client::start) returns an error.
    pub first_retry: Duration,
    /// The wait doubles each time that all of them fail again, up to this
    pub max_retry: Duration,
    /// The longest wait a tracker can ask for
    pub max_interval: Duration,
    /// The time allowed for each announce but the last. Over UDP, more than a minute is no
    /// use: that is how long a tracker knows our connection.
    pub timeout: Duration,
    /// The time allowed for the last announce, "stopped", which holds up shutdown
    pub stop_timeout: Duration,
}

impl Default for AnnounceConfig {
    fn default() -> Self {
        Self {
            first_retry: Duration::from_secs(15),
            max_retry: Duration::from_mins(30),
            max_interval: Duration::from_hours(3),
            timeout: Duration::from_secs(15),
            stop_timeout: Duration::from_secs(5),
        }
    }
}

/// When to search the DHT again. `Duration::MAX` means never.
#[derive(Debug, Clone)]
pub struct SearchConfig {
    /// The time from one search to the next, while a peer is connected
    pub interval: Duration,
    /// The first wait while no peer is connected. Each one after it is twice as long,
    /// up to `interval`. A peer that connects starts the waits over, but not while we
    /// seed. No two searches are closer than this, whatever `interval` says. With 0,
    /// [`Client::start`](crate::Client::start) returns an error.
    pub first_retry: Duration,
}

impl Default for SearchConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_mins(15),
            first_retry: Duration::from_mins(1),
        }
    }
}

/// How to get connected to peers, whoever dials, and when to hang up on them.
/// `Duration::MAX` means never, and `NonZeroUsize::MAX` means no limit.
#[derive(Debug, Clone)]
pub struct ConnectConfig {
    /// The most connections at once. Those that are not ready yet count too, whoever
    /// dials. With this many, a peer that dials us is refused, and our own dials wait.
    /// They get the next free places, so only a number above
    /// [`max_peers`](Self::max_peers) keeps room for peers that dial us.
    pub max_connections: NonZeroUsize,
    /// Nobody is dialed while this many peers are connected or being dialed. Peers that
    /// dial us count too, but are refused only when there are
    /// [`max_connections`](Self::max_connections).
    pub max_peers: NonZeroUsize,
    /// The time to connect to a peer and shake hands, both together
    pub connect_timeout: Duration,
    /// The wait before an address is dialed again, after its peer was lost or could not
    /// be reached. It doubles with every failure after the first in a row. A
    /// connection that is lost sooner than this is a failure too.
    ///
    /// With 0, [`Client::start`](crate::Client::start) returns an error. `Duration::MAX`
    /// means never, and then the address is forgotten at once.
    pub first_redial: Duration,
    /// After this many failures in a row, an address is forgotten until it is found again
    pub max_failed_dials: NonZeroU32,
    /// The most addresses to remember, also those of peers that are connected. While
    /// there are this many, new ones are ignored.
    pub max_addresses: NonZeroUsize,
    /// We hang up on a peer that sends nothing for this long, and on one that takes no
    /// whole message of what we send for this long. So a peer has to take each message,
    /// such as a block, within this time. We hang up at the tick after the one at which
    /// the time was up.
    pub idle_timeout: Duration,
    /// After we send nothing for this long, we send a keep-alive
    pub keep_alive_interval: Duration,
    /// The most messages that may wait to be sent to a peer, besides a `Have` for every
    /// piece. With more, we hang up.
    ///
    /// A peer that reads never gets near the default of 10,000, unless
    /// [`requests_per_peer`](DownloadConfig::requests_per_peer) does.
    pub max_unsent_messages: NonZeroUsize,
}

impl Default for ConnectConfig {
    fn default() -> Self {
        Self {
            // Leaves room above `max_peers` for peers that dial us, and stays below the
            // 256 files that macOS lets a program open by default
            max_connections: const { NonZeroUsize::new(150).unwrap() },
            // Well below the 256 files that macOS lets a program open by default
            max_peers: const { NonZeroUsize::new(100).unwrap() },
            connect_timeout: Duration::from_secs(10),
            first_redial: Duration::from_mins(1),
            max_failed_dials: const { NonZeroU32::new(5).unwrap() },
            max_addresses: const { NonZeroUsize::new(1000).unwrap() },
            // Twice the time after which peers usually send a keep-alive
            idle_timeout: Duration::from_mins(4),
            keep_alive_interval: Duration::from_mins(2),
            max_unsent_messages: const { NonZeroUsize::new(10_000).unwrap() },
        }
    }
}

/// How to download. `Duration::MAX` means never, and `NonZeroUsize::MAX` or `usize::MAX`
/// means no limit.
#[derive(Debug, Clone)]
pub struct DownloadConfig {
    /// How fast peers send us blocks. We ask for no more than that. Only block data
    /// counts, as in [`Stats`](crate::Stats), and the limits hold on average: after a
    /// pause, a second's worth goes at once, and up to a block more.
    ///
    /// With a rate below 1 byte per second, [`Client::start`](crate::Client::start)
    /// returns an error.
    pub rates: Rates,
    /// The most blocks one peer is asked for at a time. Every request is a message, and
    /// we hang up when more than
    /// [`max_unsent_messages`](ConnectConfig::max_unsent_messages) wait to be sent, which
    /// is 10,000 by default. So keep this well below that, or raise that too.
    pub requests_per_peer: NonZeroUsize,
    /// In end game, the most peers that are asked for the same block
    pub end_game_requesters: NonZeroUsize,
    /// Which pieces to download first
    pub piece_order: PieceOrder,
    /// No piece is started while pieces of this many bytes wait for the disk.
    /// One piece may always wait, however large it is.
    pub max_storing_bytes: usize,
    /// The most pieces that are verified and written to disk at the same time
    pub max_concurrent_stores: NonZeroUsize,
    /// A peer that delivers nothing for this long, while it was asked for blocks,
    /// has stalled
    pub stall_timeout: Duration,
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            rates: Rates::default(),
            // 64 x 16 KiB = 1 MiB in flight, or about 10 MB/s from a peer 100 ms away
            requests_per_peer: const { NonZeroUsize::new(64).unwrap() },
            // Enough to get around a slow peer, and each of the last blocks is
            // downloaded in vain at most once
            end_game_requesters: const { NonZeroUsize::new(2).unwrap() },
            piece_order: PieceOrder::RarestFirst,
            max_storing_bytes: 64 * 1024 * 1024,
            // Hashing keeps a core busy, so more at a time gains nothing
            max_concurrent_stores: available_parallelism().unwrap_or(NonZeroUsize::MIN),
            stall_timeout: Duration::from_secs(30),
        }
    }
}

impl DownloadConfig {
    /// `max_storing_bytes` as a number of pieces.
    pub(crate) fn max_storing(&self, geometry: &Geometry) -> NonZeroUsize {
        let first = geometry.piece(0).expect("a torrent has a piece");
        // The first piece has the full length, unless it is the only one
        let pieces = self.max_storing_bytes / geometry.piece_size(first);
        NonZeroUsize::new(pieces).unwrap_or(NonZeroUsize::MIN)
    }
}

/// How to upload, and to whom. `Duration::MAX` means never, and `NonZeroUsize::MAX` means
/// no limit.
#[derive(Debug, Clone)]
pub struct UploadConfig {
    /// How fast we send blocks. Only block data counts, as in [`Stats`](crate::Stats), and
    /// the limits hold on average: after a pause, a second's worth goes at once, and up to
    /// a block more.
    ///
    /// With a total of less than about 10 KB/s, a block can take so long that peers stop
    /// waiting for it. With a rate below 1 byte per second,
    /// [`Client::start`](crate::Client::start) returns an error.
    pub rates: Rates,
    /// How many peers we serve because they are the fastest. One more is served
    /// at random.
    pub slots: NonZeroUsize,
    /// The time from one choking round to the next
    pub choking_interval: Duration,
    /// How many choking rounds the peer that is served at random keeps its slot
    pub rounds_per_rotation: NonZeroU32,
    /// The most requests of a peer that wait to be read from disk. When it asks for more,
    /// we ignore that.
    pub max_requests: NonZeroUsize,
    /// The most blocks that are read from disk for a peer and not sent yet
    pub reads_ahead: NonZeroUsize,
}

impl Default for UploadConfig {
    fn default() -> Self {
        Self {
            rates: Rates::default(),
            slots: const { NonZeroUsize::new(3).unwrap() },
            choking_interval: Duration::from_secs(10),
            rounds_per_rotation: const { NonZeroU32::new(3).unwrap() },
            // As many as clients usually ask one peer for at a time
            max_requests: const { NonZeroUsize::new(250).unwrap() },
            // Enough to keep the connection busy while the next block is read
            reads_ahead: const { NonZeroUsize::new(4).unwrap() },
        }
    }
}
