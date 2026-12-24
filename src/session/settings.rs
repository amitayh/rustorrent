use std::num::NonZeroUsize;
use std::time::Duration;

/// The limits of the connection to one peer. `Duration::MAX` means never, and
/// `NonZeroUsize::MAX` means no limit.
#[derive(Debug, Clone)]
pub struct SessionSettings {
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
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            // Twice the time after which peers usually send a keep-alive
            idle_timeout: Duration::from_secs(4 * 60),
            keep_alive_interval: Duration::from_secs(2 * 60),
            // As many as clients usually ask one peer for at a time
            max_upload_requests: const { NonZeroUsize::new(250).unwrap() },
            // Enough to keep the connection busy while the next block is read
            reads_ahead: const { NonZeroUsize::new(4).unwrap() },
        }
    }
}
