use std::{cmp::Ordering, collections::VecDeque, fmt::Display, time::Duration};

use size::Size;

/// An amount of data transferred over a span of time. Compared by speed only, so
/// twice as much in twice the time is equal.
#[derive(Debug, Clone, Copy)]
pub struct TransferRate(pub Size, pub Duration);

impl Display for TransferRate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/s", Size::from_bytes(self.bps()))
    }
}

impl TransferRate {
    /// A rate of zero
    pub const EMPTY: Self = Self(Size::from_const(0), Duration::ZERO);

    #[cfg(test)]
    pub fn kbps(kbps: i32) -> Self {
        Self(Size::from_kibibytes(kbps), Duration::from_secs(1))
    }

    /// A rate of `bps` bytes per second.
    pub fn from_bps(bps: f64) -> Self {
        Self(Size::from_bytes(bps.round()), Duration::from_secs(1))
    }

    /// Bytes per second; zero when no time has elapsed.
    pub fn bps(&self) -> f64 {
        let seconds = self.1.as_secs_f64();
        if seconds == 0.0 {
            0.0
        } else {
            (self.0.bytes() as f64) / seconds
        }
    }
}

impl PartialEq for TransferRate {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for TransferRate {}

impl PartialOrd for TransferRate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for TransferRate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.bps().total_cmp(&other.bps())
    }
}

/// Transfer rate over a sliding window of consecutive samples.
///
/// Each sample is the amount transferred during one interval, and samples must
/// be recorded in order (they are back to back in time). Samples older than
/// `window` are dropped, so the rate follows recent throughput rather than the
/// lifetime average.
#[derive(Debug, Clone)]
pub struct RollingRate {
    window: Duration,
    samples: VecDeque<TransferRate>,
    bytes: u64,
    elapsed: Duration,
}

impl RollingRate {
    pub fn new(window: Duration) -> Self {
        Self {
            window,
            samples: VecDeque::new(),
            bytes: 0,
            elapsed: Duration::ZERO,
        }
    }

    pub fn record(&mut self, sample: TransferRate) {
        self.bytes += sample.0.bytes().max(0) as u64;
        self.elapsed += sample.1;
        self.samples.push_back(sample);
        // Drop the oldest samples while the rest still cover the whole window
        while let Some(oldest) = self.samples.front() {
            if self.elapsed - oldest.1 < self.window {
                break;
            }
            self.bytes -= oldest.0.bytes().max(0) as u64;
            self.elapsed -= oldest.1;
            self.samples.pop_front();
        }
    }

    pub fn rate(&self) -> TransferRate {
        TransferRate(Size::from_bytes(self.bytes), self.elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn ordering() {
        let rate_10_kbps = TransferRate::kbps(10);
        let rate_20_kbps = TransferRate::kbps(20);
        let rate_30_kbps = TransferRate::kbps(30);
        let mut rates = vec![&rate_10_kbps, &rate_30_kbps, &rate_20_kbps];
        rates.sort();

        assert_eq!(rates, vec![&rate_10_kbps, &rate_20_kbps, &rate_30_kbps]);
    }

    #[test]
    fn rates_are_equal_when_neither_is_faster() {
        assert_eq!(TransferRate::EMPTY, TransferRate::from_bps(0.0));
        assert_eq!(
            TransferRate::kbps(10),
            TransferRate(Size::from_kibibytes(30), 3 * SEC)
        );
        assert_ne!(TransferRate::kbps(10), TransferRate::kbps(20));
        assert_ne!(
            TransferRate(Size::from_kibibytes(10), SEC),
            TransferRate(Size::from_kibibytes(10), 2 * SEC)
        );
    }

    #[test]
    fn empty_rate_is_zero() {
        assert_eq!(TransferRate::EMPTY.bps(), 0.0);
        assert_eq!(RollingRate::new(5 * SEC).rate().bps(), 0.0);
    }

    #[test]
    fn steady_rate() {
        let mut rate = RollingRate::new(5 * SEC);
        for _ in 0..10 {
            rate.record(TransferRate::kbps(10));
        }

        assert_eq!(rate.rate().bps(), 10.0 * 1024.0);
    }

    #[test]
    fn old_samples_leave_the_window() {
        let mut rate = RollingRate::new(3 * SEC);
        for _ in 0..100 {
            rate.record(TransferRate::kbps(100));
        }
        for _ in 0..3 {
            rate.record(TransferRate::kbps(10));
        }

        assert_eq!(rate.rate().bps(), 10.0 * 1024.0);
    }

    #[test]
    fn drops_to_zero_when_idle() {
        let mut rate = RollingRate::new(3 * SEC);
        rate.record(TransferRate::kbps(100));
        for _ in 0..3 {
            rate.record(TransferRate(Size::from_bytes(0), SEC));
        }

        assert_eq!(rate.rate().bps(), 0.0);
    }

    #[test]
    fn partial_window() {
        let mut rate = RollingRate::new(5 * SEC);
        rate.record(TransferRate::kbps(10));
        rate.record(TransferRate::kbps(30));

        assert_eq!(rate.rate().bps(), 20.0 * 1024.0);
    }
}
