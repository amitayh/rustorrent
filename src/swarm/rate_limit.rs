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

/// The limit for all peers together. Each peer has a [`RateLimit`] of its own too: a block
/// goes when both have room, and counts for both.
pub struct SharedLimit {
    total: RateLimit,
    /// When something that was held back may go. `None` if nothing was.
    room_at: Option<Instant>,
}

impl SharedLimit {
    pub fn new(rate: MaxRate) -> Self {
        Self {
            total: RateLimit::new(rate),
            room_at: None,
        }
    }

    /// Whether a block may go now, by this limit and the one of its `peer`. If not,
    /// [`Self::room_at`] says when to ask again.
    pub fn has_room(&mut self, peer: &RateLimit, now: Instant) -> bool {
        let Some(time) = self.total.room_at(now).max(peer.room_at(now)) else {
            return true;
        };
        self.room_at = Some(self.room_at.map_or(time, |room_at| room_at.min(time)));
        false
    }

    pub fn take(&mut self, peer: &mut RateLimit, now: Instant, bytes: usize) {
        self.total.take(now, bytes);
        peer.take(now, bytes);
    }

    /// Undoes a [`Self::take`] of as many bytes. What is held back may go now.
    pub fn give_back(&mut self, peer: &mut RateLimit, now: Instant, bytes: usize) {
        self.total.give_back(bytes);
        peer.give_back(bytes);
        self.room_at = self.room_at.map(|_| now);
    }

    /// The first time at which something that was held back may go
    pub fn room_at(&self) -> Option<Instant> {
        self.room_at
    }

    /// Whether that time has come. If so, nothing counts as held back any more, until
    /// [`Self::has_room`] says no again.
    pub fn has_reopened(&mut self, now: Instant) -> bool {
        let has_reopened = self.room_at.is_some_and(|time| time <= now);
        if has_reopened {
            self.room_at = None;
        }
        has_reopened
    }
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

    /// A limit for all peers, of which so many bytes are taken
    fn shared(now: Instant, bytes: usize) -> SharedLimit {
        let mut limit = SharedLimit::new(rate(1000));
        limit.take(&mut RateLimit::new(rate(1000)), now, bytes);
        limit
    }

    /// The limit of a peer that took so many bytes
    fn used_up(now: Instant, bytes: usize) -> RateLimit {
        let mut limit = RateLimit::new(rate(1000));
        limit.take(now, bytes);
        limit
    }

    #[test]
    fn there_is_room_when_both_levels_have_some() {
        let now = Instant::now();
        let (sooner, later) = (used_up(now, 2000), used_up(now, 3000));
        let at = later.room_at(now);
        assert!(sooner.room_at(now).is_some() && sooner.room_at(now) < at);

        for (total, peer, expected) in [
            (2000, 3000, at),
            (3000, 2000, at),
            (0, 3000, at),
            (3000, 0, at),
            (0, 0, None),
        ] {
            let mut limit = shared(now, total);
            let has_room = limit.has_room(&used_up(now, peer), now);
            assert_eq!(has_room, expected.is_none(), "{total} and {peer}");
            assert_eq!(limit.room_at(), expected, "{total} and {peer}");
        }
    }

    #[test]
    fn bytes_count_for_both_levels() {
        let now = Instant::now();
        let mut limit = SharedLimit::new(rate(1000));
        let mut peer = RateLimit::new(rate(2000));
        let unlimited = RateLimit::new(MaxRate::Unlimited);
        limit.take(&mut peer, now, 5000);
        assert!(!limit.has_room(&unlimited, now), "it doesn't count for all");
        assert!(peer.room_at(now).is_some(), "it doesn't count for the peer");
        limit.give_back(&mut peer, now, 5000);
        assert!(limit.has_room(&unlimited, now));
        assert_eq!(peer.room_at(now), None);
    }

    #[test]
    fn remembers_the_first_time_at_which_something_may_go() {
        let now = Instant::now();
        let mut limit = SharedLimit::new(MaxRate::Unlimited);
        let (later, sooner) = (used_up(now, 3000), used_up(now, 2000));
        assert!(!limit.has_room(&later, now));
        assert!(!limit.has_room(&sooner, now));
        assert_eq!(limit.room_at(), sooner.room_at(now));

        // The same in the other order
        let mut limit = SharedLimit::new(MaxRate::Unlimited);
        assert!(!limit.has_room(&sooner, now));
        assert!(!limit.has_room(&later, now));
        assert_eq!(limit.room_at(), sooner.room_at(now));
    }

    #[test]
    fn it_reopens_once() {
        let now = Instant::now();
        let mut limit = shared(now, 1500);
        assert!(!limit.has_room(&RateLimit::new(MaxRate::Unlimited), now));
        let at = limit.room_at().expect("nothing is held back");
        assert!(!limit.has_reopened(at - Duration::from_nanos(1)));
        assert_eq!(limit.room_at(), Some(at));
        assert!(limit.has_reopened(at));
        assert_eq!(limit.room_at(), None);
        assert!(!limit.has_reopened(at));
    }

    #[test]
    fn what_is_given_back_lets_others_go_now() {
        let now = Instant::now();
        let mut peer = RateLimit::new(MaxRate::Unlimited);
        let mut limit = SharedLimit::new(rate(1000));
        limit.take(&mut peer, now, 5000);
        assert!(!limit.has_room(&peer, now));
        limit.give_back(&mut peer, now, 5000);
        assert_eq!(limit.room_at(), Some(now));

        // The same without anything that was held back
        let mut limit = SharedLimit::new(rate(1000));
        limit.take(&mut peer, now, 5000);
        limit.give_back(&mut peer, now, 5000);
        assert_eq!(limit.room_at(), None);
    }
}
