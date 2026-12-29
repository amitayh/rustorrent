use std::num::NonZeroUsize;
use std::time::Duration;

/// When to announce to the tracker, and how long to wait for its answer.
/// `Duration::MAX` means never, and `NonZeroUsize::MAX` means no limit.
#[derive(Debug, Clone)]
pub struct TrackerConfig {
    /// The wait after the first failed announce. No other wait is shorter, whatever the
    /// tracker asks for and the limits below say. With 0,
    /// [`Client::start`](crate::Client::start) returns an error.
    pub first_retry: Duration,
    /// The delay between failed announces doubles up to this
    pub max_retry: Duration,
    /// The longest wait the tracker can ask for
    pub max_interval: Duration,
    /// The time allowed for each announce but the last
    pub request_timeout: Duration,
    /// The time allowed for "stopped", which holds up shutdown
    pub stop_timeout: Duration,
    /// The longest answer we read from a tracker
    pub max_answer_bytes: NonZeroUsize,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            first_retry: Duration::from_secs(15),
            max_retry: Duration::from_secs(30 * 60),
            max_interval: Duration::from_secs(3 * 60 * 60),
            request_timeout: Duration::from_secs(15),
            stop_timeout: Duration::from_secs(5),
            max_answer_bytes: const { NonZeroUsize::new(1024 * 1024).unwrap() },
        }
    }
}
