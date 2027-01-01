use std::time::Duration;

use crate::core::NonZeroDuration;

/// A wait that doubles each time, up to a maximum.
pub struct Backoff {
    first: NonZeroDuration,
    max: Duration,
    wait: Duration,
}

impl Backoff {
    /// `max` counts as at least `first`.
    pub fn new(first: NonZeroDuration, max: Duration) -> Self {
        Self {
            first,
            max: max.max(first.get()),
            wait: first.get(),
        }
    }

    pub fn wait(&self) -> Duration {
        self.wait
    }

    pub fn grow(&mut self) {
        self.wait = self.wait.saturating_mul(2).min(self.max);
    }

    pub fn start_over(&mut self) {
        self.wait = self.first.get();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixtures::non_zero_duration;

    const SECOND: Duration = Duration::from_secs(1);

    /// The wait now, and after growing each time, in seconds
    fn waits<const N: usize>(backoff: &mut Backoff) -> [u64; N] {
        std::array::from_fn(|_| {
            let wait = backoff.wait().as_secs();
            backoff.grow();
            wait
        })
    }

    #[test]
    fn doubles_up_to_the_maximum() {
        let mut backoff = Backoff::new(non_zero_duration(SECOND), 5 * SECOND);

        assert_eq!(waits(&mut backoff), [1, 2, 4, 5, 5]);
    }

    #[test]
    fn starts_over() {
        let mut backoff = Backoff::new(non_zero_duration(SECOND), 5 * SECOND);
        backoff.grow();
        backoff.grow();

        backoff.start_over();

        assert_eq!(backoff.wait(), SECOND);
    }

    #[test]
    fn the_maximum_is_never_below_the_first_wait() {
        let mut backoff = Backoff::new(non_zero_duration(5 * SECOND), Duration::ZERO);

        assert_eq!(waits(&mut backoff), [5, 5]);
    }

    #[test]
    fn a_wait_without_end_stays_one() {
        let mut backoff = Backoff::new(NonZeroDuration::MAX, Duration::MAX);

        assert_eq!(backoff.wait(), Duration::MAX);
        backoff.grow();
        assert_eq!(backoff.wait(), Duration::MAX);
    }
}
