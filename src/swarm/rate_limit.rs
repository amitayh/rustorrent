use std::time::Duration;

use tokio::time::Instant;

use crate::core::MaxRate;

/// What may go in this time can be saved up, and go at once
const BURST: Duration = Duration::from_secs(1);

/// Lets bytes go at some rate, on average. At the start and after a pause, a second's
/// worth can go at once, and up to a block more.
pub struct RateLimit {
    rate: MaxRate,
    /// When a whole [`BURST`] is saved up again, if nothing more is taken. Bytes that are
    /// taken put this off by the time they need at `rate`, so nothing has to be added as
    /// time passes. `None` if nothing was taken yet.
    full_at: Option<Instant>,
}

impl RateLimit {
    pub fn new(rate: MaxRate) -> Self {
        Self {
            rate,
            full_at: None,
        }
    }

    /// When there is room again. `None` if there is room now: anything is left, so a block
    /// may go, even if it is larger than that. The next one has to wait for longer in return.
    fn room_at(&self, now: Instant) -> Option<Instant> {
        let time = self.full_at?.duration_since(now).checked_sub(BURST)?;
        // There is room only after this time, and not yet at the end of it
        Some(now + time + Duration::from_nanos(1))
    }

    fn take(&mut self, now: Instant, bytes: usize) {
        if let Some(time) = self.time(bytes) {
            let full_at = self.full_at.map_or(now, |full_at| full_at.max(now));
            self.full_at = Some(full_at + time);
        }
    }

    /// Undoes a [`Self::take`] of as many bytes.
    fn give_back(&mut self, bytes: usize) {
        if let Some(time) = self.time(bytes) {
            self.full_at = self.full_at.map(|full_at| full_at - time);
        }
    }

    /// The time that `bytes` need at the rate. `None` without a limit.
    fn time(&self, bytes: usize) -> Option<Duration> {
        match self.rate {
            MaxRate::Unlimited => None,
            MaxRate::AtMost(cap) => Some(Duration::from_secs_f64(
                bytes as f64 / cap.rate().bytes_per_second(),
            )),
        }
    }
}

// A block goes when two limits have room, and counts for both: the `total` of all peers
// together, and the one of its `peer`. So nothing outside uses one of them alone.

/// When both limits have room again. `None` if they do now.
pub fn room_at(total: &RateLimit, peer: &RateLimit, now: Instant) -> Option<Instant> {
    total.room_at(now).max(peer.room_at(now))
}

pub fn take(total: &mut RateLimit, peer: &mut RateLimit, now: Instant, bytes: usize) {
    total.take(now, bytes);
    peer.take(now, bytes);
}

/// Undoes a [`take`] of as many bytes.
pub fn give_back(total: &mut RateLimit, peer: &mut RateLimit, bytes: usize) {
    total.give_back(bytes);
    peer.give_back(bytes);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::TransferRate;
    use crate::fixtures::at_most;

    const MILLISECOND: Duration = Duration::from_millis(1);
    const HOUR: Duration = Duration::from_hours(1);

    fn rate(bytes_per_second: u64) -> MaxRate {
        at_most(TransferRate::from_bytes_per_second(bytes_per_second))
    }

    /// Fails unless blocks of so many `bytes` go at the `expected` times, in seconds from
    /// `started`, if we ask every millisecond.
    fn assert_times(mut limit: RateLimit, started: Instant, bytes: usize, expected: &[f64]) {
        let mut now = started;
        let mut times = Vec::new();
        for _ in expected {
            while limit.room_at(now).is_some() {
                now += MILLISECOND;
            }
            limit.take(now, bytes);
            times.push((now - started).as_secs_f64());
        }
        // A step of a millisecond later is fine
        let on_time = |(time, expected): (&f64, &f64)| (0.0..0.0011).contains(&(time - expected));
        assert!(
            times.iter().zip(expected).all(on_time),
            "{times:?} instead of {expected:?}"
        );
    }

    #[test]
    fn a_block_goes_as_soon_as_there_is_any_room() {
        for (rate, bytes, expected) in [
            (rate(16_384), 16_384, &[0.0, 0.0, 1.0, 2.0, 3.0][..]),
            (
                rate(1000),
                100,
                &[
                    0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.1, 0.2,
                ],
            ),
            // A block takes longer than a second
            (rate(5000), 16_000, &[0.0, 2.2, 5.4, 8.6]),
            (rate(1), 1, &[0.0, 0.0, 1.0, 2.0, 3.0]),
            (rate(1), 4, &[0.0, 3.0, 7.0, 11.0]),
            // Not a whole number of bytes per second
            (
                at_most(TransferRate::new(3, Duration::from_secs(2))),
                30,
                &[0.0, 19.0, 39.0, 59.0],
            ),
            // Far off if the rate is rounded to tens
            (rate(19), 190, &[0.0, 9.0, 19.0, 29.0]),
        ] {
            assert_times(RateLimit::new(rate), Instant::now(), bytes, expected);
        }
    }

    #[test]
    fn there_is_room_at_the_time_it_says_and_not_before() {
        let now = Instant::now();
        let mut limit = RateLimit::new(rate(1000));
        assert_eq!(limit.room_at(now), None);
        limit.take(now, 1500);
        let at = limit.room_at(now).expect("there is no room");
        assert!(at > now);
        assert_eq!(limit.room_at(at), None);
        assert_eq!(limit.room_at(at - Duration::from_nanos(1)), Some(at));
    }

    #[test]
    fn a_pause_saves_up_one_second_at_most() {
        let before = Instant::now();
        let mut limit = RateLimit::new(rate(1000));
        limit.take(before, 5000);
        assert_times(limit, before + HOUR, 500, &[0.0, 0.0, 0.0, 0.5, 1.0]);
    }

    #[test]
    fn what_is_given_back_can_go_again_at_once() {
        let now = Instant::now();
        let mut limit = RateLimit::new(rate(100));
        limit.take(now, 1000);
        limit.give_back(950);
        assert_times(limit, now, 100, &[0.0, 0.5, 1.5, 2.5]);
    }

    #[test]
    fn what_is_given_back_late_makes_room_for_one_second_at_most() {
        let before = Instant::now();
        let mut limit = RateLimit::new(rate(1000));
        limit.take(before, 5000);
        limit.give_back(5000);
        assert_times(limit, before + HOUR, 500, &[0.0, 0.0, 0.0, 0.5, 1.0]);
    }

    #[test]
    fn the_highest_rates_never_wait() {
        for rate in [
            rate(u64::MAX),
            at_most(TransferRate::new(u64::MAX, Duration::from_nanos(1))),
            MaxRate::Unlimited,
        ] {
            assert_times(RateLimit::new(rate), Instant::now(), 1 << 40, &[0.0; 5]);
        }
    }

    #[test]
    fn there_is_room_when_both_levels_have_some() {
        let now = Instant::now();
        let used_up = |bytes| {
            let mut limit = RateLimit::new(rate(1000));
            limit.take(now, bytes);
            limit
        };
        let (sooner, later) = (used_up(2000), used_up(3000));
        let at = later.room_at(now);
        assert!(sooner.room_at(now).is_some() && sooner.room_at(now) < at);
        assert_eq!(room_at(&sooner, &later, now), at);
        assert_eq!(room_at(&later, &sooner, now), at);

        let empty = RateLimit::new(rate(1000));
        assert_eq!(room_at(&empty, &later, now), at);
        assert_eq!(room_at(&later, &empty, now), at);
        assert_eq!(room_at(&empty, &empty, now), None);
    }

    #[test]
    fn bytes_count_for_both_levels() {
        let now = Instant::now();
        let mut total = RateLimit::new(rate(1000));
        let mut peer = RateLimit::new(rate(2000));
        take(&mut total, &mut peer, now, 5000);
        assert!(total.room_at(now).is_some(), "it doesn't count for all");
        assert!(peer.room_at(now).is_some(), "it doesn't count for the peer");
        give_back(&mut total, &mut peer, 5000);
        assert_eq!(total.room_at(now), None);
        assert_eq!(peer.room_at(now), None);
    }
}
