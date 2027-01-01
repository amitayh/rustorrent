use std::time::Duration;

use tokio::time::Instant;

use super::backoff::Backoff;
use super::config::SearchConfig;
use super::stats::Phase;

/// When to search the DHT.
pub struct SearchWaits {
    /// The wait while a peer is connected
    interval: Duration,
    /// The waits while nobody is
    backoff: Backoff,
    search: Search,
}

enum Search {
    /// None has started yet
    First,
    InProgress,
    Ended(Instant),
}

impl SearchWaits {
    /// The first search is due at once.
    pub fn new(config: &SearchConfig) -> Self {
        Self {
            interval: config.interval.max(config.first_retry.get()),
            backoff: Backoff::new(config.first_retry, config.interval),
            search: Search::First,
        }
    }

    /// Never while a search is in progress. A peer that is connected while we leech
    /// starts the waits over.
    pub fn is_due(&mut self, now: Instant, connected_peers: usize, phase: Phase) -> bool {
        let ended = match self.search {
            Search::First => return true,
            Search::InProgress => return false,
            Search::Ended(ended) => ended,
        };
        let wait = if connected_peers > 0 {
            match phase {
                Phase::Leeching => self.backoff.start_over(),
                // It may be another seeder, which we hang up on. The next search would
                // find it again, and so on.
                Phase::Seeding => {}
            }
            self.interval
        } else {
            self.backoff.wait()
        };
        ended.checked_add(wait).is_some_and(|due| due <= now)
    }

    /// A search starts, and is in progress until `ended`.
    pub fn begin(&mut self, connected_peers: usize) {
        match self.search {
            // It has waited for the backoff, so the next wait is longer
            Search::Ended(_) if connected_peers == 0 => self.backoff.grow(),
            Search::First | Search::InProgress | Search::Ended(_) => {}
        }
        self.search = Search::InProgress;
    }

    pub fn is_searching(&self) -> bool {
        match self.search {
            Search::InProgress => true,
            Search::First | Search::Ended(_) => false,
        }
    }

    pub fn ended(&mut self, now: Instant) {
        self.search = Search::Ended(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::NonZeroDuration;
    use crate::fixtures::non_zero_duration;

    const SECOND: Duration = Duration::from_secs(1);
    const MINUTE: Duration = Duration::from_mins(1);
    const DAY: Duration = Duration::from_hours(24);

    /// The minutes of the first searches, if each ends at once. `changes` are who is
    /// connected from some minute on. Before that, nobody is.
    fn searches(config: &SearchConfig, phase: Phase, changes: &[(u64, usize)]) -> Vec<u64> {
        let mut waits = SearchWaits::new(config);
        let start = Instant::now();
        let mut minutes = Vec::new();
        for second in 0..24 * 60 * 60 {
            // A search that is due just as the peers change still sees the old ones
            let connected_peers = changes
                .iter()
                .rev()
                .find(|(minute, _)| second > minute * 60)
                .map_or(0, |(_, connected_peers)| *connected_peers);
            let now = start + second as u32 * SECOND;
            if waits.is_due(now, connected_peers, phase) {
                waits.begin(connected_peers);
                waits.ended(now);
                minutes.push(second / 60);
                if minutes.len() == 7 {
                    break;
                }
            }
        }
        minutes
    }

    fn leeching(changes: &[(u64, usize)]) -> Vec<u64> {
        searches(&SearchConfig::default(), Phase::Leeching, changes)
    }

    #[test]
    fn searches_get_further_apart_up_to_the_interval() {
        assert_eq!(leeching(&[]), [0, 1, 3, 7, 15, 30, 45]);
    }

    #[test]
    fn a_peer_that_connects_starts_the_waits_over() {
        assert_eq!(leeching(&[(10, 1)]), [0, 1, 3, 7, 22, 37, 52]);
        assert_eq!(leeching(&[(10, 1), (12, 0)]), [0, 1, 3, 7, 12, 14, 18]);
        assert_eq!(leeching(&[(3, 1), (18, 0)])[..5], [0, 1, 3, 18, 19]);
    }

    #[test]
    fn a_peer_that_comes_and_goes_while_we_seed_doesnt_start_the_waits_over() {
        let changes = [(10, 1), (12, 0)];
        let minutes = searches(&SearchConfig::default(), Phase::Seeding, &changes);

        assert_eq!(minutes, [0, 1, 3, 7, 15, 30, 45]);
    }

    #[test]
    fn searches_are_never_closer_than_the_first_retry() {
        let config = SearchConfig {
            interval: Duration::ZERO,
            first_retry: non_zero_duration(5 * MINUTE),
        };

        for changes in [&[][..], &[(1, 1)], &[(1, 1), (2, 0)]] {
            let minutes = searches(&config, Phase::Leeching, changes);
            assert_eq!(minutes, [0, 5, 10, 15, 20, 25, 30], "{changes:?}");
        }
    }

    #[test]
    fn never_searches_twice_at_once_and_waits_from_the_end() {
        let mut waits = SearchWaits::new(&SearchConfig::default());
        let start = Instant::now();
        assert!(waits.is_due(start, 0, Phase::Leeching));
        waits.begin(0);

        assert!(!waits.is_due(start + 10 * MINUTE, 0, Phase::Leeching));
        waits.ended(start + 10 * MINUTE);

        let due = start + 11 * MINUTE;
        assert!(!waits.is_due(due - SECOND, 0, Phase::Leeching));
        assert!(waits.is_due(due, 0, Phase::Leeching));
    }

    #[test]
    fn without_an_end_of_the_wait_it_never_searches_again() {
        let config = SearchConfig {
            interval: Duration::MAX,
            first_retry: NonZeroDuration::MAX,
        };
        let mut waits = SearchWaits::new(&config);
        let start = Instant::now();
        assert!(waits.is_due(start, 0, Phase::Leeching));
        waits.begin(0);
        waits.ended(start);

        for connected_peers in [0, 1] {
            assert!(!waits.is_due(start + 1000 * DAY, connected_peers, Phase::Leeching));
        }
    }
}
