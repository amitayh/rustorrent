use std::time::Duration;

use log::warn;
use tokio::time::Instant;

use super::backoff::Backoff;
use super::config::AnnounceConfig;
use super::event::{AnnounceEvent, TrackerId};

/// Trackers of which only one is used at a time, and when to announce to which (BEP 12).
pub struct TrackerGroup {
    /// In the order in which they are tried
    members: Vec<Member>,
    state: State,
    /// The waits after all of them have failed
    backoff: Backoff,
    first_retry: Duration,
    max_interval: Duration,
}

struct Member {
    id: TrackerId,
    /// What the next announce to it says
    event: Option<AnnounceEvent>,
}

/// An `index` is one of `members`, or 0 if there are none.
enum State {
    /// The tracker at `index` is due at once
    Due { index: usize },
    /// The first tracker is due at `until`. `None` is never.
    Waiting { until: Option<Instant> },
    /// The announce to the tracker at `index` is in progress
    Announcing { index: usize },
}

impl TrackerGroup {
    /// The first announce is due at once.
    pub fn new(trackers: Vec<TrackerId>, config: &AnnounceConfig) -> Self {
        let members = trackers.into_iter().map(|id| Member {
            id,
            event: Some(AnnounceEvent::Started),
        });
        Self {
            members: members.collect(),
            state: State::Due { index: 0 },
            backoff: Backoff::new(config.first_retry, config.max_retry),
            first_retry: config.first_retry,
            max_interval: config.max_interval,
        }
    }

    /// The announce to send now, if one is due. It is in progress until `answered` or
    /// `failed`.
    pub fn announce(&mut self, now: Instant) -> Option<(TrackerId, Option<AnnounceEvent>)> {
        let index = match self.state {
            State::Due { index } => index,
            State::Waiting { until: Some(until) } if until <= now => 0,
            State::Waiting { until: _ } | State::Announcing { index: _ } => return None,
        };
        let member = self.members.get(index)?;
        self.state = State::Announcing { index };
        Some((member.id, member.event))
    }

    pub fn is_announcing_to(&self, tracker: TrackerId) -> bool {
        match self.state {
            State::Announcing { index } => self.members[index].id == tracker,
            State::Due { index: _ } | State::Waiting { until: _ } => false,
        }
    }

    /// The tracker of the announce in progress answered, and asks us to wait for
    /// `interval`.
    pub fn answered(&mut self, now: Instant, interval: Duration) {
        let State::Announcing { index } = self.state else {
            return;
        };
        self.members[index].event = None;
        self.members[..=index].rotate_right(1);
        self.backoff.start_over();
        // The tracker may ask for no wait at all, or for one that would silence us
        // for good
        let wait = interval.min(self.max_interval).max(self.first_retry);
        self.state = State::Waiting {
            until: now.checked_add(wait),
        };
    }

    /// The announce in progress failed. If others are left to try, the next one is due
    /// at once.
    pub fn failed(&mut self, now: Instant) {
        let State::Announcing { index } = self.state else {
            return;
        };
        self.state = if index + 1 < self.members.len() {
            State::Due { index: index + 1 }
        } else {
            let wait = self.backoff.wait();
            warn!("no tracker left to try, retrying in {wait:?}");
            self.backoff.grow();
            State::Waiting {
                until: now.checked_add(wait),
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::swarm::event::TrackerIds;

    const SECOND: Duration = Duration::from_secs(1);
    const MILLISECOND: Duration = Duration::from_millis(1);
    const DAY: Duration = Duration::from_hours(24);
    const STARTED: Option<AnnounceEvent> = Some(AnnounceEvent::Started);

    fn config() -> AnnounceConfig {
        AnnounceConfig {
            first_retry: 10 * SECOND,
            max_retry: 60 * SECOND,
            max_interval: 100 * SECOND,
        }
    }

    fn group_of<const N: usize>(config: &AnnounceConfig) -> (TrackerGroup, [TrackerId; N]) {
        let mut ids = TrackerIds::default();
        let trackers = std::array::from_fn(|_| ids.next_id());
        (TrackerGroup::new(trackers.to_vec(), config), trackers)
    }

    /// Nothing is due before `wait` has passed since `now`, and then an announce is.
    /// Returns when, and what it says.
    fn due_after(
        group: &mut TrackerGroup,
        now: Instant,
        wait: Duration,
    ) -> (Instant, TrackerId, Option<AnnounceEvent>) {
        let due = now + wait;
        assert_eq!(group.announce(due - MILLISECOND), None, "before {wait:?}");
        let (tracker, event) = group.announce(due).expect("nothing is due");
        (due, tracker, event)
    }

    #[test]
    fn says_started_until_the_tracker_has_answered() {
        let (mut group, [a]) = group_of(&config());
        let now = Instant::now();

        assert_eq!(group.announce(now), Some((a, STARTED)));
        group.failed(now);
        let (now, _, event) = due_after(&mut group, now, 10 * SECOND);
        assert_eq!(event, STARTED);
        group.answered(now, 10 * SECOND);
        let (now, _, event) = due_after(&mut group, now, 10 * SECOND);
        assert_eq!(event, None);
        group.failed(now);
        let (_, _, event) = due_after(&mut group, now, 10 * SECOND);
        assert_eq!(event, None);
    }

    #[test]
    fn announces_to_one_tracker_at_a_time() {
        let (mut group, [a, b]) = group_of(&config());
        let now = Instant::now();
        assert!(!group.is_announcing_to(a));

        assert_eq!(group.announce(now), Some((a, STARTED)));

        assert!(group.is_announcing_to(a));
        assert!(!group.is_announcing_to(b));
        assert_eq!(group.announce(now), None);
        assert_eq!(group.announce(now + 1000 * DAY), None);
        group.answered(now, 10 * SECOND);
        assert!(!group.is_announcing_to(a));
    }

    #[test]
    fn waits_for_the_interval_that_the_tracker_asks_for() {
        let (mut group, [a]) = group_of(&config());
        let now = Instant::now();
        group.announce(now);

        group.answered(now, 50 * SECOND);

        let (_, tracker, _) = due_after(&mut group, now, 50 * SECOND);
        assert_eq!(tracker, a);
    }

    #[test]
    fn the_interval_has_limits() {
        for (asked, wait) in [
            (Duration::ZERO, 10 * SECOND),
            (1000 * SECOND, 100 * SECOND),
            (Duration::MAX, 100 * SECOND),
        ] {
            let (mut group, [_]) = group_of(&config());
            let now = Instant::now();
            group.announce(now);

            group.answered(now, asked);

            due_after(&mut group, now, wait);
        }
    }

    #[test]
    fn the_next_tracker_is_due_at_once_after_a_failure() {
        let (mut group, [a, b]) = group_of(&config());
        let now = Instant::now();
        assert_eq!(group.announce(now), Some((a, STARTED)));

        group.failed(now);

        assert_eq!(group.announce(now), Some((b, STARTED)));
    }

    #[test]
    fn the_waits_double_while_all_trackers_fail() {
        let (mut group, [a, b]) = group_of(&config());
        let mut now = Instant::now();
        assert_eq!(group.announce(now), Some((a, STARTED)));

        for wait in [10, 20, 40, 60, 60] {
            group.failed(now);
            assert_eq!(group.announce(now), Some((b, STARTED)));
            group.failed(now);
            let (due, tracker, _) = due_after(&mut group, now, wait * SECOND);
            assert_eq!(tracker, a);
            now = due;
        }
    }

    #[test]
    fn an_answer_starts_the_waits_over() {
        let (mut group, [_]) = group_of(&config());
        let now = Instant::now();
        group.announce(now);
        group.failed(now);
        let (now, _, _) = due_after(&mut group, now, 10 * SECOND);
        group.failed(now);
        let (now, _, _) = due_after(&mut group, now, 20 * SECOND);

        group.answered(now, 30 * SECOND);

        let (now, _, _) = due_after(&mut group, now, 30 * SECOND);
        group.failed(now);
        due_after(&mut group, now, 10 * SECOND);
    }

    #[test]
    fn the_waits_are_never_shorter_than_the_first() {
        let config = AnnounceConfig {
            max_retry: Duration::ZERO,
            ..config()
        };
        let (mut group, [_]) = group_of(&config);
        let now = Instant::now();
        group.announce(now);

        group.failed(now);
        let (now, _, _) = due_after(&mut group, now, 10 * SECOND);
        group.failed(now);
        due_after(&mut group, now, 10 * SECOND);
    }

    /// The second example of BEP 12
    #[test]
    fn a_tracker_that_answers_moves_to_the_front() {
        let (mut group, [a, b, c]) = group_of(&config());
        let mut now = Instant::now();
        let script = [
            (a, STARTED, None),
            (b, STARTED, Some(())),
            // b, a, c
            (b, None, None),
            (a, STARTED, None),
            (c, STARTED, Some(())),
            // c, b, a
            (c, None, None),
            (b, None, Some(())),
            // b, c, a
            (b, None, Some(())),
        ];

        for (tracker, event, answer) in script {
            // Long enough for any wait
            now += DAY;
            assert_eq!(group.announce(now), Some((tracker, event)));
            match answer {
                Some(()) => group.answered(now, SECOND),
                None => group.failed(now),
            }
        }
    }

    #[test]
    fn without_a_limit_on_the_interval_it_never_announces_again() {
        let config = AnnounceConfig {
            max_interval: Duration::MAX,
            ..config()
        };
        let (mut group, [_]) = group_of(&config);
        let now = Instant::now();
        group.announce(now);

        group.answered(now, Duration::MAX);

        assert_eq!(group.announce(now + 1000 * DAY), None);
    }

    #[test]
    fn a_group_without_trackers_never_announces() {
        let (mut group, []) = group_of(&config());
        let now = Instant::now();
        assert_eq!(group.announce(now), None);

        group.answered(now, SECOND);
        group.failed(now);

        assert_eq!(group.announce(now + DAY), None);
    }
}
