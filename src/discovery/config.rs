use std::num::NonZeroUsize;
use std::time::Duration;

use crate::core::NonZeroDuration;

/// How to talk to a tracker, and how much of its answer to read. When to announce, and how
/// long that may take, is in [`AnnounceConfig`](crate::AnnounceConfig).
/// `NonZeroDuration::MAX` means never, and `NonZeroUsize::MAX` means no limit.
#[derive(Debug, Clone)]
pub struct TrackerConfig {
    /// The first wait for an answer over UDP, before the request is sent again. Each one
    /// after it is twice as long.
    pub first_resend: NonZeroDuration,
    /// The longest answer we read from a tracker over HTTP. Over UDP none is longer than
    /// 64 KiB.
    pub max_answer_bytes: NonZeroUsize,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            // BEP 15 says 15 s, which would hold up the next tracker
            first_resend: const { NonZeroDuration::new(Duration::from_secs(3)).unwrap() },
            max_answer_bytes: const { NonZeroUsize::new(1024 * 1024).unwrap() },
        }
    }
}
