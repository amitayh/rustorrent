use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{Instant, sleep};

use super::TransferRate;

/// What a level lets go in this time can be saved up, and go at once
const BURST: Duration = Duration::from_secs(1);

/// The highest rate at which bytes may go.
#[derive(Debug, Clone, Copy, Default)]
pub enum MaxRate {
    #[default]
    Unlimited,
    AtMost(TransferRate),
}

/// The highest rates in one direction: down or up.
#[derive(Debug, Clone, Copy, Default)]
pub struct Rates {
    /// For all peers together
    pub total: MaxRate,
    /// For each peer by itself
    pub per_peer: MaxRate,
}

/// Lets bytes go at some rate, on average. At the start and after a pause, a second's
/// worth can go at once, and up to a block more.
///
/// There can be limits at several levels, such as one for all peers together and one for
/// each peer. Bytes go only when every level has room, and count for all of them.
///
/// Don't [`take`](Self::take) while somebody waits for any of the same levels: they may
/// not notice.
///
/// A clone is the same limit, and shares what is left.
#[derive(Clone)]
pub struct RateLimit {
    /// From the widest to the narrowest, without those that have no limit
    levels: Vec<Arc<Level>>,
}

impl RateLimit {
    /// The limit of the widest level.
    pub fn new(rate: MaxRate) -> Self {
        let no_limit = Self { levels: Vec::new() };
        no_limit.sublimit(rate)
    }

    /// The limit of one more part of what this one limits, such as a peer. It doesn't
    /// share its `rate` with the other sublimits.
    pub fn sublimit(&self, rate: MaxRate) -> Self {
        let mut limit = self.clone();
        if let MaxRate::AtMost(rate) = rate {
            limit.levels.push(Arc::new(Level::new(rate)));
        }
        limit
    }

    /// Is anything left? Then a block may go, even if it is larger than that. The next one
    /// has to wait for longer in return.
    pub fn has_room(&self, now: Instant) -> bool {
        self.levels
            .iter()
            .all(|level| level.time_until_room(now).is_none())
    }

    pub fn take(&self, now: Instant, bytes: usize) {
        for level in &self.levels {
            level.take(now, bytes);
        }
    }

    /// Undoes a [`Self::take`] of as many bytes.
    pub fn give_back(&self, bytes: usize) {
        for level in &self.levels {
            level.give_back(bytes);
        }
    }

    /// Waits until there is room, and takes `bytes`. Among those who wait for the same
    /// level, whoever came first goes first. Dropping this before it returns takes nothing.
    pub async fn wait_for(&self, bytes: usize) {
        // Nobody else gets a turn until the bytes are taken. The widest level comes last,
        // so that whoever waits for a narrower one doesn't hold up the others.
        let mut turns = Vec::new();
        for level in self.levels.iter().rev() {
            turns.push(level.turn.lock().await);
            while let Some(time) = level.time_until_room(Instant::now()) {
                sleep(time).await;
            }
        }
        self.take(Instant::now(), bytes);
    }
}

struct Level {
    rate: TransferRate,
    /// When a whole [`BURST`] is saved up again, if nothing more is taken. Bytes that are
    /// taken put this off by the time they need at `rate`, so nothing has to be added as
    /// time passes. `None` if nothing was taken yet.
    full_at: Mutex<Option<Instant>>,
    /// Held by the one that goes next. The others get it in the order in which they came.
    turn: tokio::sync::Mutex<()>,
}

impl Level {
    fn new(rate: TransferRate) -> Self {
        Self {
            rate,
            full_at: Mutex::new(None),
            turn: tokio::sync::Mutex::new(()),
        }
    }

    /// `None` if there is room now
    fn time_until_room(&self, now: Instant) -> Option<Duration> {
        let full_at = *self.full_at.lock().expect("no holder panics");
        let time = full_at?.duration_since(now).checked_sub(BURST)?;
        // There is room only after this time, and not yet at the end of it
        Some(time + Duration::from_nanos(1))
    }

    fn take(&self, now: Instant, bytes: usize) {
        let time = self.time(bytes);
        let mut full_at = self.full_at.lock().expect("no holder panics");
        *full_at = Some(full_at.map_or(now, |full_at| full_at.max(now)) + time);
    }

    fn give_back(&self, bytes: usize) {
        let time = self.time(bytes);
        let mut full_at = self.full_at.lock().expect("no holder panics");
        *full_at = full_at.map(|full_at| full_at - time);
    }

    /// The time that `bytes` need at `rate`
    fn time(&self, bytes: usize) -> Duration {
        Duration::from_secs_f64(bytes as f64 / self.rate.bytes_per_second())
    }
}

#[cfg(test)]
mod tests {
    use tokio::task::JoinSet;
    use tokio::time::timeout;

    use super::*;

    const MILLISECOND: Duration = Duration::from_millis(1);
    const HOUR: Duration = Duration::from_hours(1);

    fn rate(bytes_per_second: u64) -> MaxRate {
        MaxRate::AtMost(TransferRate::from_bytes_per_second(bytes_per_second))
    }

    /// When each of `blocks` goes if we ask every millisecond, in seconds from now
    fn ask(limit: &RateLimit, bytes: usize, blocks: usize) -> Vec<f64> {
        let started = Instant::now();
        let mut now = started;
        let mut times = Vec::new();
        for _ in 0..blocks {
            while !limit.has_room(now) {
                now += MILLISECOND;
            }
            limit.take(now, bytes);
            times.push((now - started).as_secs_f64());
        }
        times
    }

    /// When each of `blocks` goes if we wait for it, in seconds from now
    async fn wait(limit: &RateLimit, bytes: usize, blocks: usize) -> Vec<f64> {
        let started = Instant::now();
        let mut times = Vec::new();
        for _ in 0..blocks {
            limit.wait_for(bytes).await;
            times.push(started.elapsed().as_secs_f64());
        }
        times
    }

    /// Blocks of so many `bytes` go at the `expected` times, in seconds from now, both if
    /// we ask and if we wait. `limits` are two that are alike and new, one to ask and one
    /// to wait for. A clone won't do, because it shares its levels.
    async fn assert_times(limits: [RateLimit; 2], bytes: usize, expected: &[f64]) {
        let [to_ask, to_wait_for] = limits;
        let asked = ask(&to_ask, bytes, expected.len());
        assert_on_time(&asked, expected);
        let waited = wait(&to_wait_for, bytes, expected.len()).await;
        assert_eq!(waited, asked);
    }

    /// The paused clock goes in steps of a millisecond, so that much later is fine
    fn assert_on_time(times: &[f64], expected: &[f64]) {
        let on_time = |(time, expected): (&f64, &f64)| (0.0..0.0011).contains(&(time - expected));
        assert!(
            times.len() == expected.len() && times.iter().zip(expected).all(on_time),
            "{times:?} instead of {expected:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_block_goes_as_soon_as_there_is_any_room() {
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
                MaxRate::AtMost(TransferRate::new(3, Duration::from_secs(2))),
                30,
                &[0.0, 19.0, 39.0, 59.0],
            ),
            // Far off if the rate is rounded to tens
            (rate(19), 190, &[0.0, 9.0, 19.0, 29.0]),
        ] {
            let limits = [RateLimit::new(rate), RateLimit::new(rate)];
            assert_times(limits, bytes, expected).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_saves_up_one_second_at_most() {
        let before = Instant::now();
        sleep(HOUR).await;
        let limit = || {
            let limit = RateLimit::new(rate(1000));
            limit.take(before, 5000);
            limit
        };
        assert_times([limit(), limit()], 500, &[0.0, 0.0, 0.0, 0.5, 1.0]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_given_back_can_go_again_at_once() {
        let limit = || {
            let limit = RateLimit::new(rate(100)).sublimit(rate(100));
            limit.take(Instant::now(), 1000);
            limit.give_back(950);
            limit
        };
        assert_times([limit(), limit()], 100, &[0.0, 0.5, 1.5, 2.5]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_given_back_late_makes_room_for_one_second_at_most() {
        let before = Instant::now();
        sleep(HOUR).await;
        let limit = || {
            let limit = RateLimit::new(rate(1000));
            limit.take(before, 5000);
            limit.give_back(5000);
            limit
        };
        assert_times([limit(), limit()], 500, &[0.0, 0.0, 0.0, 0.5, 1.0]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_slowest_level_decides() {
        let (slow, fast) = (rate(100), rate(1000));
        for [widest, middle, narrowest] in [
            [slow, fast, fast],
            [fast, slow, fast],
            [fast, fast, slow],
            [slow, MaxRate::Unlimited, MaxRate::Unlimited],
            [MaxRate::Unlimited, slow, MaxRate::Unlimited],
            [MaxRate::Unlimited, MaxRate::Unlimited, slow],
        ] {
            let limit = || RateLimit::new(widest).sublimit(middle).sublimit(narrowest);
            assert_times([limit(), limit()], 100, &[0.0, 0.0, 1.0, 2.0, 3.0]).await;
        }
    }

    #[test]
    fn sublimits_share_only_the_wider_level() {
        let now = Instant::now();
        let total = RateLimit::new(rate(200));
        let (one, other) = (total.sublimit(rate(100)), total.sublimit(rate(100)));
        one.take(now, 100);
        assert!(!one.has_room(now));
        assert!(other.has_room(now), "they share the narrower level");
        other.take(now, 100);
        assert!(!total.has_room(now), "they don't share the wider level");
    }

    #[test]
    fn a_clone_shares_every_level() {
        let now = Instant::now();
        for (total, own) in [
            (rate(100), MaxRate::Unlimited),
            (MaxRate::Unlimited, rate(100)),
        ] {
            let limit = RateLimit::new(total).sublimit(own);
            limit.clone().take(now, 100);
            assert!(!limit.has_room(now), "at {total:?} and {own:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unlimited_sublimit_has_only_the_wider_limits() {
        let limit = || {
            RateLimit::new(rate(100))
                .sublimit(MaxRate::Unlimited)
                .sublimit(MaxRate::Unlimited)
        };
        assert_times([limit(), limit()], 100, &[0.0, 0.0, 1.0, 2.0, 3.0]).await;

        let now = Instant::now();
        let total = RateLimit::new(rate(100));
        total.sublimit(MaxRate::Unlimited).take(now, 100);
        assert!(!total.has_room(now), "it doesn't count for the wider level");
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_that_is_dropped_takes_nothing() {
        let total = RateLimit::new(rate(100));
        let peer = total.sublimit(rate(100));
        // With only the total used up, the wait is already past the peer's own level
        for used_up in [&total, &peer] {
            sleep(HOUR).await;
            used_up.take(Instant::now(), 1000);
            let dropped = timeout(Duration::from_secs(3), peer.wait_for(5000));
            dropped.await.unwrap_err();
            assert_on_time(&wait(&peer, 100, 3).await, &[6.0, 7.0, 8.0]);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_for_its_own_level_holds_up_nobody_else() {
        let total = RateLimit::new(rate(100));
        let fast = total.sublimit(MaxRate::Unlimited);
        let slow = total.sublimit(rate(1));
        slow.take(Instant::now(), 100);
        tokio::select! {
            biased;
            () = slow.wait_for(100) => panic!("its own level lets it go too early"),
            times = wait(&fast, 100, 5) => assert_on_time(&times, &[0.0, 1.0, 2.0, 3.0, 4.0]),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn sublimits_take_turns_in_the_order_in_which_they_came() {
        let total = RateLimit::new(rate(100));
        total.take(Instant::now(), 100);
        let mut waiting = JoinSet::new();
        for name in ["first", "second", "third"] {
            let sublimit = total.sublimit(rate(1000));
            for _ in 0..2 {
                let limit = sublimit.clone();
                waiting.spawn(async move {
                    limit.wait_for(100).await;
                    name
                });
            }
        }
        let order = waiting.join_all().await;
        assert_eq!(
            order,
            ["first", "second", "third", "first", "second", "third"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_highest_rates_never_wait() {
        for rate in [
            rate(u64::MAX),
            MaxRate::AtMost(TransferRate::new(u64::MAX, Duration::from_nanos(1))),
            MaxRate::Unlimited,
        ] {
            let limit = || RateLimit::new(rate).sublimit(rate);
            assert_times([limit(), limit()], 1 << 40, &[0.0; 5]).await;
        }
    }
}
