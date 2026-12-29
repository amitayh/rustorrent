use std::num::NonZeroUsize;
use std::time::Duration;

/// When to announce to a tracker, and how long to wait for its answer.
/// `Duration::MAX` means never, and `NonZeroUsize::MAX` means no limit.
#[derive(Debug, Clone)]
pub struct TrackerConfig {
    /// The first wait after all trackers of a tier have failed, or all trackers of a
    /// private torrent. As long as there is another one to try, there is no wait. No
    /// other wait is shorter than this, whatever the tracker asks for and the limits
    /// below say. With 0, [`Client::start`](crate::Client::start) returns an error.
    pub first_retry: Duration,
    /// The wait doubles each time that all of them fail again, up to this
    pub max_retry: Duration,
    /// The longest wait a tracker can ask for
    pub max_interval: Duration,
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
            first_retry: Duration::from_secs(15),
            max_retry: Duration::from_mins(30),
            max_interval: Duration::from_hours(3),
            request_timeout: Duration::from_secs(15),
            stop_timeout: Duration::from_secs(5),
            // BEP 15 says 15 s, which would hold up the next tracker
            first_resend: Duration::from_secs(3),
            max_answer_bytes: const { NonZeroUsize::new(1024 * 1024).unwrap() },
        }
    }
}

/// When to search the DHT again. `Duration::MAX` means never.
#[derive(Debug, Clone)]
pub struct DhtConfig {
    /// The time from one search to the next, while a peer is connected
    pub interval: Duration,
    /// The first wait while no peer is connected. Each one after it is twice as long,
    /// up to `interval`. A peer that connects starts the waits over, but not while we
    /// seed. No two searches are closer than this, whatever `interval` says. With 0,
    /// [`Client::start`](crate::Client::start) returns an error.
    pub first_retry: Duration,
}

impl Default for DhtConfig {
    fn default() -> Self {
        Self {
            interval: Duration::from_mins(15),
            first_retry: Duration::from_mins(1),
        }
    }
}
