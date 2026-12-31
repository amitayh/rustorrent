use std::num::NonZeroUsize;
use std::time::Duration;

/// How long to wait for the answer of a tracker, and how much of it to read. When to
/// announce is in [`AnnounceConfig`](crate::AnnounceConfig). `Duration::MAX` means never,
/// and `NonZeroUsize::MAX` means no limit.
#[derive(Debug, Clone)]
pub struct TrackerConfig {
    /// The time allowed for each announce but the last. Over UDP, more than a minute is
    /// no use: that is how long a tracker knows our connection.
    pub request_timeout: Duration,
    /// The time allowed for "stopped", which holds up shutdown
    pub stop_timeout: Duration,
    /// The first wait for an answer over UDP, before the request is sent again. Each one
    /// after it is twice as long. With 0, [`Client::start`](crate::Client::start) returns
    /// an error.
    pub first_resend: Duration,
    /// The longest answer we read from a tracker over HTTP. Over UDP none is longer than
    /// 64 KiB.
    pub max_answer_bytes: NonZeroUsize,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            request_timeout: Duration::from_secs(15),
            stop_timeout: Duration::from_secs(5),
            // BEP 15 says 15 s, which would hold up the next tracker
            first_resend: Duration::from_secs(3),
            max_answer_bytes: const { NonZeroUsize::new(1024 * 1024).unwrap() },
        }
    }
}
