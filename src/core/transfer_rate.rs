use std::{cmp::Ordering, collections::VecDeque, fmt::Display, time::Duration};

use size::Size;

/// An amount of data transferred over a span of time. Compared by speed only, so
/// twice as much in twice the time is equal.
#[derive(Debug, Clone, Copy)]
pub struct TransferRate {
    bytes: u64,
    time: Duration,
}

impl Display for TransferRate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}/s", Size::from_bytes(self.bytes_per_second()))
    }
}

impl TransferRate {
    /// A rate of zero
    pub const EMPTY: Self = Self {
        bytes: 0,
        time: Duration::ZERO,
    };

    pub fn new(bytes: u64, time: Duration) -> Self {
        Self { bytes, time }
    }

    pub fn from_bytes_per_second(bytes: u64) -> Self {
        Self::new(bytes, Duration::from_secs(1))
    }

    /// Zero when no time has elapsed.
    pub fn bytes_per_second(&self) -> f64 {
        let seconds = self.time.as_secs_f64();
        if seconds == 0.0 {
            0.0
        } else {
            self.bytes as f64 / seconds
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
        self.bytes_per_second().total_cmp(&other.bytes_per_second())
    }
}

/// A rate that is high enough for a limit: at least 1 byte per second.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateCap(TransferRate);

impl RateCap {
    /// `None` if `rate` is below 1 byte per second.
    pub fn new(rate: TransferRate) -> Option<Self> {
        (rate.bytes_per_second() >= 1.0).then_some(Self(rate))
    }

    pub fn rate(self) -> TransferRate {
        self.0
    }
}

/// The highest rate at which bytes may go.
#[derive(Debug, Clone, Copy, Default)]
pub enum MaxRate {
    #[default]
    Unlimited,
    AtMost(RateCap),
}

/// The highest rates in one direction: down or up.
#[derive(Debug, Clone, Copy, Default)]
pub struct Rates {
    /// For all peers together
    pub total: MaxRate,
    /// For each peer by itself
    pub per_peer: MaxRate,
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
        self.bytes += sample.bytes;
        self.elapsed += sample.time;
        self.samples.push_back(sample);
        // Drop the oldest samples while the rest still cover the whole window
        while let Some(oldest) = self.samples.front() {
            if self.elapsed - oldest.time < self.window {
                break;
            }
            self.bytes -= oldest.bytes;
            self.elapsed -= oldest.time;
            self.samples.pop_front();
        }
    }

    pub fn rate(&self) -> TransferRate {
        TransferRate::new(self.bytes, self.elapsed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn ordering() {
        let rate_10 = TransferRate::from_bytes_per_second(10);
        let rate_20 = TransferRate::from_bytes_per_second(20);
        let rate_30 = TransferRate::from_bytes_per_second(30);
        let mut rates = vec![&rate_10, &rate_30, &rate_20];
        rates.sort();

        assert_eq!(rates, vec![&rate_10, &rate_20, &rate_30]);
    }

    #[test]
    fn rates_are_equal_when_neither_is_faster() {
        assert_eq!(TransferRate::EMPTY, TransferRate::from_bytes_per_second(0));
        assert_eq!(
            TransferRate::from_bytes_per_second(10),
            TransferRate::new(30, 3 * SEC)
        );
        assert_ne!(
            TransferRate::from_bytes_per_second(10),
            TransferRate::from_bytes_per_second(20)
        );
        assert_ne!(TransferRate::new(10, SEC), TransferRate::new(10, 2 * SEC));
    }

    #[test]
    fn empty_rate_is_zero() {
        assert_eq!(TransferRate::EMPTY.bytes_per_second(), 0.0);
        assert_eq!(RollingRate::new(5 * SEC).rate().bytes_per_second(), 0.0);
    }

    #[test]
    fn steady_rate() {
        let mut rate = RollingRate::new(5 * SEC);
        for _ in 0..10 {
            rate.record(TransferRate::from_bytes_per_second(10));
        }

        assert_eq!(rate.rate().bytes_per_second(), 10.0);
    }

    #[test]
    fn old_samples_leave_the_window() {
        let mut rate = RollingRate::new(3 * SEC);
        for _ in 0..100 {
            rate.record(TransferRate::from_bytes_per_second(100));
        }
        for _ in 0..3 {
            rate.record(TransferRate::from_bytes_per_second(10));
        }

        assert_eq!(rate.rate().bytes_per_second(), 10.0);
    }

    #[test]
    fn drops_to_zero_when_idle() {
        let mut rate = RollingRate::new(3 * SEC);
        rate.record(TransferRate::from_bytes_per_second(100));
        for _ in 0..3 {
            rate.record(TransferRate::new(0, SEC));
        }

        assert_eq!(rate.rate().bytes_per_second(), 0.0);
    }

    #[test]
    fn a_cap_is_at_least_1_byte_per_second() {
        for rate in [TransferRate::EMPTY, TransferRate::new(1, 2 * SEC)] {
            assert_eq!(RateCap::new(rate), None);
        }
        for rate in [
            TransferRate::from_bytes_per_second(1),
            TransferRate::new(u64::MAX, Duration::from_nanos(1)),
        ] {
            let cap = RateCap::new(rate).unwrap();
            assert_eq!(cap.rate(), rate);
        }
    }

    #[test]
    fn partial_window() {
        let mut rate = RollingRate::new(5 * SEC);
        rate.record(TransferRate::from_bytes_per_second(10));
        rate.record(TransferRate::from_bytes_per_second(30));

        assert_eq!(rate.rate().bytes_per_second(), 20.0);
    }
}
