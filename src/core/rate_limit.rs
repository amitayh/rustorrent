use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::{Instant, sleep};

use super::TransferRate;

/// What a level lets go in this time can be saved up, and go at once
const BURST: Duration = Duration::from_secs(1);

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
    /// The rates for the children, their children and so on
    narrower: Vec<Option<TransferRate>>,
}

impl RateLimit {
    /// The limit of the widest level. The `rates` go from there to the narrowest level,
    /// and `None` means no limit at that level.
    pub fn new(rates: Vec<Option<TransferRate>>) -> Self {
        let no_limit = Self {
            levels: Vec::new(),
            narrower: rates,
        };
        no_limit.child()
    }

    /// The limit of one more part of what this one limits, such as a peer. It has its own
    /// share at the next level, if there is one.
    pub fn child(&self) -> Self {
        let mut rates = self.narrower.iter().copied();
        let own = rates
            .next()
            .flatten()
            .map(|rate| Arc::new(Level::new(rate)));
        Self {
            levels: self.levels.iter().cloned().chain(own).collect(),
            narrower: rates.collect(),
        }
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

    fn rate(bytes_per_second: u64) -> Option<TransferRate> {
        Some(TransferRate::from_bytes_per_second(bytes_per_second))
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
    /// we ask and if we wait. `limit` makes a new limit for each.
    async fn assert_times(limit: impl Fn() -> RateLimit, bytes: usize, expected: &[f64]) {
        let asked = ask(&limit(), bytes, expected.len());
        assert_on_time(&asked, expected);
        let waited = wait(&limit(), bytes, expected.len()).await;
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
                Some(TransferRate::new(3, Duration::from_secs(2))),
                30,
                &[0.0, 19.0, 39.0, 59.0],
            ),
            // Far off if the rate is rounded to tens
            (rate(19), 190, &[0.0, 9.0, 19.0, 29.0]),
        ] {
            assert_times(|| RateLimit::new(vec![rate]), bytes, expected).await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_pause_saves_up_one_second_at_most() {
        let before = Instant::now();
        sleep(HOUR).await;
        let limit = || {
            let limit = RateLimit::new(vec![rate(1000)]);
            limit.take(before, 5000);
            limit
        };
        assert_times(limit, 500, &[0.0, 0.0, 0.0, 0.5, 1.0]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_given_back_can_go_again_at_once() {
        let limit = || {
            let limit = RateLimit::new(vec![rate(100), rate(100)]).child();
            limit.take(Instant::now(), 1000);
            limit.give_back(950);
            limit
        };
        assert_times(limit, 100, &[0.0, 0.5, 1.5, 2.5]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn what_is_given_back_late_makes_room_for_one_second_at_most() {
        let before = Instant::now();
        sleep(HOUR).await;
        let limit = || {
            let limit = RateLimit::new(vec![rate(1000)]);
            limit.take(before, 5000);
            limit.give_back(5000);
            limit
        };
        assert_times(limit, 500, &[0.0, 0.0, 0.0, 0.5, 1.0]).await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_slowest_level_decides() {
        let (slow, fast) = (rate(100), rate(1000));
        for rates in [
            [slow, fast, fast],
            [fast, slow, fast],
            [fast, fast, slow],
            [slow, None, None],
            [None, slow, None],
            [None, None, slow],
        ] {
            let limit = || RateLimit::new(rates.to_vec()).child().child();
            assert_times(limit, 100, &[0.0, 0.0, 1.0, 2.0, 3.0]).await;
        }
    }

    #[test]
    fn children_share_only_the_wider_level() {
        let now = Instant::now();
        let total = RateLimit::new(vec![rate(200), rate(100)]);
        let (one, other) = (total.child(), total.child());
        one.take(now, 100);
        assert!(!one.has_room(now));
        assert!(other.has_room(now), "they share the narrower level");
        other.take(now, 100);
        assert!(!total.has_room(now), "they don't share the wider level");
    }

    #[test]
    fn a_clone_shares_every_level() {
        let now = Instant::now();
        for rates in [[rate(100), None], [None, rate(100)]] {
            let limit = RateLimit::new(rates.to_vec()).child();
            limit.clone().take(now, 100);
            assert!(!limit.has_room(now), "at {rates:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_child_below_the_last_rate_has_only_the_wider_limits() {
        let limit = || RateLimit::new(vec![rate(100)]).child().child();
        assert_times(limit, 100, &[0.0, 0.0, 1.0, 2.0, 3.0]).await;

        let now = Instant::now();
        let total = RateLimit::new(vec![rate(100)]);
        total.child().take(now, 100);
        assert!(!total.has_room(now), "it doesn't count for the wider level");
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_that_is_dropped_takes_nothing() {
        let total = RateLimit::new(vec![rate(100), rate(100)]);
        let peer = total.child();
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
        let total = RateLimit::new(vec![rate(100), None, rate(1)]);
        let fast = total.child();
        let slow = total.child().child();
        slow.take(Instant::now(), 100);
        tokio::select! {
            biased;
            () = slow.wait_for(100) => panic!("its own level lets it go too early"),
            times = wait(&fast, 100, 5) => assert_on_time(&times, &[0.0, 1.0, 2.0, 3.0, 4.0]),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn children_take_turns_in_the_order_in_which_they_came() {
        let total = RateLimit::new(vec![rate(100), rate(1000)]);
        total.take(Instant::now(), 100);
        let mut waiting = JoinSet::new();
        for name in ["first", "second", "third"] {
            let child = total.child();
            for _ in 0..2 {
                let limit = child.clone();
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
            Some(TransferRate::new(u64::MAX, Duration::from_nanos(1))),
            None,
        ] {
            let limit = || RateLimit::new(vec![rate, rate]).child();
            assert_times(limit, 1 << 40, &[0.0; 5]).await;
        }
    }
}
