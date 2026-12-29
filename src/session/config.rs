use std::num::NonZeroUsize;
use std::time::Duration;

/// The limits of the connection to one peer. `Duration::MAX` means never, and
/// `NonZeroUsize::MAX` means no limit.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// A session ends when the peer sends nothing for this long, or takes nothing
    /// of what we send for this long. After a write failed, this is also the longest
    /// that we go on reading what the peer sent before.
    pub idle_timeout: Duration,
    /// After we send nothing for this long, we send a keep-alive
    pub keep_alive_interval: Duration,
    /// The most upload requests of the peer that wait to be read from disk. When it
    /// asks for more, we ignore that.
    pub max_upload_requests: NonZeroUsize,
    /// The most blocks that are read from disk before their turn to be sent
    pub reads_ahead: NonZeroUsize,
    /// The most bytes that one read takes from the connection, unless a message is
    /// longer. Every session allocates this much when it starts, so `usize::MAX`
    /// doesn't work.
    pub read_buffer_size: usize,
    /// The most bytes from the swarm that may wait to be sent to the peer, besides a
    /// `Have` for every piece. With more, the session ends. `usize::MAX` means no limit.
    ///
    /// A peer that reads never gets near the default, unless
    /// [`requests_per_peer`](crate::SwarmConfig::requests_per_peer) is in the tens of
    /// thousands.
    pub max_unsent_bytes: usize,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            // Twice the time after which peers usually send a keep-alive
            idle_timeout: Duration::from_secs(4 * 60),
            keep_alive_interval: Duration::from_secs(2 * 60),
            // As many as clients usually ask one peer for at a time
            max_upload_requests: const { NonZeroUsize::new(250).unwrap() },
            // Enough to keep the connection busy while the next block is read
            reads_ahead: const { NonZeroUsize::new(4).unwrap() },
            // Several blocks, so that one read takes many at once, rather than a block
            // in several reads
            read_buffer_size: 256 * 1024,
            max_unsent_bytes: 1024 * 1024,
        }
    }
}
