use std::cmp::Reverse;
use std::collections::BTreeSet;
use std::num::{NonZeroU32, NonZeroUsize};

use rand::Rng;
use rand::seq::IndexedRandom;

use crate::core::TransferRate;
use crate::swarm::event::SessionId;

/// Chooses which peers to serve.
///
/// The fastest ones get a slot each, which rewards them for what they give. One
/// more slot, the optimistic one, goes to a random other peer: a new peer has
/// nothing to give before somebody serves it, and may turn out to be faster.
pub struct Choker {
    /// Without the optimistic one
    slots: NonZeroUsize,
    rounds_per_rotation: NonZeroU32,
    /// Rounds since the last rotation, or since the start
    rounds: u32,
    /// Who has the optimistic slot. Nobody has it before the first rotation, and
    /// when its peer is gone it stays empty until the next.
    optimistic: Option<SessionId>,
}

impl Choker {
    pub fn new(slots: NonZeroUsize, rounds_per_rotation: NonZeroU32) -> Self {
        Self {
            slots,
            rounds_per_rotation,
            rounds: 0,
            optimistic: None,
        }
    }

    /// Starts a round. `interested` are all peers that want something from us, and
    /// how fast each one is. Returns the ones to serve until the next round.
    pub fn rechoke(
        &mut self,
        mut interested: Vec<(SessionId, TransferRate)>,
        rng: &mut impl Rng,
    ) -> BTreeSet<SessionId> {
        interested.sort_unstable_by_key(|(id, rate)| (Reverse(*rate), *id));
        let (fastest, others) = interested.split_at(interested.len().min(self.slots.get()));

        self.rounds += 1;
        if self.rounds == self.rounds_per_rotation.get() {
            self.rounds = 0;
            self.optimistic = others.choose(rng).map(|(id, _)| *id);
        } else {
            let still_interested = |id: &SessionId| interested.iter().any(|(other, _)| other == id);
            self.optimistic = self.optimistic.filter(still_interested);
        }
        let fastest = fastest.iter().map(|(id, _)| *id);
        fastest.chain(self.optimistic).collect()
    }
}

#[cfg(test)]
mod tests {
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    use super::*;
    use crate::swarm::piece_states::tests::sessions;

    /// A [`Choker`] with three slots besides the optimistic one
    struct Rounds {
        choker: Choker,
        rng: StdRng,
    }

    impl Rounds {
        fn new(rounds_per_rotation: u32) -> Self {
            Self {
                choker: Choker::new(
                    NonZeroUsize::new(3).unwrap(),
                    NonZeroU32::new(rounds_per_rotation).unwrap(),
                ),
                rng: StdRng::seed_from_u64(0),
            }
        }

        /// `interested` has the rate of each peer in bytes per second
        fn next(&mut self, interested: &[(SessionId, u64)]) -> BTreeSet<SessionId> {
            let interested: Vec<_> = interested
                .iter()
                .map(|(id, rate)| (*id, TransferRate::from_bytes_per_second(*rate)))
                .collect();
            self.choker.rechoke(interested, &mut self.rng)
        }
    }

    #[test]
    fn all_are_served_if_there_are_fewer_than_slots() {
        let [a, b] = sessions();
        let mut rounds = Rounds::new(3);
        assert_eq!(rounds.next(&[]), BTreeSet::new());
        assert_eq!(rounds.next(&[(a, 0), (b, 0)]), BTreeSet::from([a, b]));
    }

    #[test]
    fn fastest_peers_get_the_slots() {
        let [a, b, c, d] = sessions();
        let mut rounds = Rounds::new(3);
        assert_eq!(
            rounds.next(&[(a, 20), (b, 10), (c, 30), (d, 40)]),
            BTreeSet::from([a, c, d])
        );
    }

    #[test]
    fn ties_go_to_the_oldest_session() {
        let [a, b, c, d] = sessions();
        let mut rounds = Rounds::new(3);
        assert_eq!(
            rounds.next(&[(d, 0), (c, 0), (b, 0), (a, 0)]),
            BTreeSet::from([a, b, c])
        );
    }

    #[test]
    fn slower_peer_loses_its_slot_to_a_faster_one() {
        let [a, b, c, d, e] = sessions();
        let mut rounds = Rounds::new(3);
        assert_eq!(
            rounds.next(&[(a, 20), (b, 10), (e, 50)]),
            BTreeSet::from([a, b, e])
        );
        // The fastest one is no longer interested, and two others are now
        assert_eq!(
            rounds.next(&[(a, 20), (b, 10), (c, 30), (d, 40)]),
            BTreeSet::from([a, c, d])
        );
    }

    #[test]
    fn peers_keep_their_slots_while_nothing_changes() {
        let [a, b, c] = sessions();
        let mut rounds = Rounds::new(3);
        // Also over rotations, which find nobody else to serve
        for _ in 0..7 {
            assert_eq!(
                rounds.next(&[(a, 10), (b, 20), (c, 30)]),
                BTreeSet::from([a, b, c])
            );
        }
    }

    #[test]
    fn optimistic_slot_goes_to_every_slower_peer_in_time() {
        let [a, b, c, d, e] = sessions();
        // Every round rotates
        let mut rounds = Rounds::new(1);
        let mut optimistic = BTreeSet::new();
        for _ in 0..20 {
            let mut served = rounds.next(&[(a, 10), (b, 20), (c, 30), (d, 40), (e, 50)]);
            for fast in [c, d, e] {
                assert!(served.remove(&fast));
            }
            assert_eq!(served.len(), 1);
            optimistic.extend(served);
        }
        assert_eq!(optimistic, BTreeSet::from([a, b]));
    }

    #[test]
    fn optimistic_slot_changes_only_every_rotation() {
        let [a, b, c, d, e] = sessions();
        let interested = [(a, 10), (b, 20), (c, 30), (d, 40), (e, 50)];
        let mut rounds = Rounds::new(3);
        for _ in 0..2 {
            assert_eq!(rounds.next(&interested), BTreeSet::from([c, d, e]));
        }
        let mut optimistic = BTreeSet::new();
        for _ in 0..20 {
            let served = rounds.next(&interested);
            assert_eq!(served.len(), 4);
            for _ in 0..2 {
                assert_eq!(rounds.next(&interested), served);
            }
            optimistic.insert(served);
        }
        assert_eq!(optimistic.len(), 2, "it never rotated");
    }

    #[test]
    fn optimistic_peer_that_is_gone_does_not_get_its_slot_back() {
        let [a, b, c, d] = sessions();
        let fast = [(b, 20), (c, 30), (d, 40)];
        let with_slow = [(a, 10), (b, 20), (c, 30), (d, 40)];
        let mut rounds = Rounds::new(3);
        for _ in 0..2 {
            rounds.next(&with_slow);
        }
        assert_eq!(rounds.next(&with_slow), BTreeSet::from([a, b, c, d]));

        // It left or lost interest, which is the same here
        assert_eq!(rounds.next(&fast), BTreeSet::from([b, c, d]));
        assert_eq!(rounds.next(&with_slow), BTreeSet::from([b, c, d]));
        // The next rotation
        assert_eq!(rounds.next(&with_slow), BTreeSet::from([a, b, c, d]));
    }
}
