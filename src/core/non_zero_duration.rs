use std::time::Duration;

/// A [`Duration`] that is not 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NonZeroDuration(Duration);

impl NonZeroDuration {
    /// As good as never
    pub const MAX: Self = Self(Duration::MAX);

    /// `None` if `duration` is 0.
    pub const fn new(duration: Duration) -> Option<Self> {
        if duration.is_zero() {
            None
        } else {
            Some(Self(duration))
        }
    }

    pub const fn get(self) -> Duration {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_is_refused() {
        assert_eq!(NonZeroDuration::new(Duration::ZERO), None);
    }

    #[test]
    fn any_other_duration_stays_as_it_is() {
        for duration in [
            Duration::from_nanos(1),
            Duration::from_secs(1),
            Duration::MAX,
        ] {
            let wait = NonZeroDuration::new(duration).unwrap();
            assert_eq!(wait.get(), duration);
        }
        assert_eq!(NonZeroDuration::MAX.get(), Duration::MAX);
    }
}
