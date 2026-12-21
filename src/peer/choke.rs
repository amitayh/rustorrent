use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::net::SocketAddr;

use rand::seq::IteratorRandom;

use crate::core::TransferRate;

const TOP_PEERS: usize = 3;

/// Manages peer choking/unchoking decisions using a simple tit-for-tat strategy.
///
/// The choker maintains sets of interested and unchoked peers, along with their transfer rates.
/// Every choking interval (usually 10 seconds), it:
/// - Unchokes the top 3 peers by transfer rate (regular unchoke slots)
/// - Periodically (usually every 30 seconds) unchokes an additional random peer (optimistic unchoking),
///   which keeps its slot until the next rotation
///
/// This helps find better peers while rewarding those that provide good transfer rates.
pub struct Choker {
    /// Set of peers that are interested in downloading from us
    interested_peers: HashSet<SocketAddr>,

    /// Set of peers that we are currently not choking (allowing them to download)
    unchoked_peers: HashSet<SocketAddr>,

    /// Map of peer addresses to their transfer rates
    transfer_rates: HashMap<SocketAddr, TransferRate>,

    /// The peer in the optimistic slot. It stays unchoked until the slot
    /// rotates, it loses interest or it disconnects, however slow it is.
    optimistic: Option<SocketAddr>,

    /// Number of ticks between optimistic unchoking decisions
    optimistic_choking_cycle: usize,

    /// Current tick count used for optimistic unchoking timing
    tick: usize,
}

impl Choker {
    pub fn new(optimistic_choking_cycle: usize) -> Self {
        Self {
            interested_peers: HashSet::new(),
            unchoked_peers: HashSet::new(),
            transfer_rates: HashMap::new(),
            optimistic: None,
            optimistic_choking_cycle,
            tick: 0,
        }
    }

    pub fn peer_interested(&mut self, addr: SocketAddr) {
        self.interested_peers.insert(addr);
    }

    pub fn peer_not_interested(&mut self, addr: &SocketAddr) {
        self.interested_peers.remove(addr);
    }

    pub fn update_peer_transfer_rate(&mut self, addr: SocketAddr, transfer_rate: TransferRate) {
        self.transfer_rates.insert(addr, transfer_rate);
    }

    pub fn peer_disconnected(&mut self, addr: &SocketAddr) {
        self.interested_peers.remove(addr);
        self.unchoked_peers.remove(addr);
        self.transfer_rates.remove(addr);
        if self.optimistic == Some(*addr) {
            self.optimistic = None;
        }
    }

    pub fn run(&mut self) -> ChokeDecision {
        // Start by choking all unchoked peers
        let mut peers_to_choke = std::mem::replace(
            &mut self.unchoked_peers,
            HashSet::with_capacity(TOP_PEERS + 1),
        );
        let mut peers_to_unchoke = HashSet::with_capacity(TOP_PEERS + 1);
        for peer in self.top_peers_by_transfer_rate() {
            self.unchoked_peers.insert(peer);
            if !peers_to_choke.remove(&peer) {
                peers_to_unchoke.insert(peer);
            }
        }

        self.tick += 1;
        if self.tick % self.optimistic_choking_cycle == 0 {
            // Optimistic run: rotate the slot to a random remaining peer
            self.optimistic = self.random_interested_peer();
        } else if self
            .optimistic
            .is_some_and(|peer| !self.interested_peers.contains(&peer))
        {
            self.optimistic = None;
        }
        if let Some(peer) = self.optimistic {
            self.unchoked_peers.insert(peer);
            if !peers_to_choke.remove(&peer) {
                peers_to_unchoke.insert(peer);
            }
        }

        ChokeDecision {
            peers_to_choke,
            peers_to_unchoke,
        }
    }

    pub fn is_unchoked(&self, addr: &SocketAddr) -> bool {
        self.unchoked_peers.contains(addr)
    }

    fn top_peers_by_transfer_rate(&self) -> impl Iterator<Item = SocketAddr> + use<> {
        let mut top_peers = BinaryHeap::with_capacity(TOP_PEERS + 1);
        for peer in &self.interested_peers {
            let transfer_rate = self
                .transfer_rates
                .get(peer)
                .unwrap_or(&TransferRate::EMPTY);
            top_peers.push((Reverse(*transfer_rate), *peer));
            if top_peers.len() > TOP_PEERS {
                top_peers.pop();
            }
        }
        top_peers.into_iter().map(|(_, peer)| peer)
    }

    fn random_interested_peer(&self) -> Option<SocketAddr> {
        let remaining = self.interested_peers.difference(&self.unchoked_peers);
        remaining.choose(&mut rand::rng()).copied()
    }
}

#[derive(Debug)]
pub struct ChokeDecision {
    pub peers_to_choke: HashSet<SocketAddr>,
    pub peers_to_unchoke: HashSet<SocketAddr>,
}

#[cfg(test)]
mod tests {
    use std::{collections::HashSet, time::Duration};

    use size::Size;

    use super::*;

    const SEC: Duration = Duration::from_secs(1);

    #[test]
    fn less_than_3_interested_peers() {
        let mut choker = Choker::new(3);

        let peer1 = "127.0.0.1:6881".parse().unwrap();
        choker.peer_interested(peer1);

        let peer2 = "127.0.0.2:6881".parse().unwrap();
        choker.peer_interested(peer2);

        let decision = choker.run();
        assert_eq!(decision.peers_to_unchoke, HashSet::from([peer1, peer2]));
        assert!(decision.peers_to_choke.is_empty());
    }

    #[test]
    fn select_top_peers_to_unchoke_by_transfer_rate() {
        let mut choker = Choker::new(3);

        let peer1 = "127.0.0.1:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer1, TransferRate(Size::from_kibibytes(20), SEC));
        choker.peer_interested(peer1);

        // Too slow
        let peer2 = "127.0.0.2:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer2, TransferRate(Size::from_kibibytes(10), SEC));
        choker.peer_interested(peer2);

        let peer3 = "127.0.0.3:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer3, TransferRate(Size::from_kibibytes(30), SEC));
        choker.peer_interested(peer3);

        let peer4 = "127.0.0.4:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer4, TransferRate(Size::from_kibibytes(40), SEC));
        choker.peer_interested(peer4);

        // Not interested
        let peer5 = "127.0.0.5:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer5, TransferRate(Size::from_kibibytes(50), SEC));

        let decision = choker.run();

        assert_eq!(
            decision.peers_to_unchoke,
            HashSet::from([peer1, peer3, peer4])
        );
        assert!(decision.peers_to_choke.is_empty());
    }

    #[test]
    fn rechoke_previously_unchoked_peers_if_not_selected() {
        let mut choker = Choker::new(3);

        let peer1 = "127.0.0.1:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer1, TransferRate(Size::from_kibibytes(20), SEC));
        choker.peer_interested(peer1);

        // Too slow
        let peer2 = "127.0.0.2:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer2, TransferRate(Size::from_kibibytes(10), SEC));
        choker.peer_interested(peer2);

        let peer3 = "127.0.0.3:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer3, TransferRate(Size::from_kibibytes(30), SEC));

        let peer4 = "127.0.0.4:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer4, TransferRate(Size::from_kibibytes(40), SEC));

        let peer5 = "127.0.0.5:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer5, TransferRate(Size::from_kibibytes(50), SEC));
        choker.peer_interested(peer5);

        // Unchokes peers 1, 2, 5
        let decision = choker.run();
        assert_eq!(
            decision.peers_to_unchoke,
            HashSet::from([peer1, peer2, peer5])
        );

        // Peers 3 and 4 are also interested
        choker.peer_interested(peer3);
        choker.peer_interested(peer4);

        // Peer 5 no longer interested
        choker.peer_not_interested(&peer5);

        let decision = choker.run();
        assert_eq!(decision.peers_to_unchoke, HashSet::from([peer3, peer4]));
        assert_eq!(decision.peers_to_choke, HashSet::from([peer2, peer5]));
    }

    #[test]
    fn optimistically_unchoke_randomly_selected_peer() {
        let mut choker = Choker::new(1); // Ensure first run is optimistic

        let peer1 = "127.0.0.1:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer1, TransferRate(Size::from_kibibytes(20), SEC));
        choker.peer_interested(peer1);

        // Too slow, selected optimistically
        let peer2 = "127.0.0.2:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer2, TransferRate(Size::from_kibibytes(10), SEC));
        choker.peer_interested(peer2);

        let peer3 = "127.0.0.3:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer3, TransferRate(Size::from_kibibytes(30), SEC));
        choker.peer_interested(peer3);

        let peer4 = "127.0.0.4:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer4, TransferRate(Size::from_kibibytes(40), SEC));
        choker.peer_interested(peer4);

        // Not interested
        let peer5 = "127.0.0.5:6881".parse().unwrap();
        choker.update_peer_transfer_rate(peer5, TransferRate(Size::from_kibibytes(50), SEC));

        let decision = choker.run();
        assert_eq!(
            decision.peers_to_unchoke,
            HashSet::from([peer1, peer2, peer3, peer4])
        );
    }

    /// Four interested peers; with three regular slots, peer 1 (the slowest)
    /// can only be unchoked optimistically.
    fn choker_with_one_slow_peer(cycle: usize) -> (Choker, SocketAddr) {
        let mut choker = Choker::new(cycle);
        for (i, kib) in [(1, 10), (2, 20), (3, 30), (4, 40)] {
            let peer = format!("127.0.0.{}:6881", i).parse().unwrap();
            choker.update_peer_transfer_rate(peer, TransferRate(Size::from_kibibytes(kib), SEC));
            choker.peer_interested(peer);
        }
        (choker, "127.0.0.1:6881".parse().unwrap())
    }

    #[test]
    fn optimistic_unchoke_lasts_until_the_next_rotation() {
        let (mut choker, slow) = choker_with_one_slow_peer(3);

        choker.run();
        choker.run();
        let decision = choker.run();
        assert_eq!(decision.peers_to_unchoke, HashSet::from([slow]));

        // Not an optimistic round: the optimistic peer keeps its slot
        for _ in 0..2 {
            let decision = choker.run();
            assert!(decision.peers_to_choke.is_empty());
            assert!(choker.is_unchoked(&slow));
        }
    }

    #[test]
    fn disconnected_optimistic_peer_is_not_unchoked_again() {
        let (mut choker, slow) = choker_with_one_slow_peer(2);
        choker.run();
        choker.run();
        assert!(choker.is_unchoked(&slow));

        choker.peer_disconnected(&slow);

        let decision = choker.run();
        assert!(decision.peers_to_unchoke.is_empty());
        assert!(!choker.is_unchoked(&slow));
    }

    #[test]
    fn optimistic_peer_that_lost_interest_is_choked() {
        let (mut choker, slow) = choker_with_one_slow_peer(2);
        choker.run();
        choker.run();
        assert!(choker.is_unchoked(&slow));

        choker.peer_not_interested(&slow);

        let decision = choker.run();
        assert_eq!(decision.peers_to_choke, HashSet::from([slow]));
    }

    #[test]
    fn keep_unchoked_peers_if_selected_again() {
        let mut choker = Choker::new(3);

        let peer1 = "127.0.0.1:6881".parse().unwrap();
        choker.peer_interested(peer1);

        let peer2 = "127.0.0.2:6881".parse().unwrap();
        choker.peer_interested(peer2);

        let peer3 = "127.0.0.3:6881".parse().unwrap();
        choker.peer_interested(peer3);

        // Unchokes all peers
        let decision = choker.run();
        assert_eq!(
            decision.peers_to_unchoke,
            HashSet::from([peer1, peer2, peer3])
        );

        // Keeps all peers unchoked in subsequent runs
        let decision = choker.run();
        assert!(decision.peers_to_choke.is_empty());
        assert!(decision.peers_to_unchoke.is_empty());

        let decision = choker.run();
        assert!(decision.peers_to_choke.is_empty());
        assert!(decision.peers_to_unchoke.is_empty());
    }
}
