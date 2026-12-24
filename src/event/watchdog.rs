use std::{cmp::Reverse, net::SocketAddr, time::Duration};

use priority_queue::PriorityQueue;
use tokio::time::Instant;

use crate::message::WireRange;

/// Watches two kinds of deadline and reports what has expired:
/// 1. Peers that haven't shown activity within the idle timeout
/// 2. Block requests that have been in flight longer than the block timeout
pub struct Watchdog {
    /// Duration after which a peer with no activity is considered idle
    idle_peer_timeout: Duration,
    /// Duration after which a block download request is considered abandoned
    block_timeout: Duration,
    /// Priority queue tracking the last activity timestamp for each peer
    peer_activity: PriorityQueue<SocketAddr, Reverse<Instant>>,
    /// Priority queue tracking ongoing block download requests and their start times
    blocks_in_flight: PriorityQueue<(SocketAddr, WireRange), Reverse<Instant>>,
}

impl Watchdog {
    pub fn new(idle_peer_timeout: Duration, block_timeout: Duration) -> Self {
        Self {
            idle_peer_timeout,
            block_timeout,
            peer_activity: PriorityQueue::new(),
            blocks_in_flight: PriorityQueue::new(),
        }
    }

    pub fn update_peer_activity(&mut self, addr: SocketAddr, instant: Instant) {
        self.peer_activity.push_decrease(addr, Reverse(instant));
    }

    pub fn block_requested(&mut self, addr: SocketAddr, block: WireRange, instant: Instant) {
        self.blocks_in_flight.push((addr, block), Reverse(instant));
    }

    pub fn block_downloaded(&mut self, addr: SocketAddr, block: WireRange) {
        self.blocks_in_flight
            .remove(&(addr, block))
            .expect("block not found");
    }

    /// The request was withdrawn: the block arrived from another peer.
    pub fn request_cancelled(&mut self, addr: SocketAddr, block: WireRange) {
        let removed = self.blocks_in_flight.remove(&(addr, block));
        debug_assert!(removed.is_some(), "cancelled block not in flight");
    }

    pub fn expired(&mut self, now: Instant) -> Expired {
        let mut peers = Vec::new();
        while let Some(addr) = self.pop_idle_peer(now) {
            peers.push(addr);
        }
        let mut blocks = Vec::new();
        while let Some(block) = self.pop_abandoned_block(now) {
            blocks.push(block);
        }
        Expired { peers, blocks }
    }

    pub fn peer_disconnected(&mut self, addr: &SocketAddr) {
        self.peer_activity.remove(addr);
        self.blocks_in_flight
            .retain_mut(|(other, _), _| other != addr);
    }

    fn pop_idle_peer(&mut self, now: Instant) -> Option<SocketAddr> {
        self.peer_activity
            .pop_if(|_, Reverse(last_activity)| *last_activity + self.idle_peer_timeout <= now)
            .map(|(addr, _)| addr)
    }

    fn pop_abandoned_block(&mut self, now: Instant) -> Option<(SocketAddr, WireRange)> {
        self.blocks_in_flight
            .pop_if(|_, Reverse(block_request_time)| {
                *block_request_time + self.block_timeout <= now
            })
            .map(|(block, _)| block)
    }
}

/// What the watchdog found past its deadline.
pub struct Expired {
    pub peers: Vec<SocketAddr>,
    pub blocks: Vec<(SocketAddr, WireRange)>,
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn no_idle_peer() {
        let mut watchdog = Watchdog::new(Duration::from_secs(2), Duration::ZERO);
        let now = Instant::now();

        let addr = "127.0.0.1:6881".parse().unwrap();
        watchdog.update_peer_activity(addr, now);

        assert!(watchdog.expired(now).peers.is_empty());
    }

    #[test]
    fn idle_peer_expires() {
        let mut watchdog = Watchdog::new(Duration::from_secs(2), Duration::ZERO);
        let now = Instant::now();

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        watchdog.update_peer_activity(addr1, now);

        let addr2 = "127.0.0.2:6881".parse().unwrap();
        watchdog.update_peer_activity(addr2, now);

        // Peer #1 was active more recently, keep him
        watchdog.update_peer_activity(addr1, now + Duration::from_secs(1));

        assert_eq!(
            watchdog.expired(now + Duration::from_secs(2)).peers,
            vec![addr2]
        );
    }

    #[test]
    fn no_stalled_block() {
        let mut watchdog = Watchdog::new(Duration::ZERO, Duration::from_secs(2));
        let now = Instant::now();

        let addr = "127.0.0.1:6881".parse().unwrap();
        let block = WireRange::new(0, 0, 8);
        watchdog.block_requested(addr, block, now);

        assert!(watchdog.expired(now).blocks.is_empty());
    }

    #[test]
    fn blocks_in_flight_for_too_long_expire() {
        let mut watchdog = Watchdog::new(Duration::ZERO, Duration::from_secs(2));
        let now = Instant::now();

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let block1 = WireRange::new(0, 0, 8);
        watchdog.block_requested(addr1, block1, now);

        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let block2 = WireRange::new(0, 8, 8);
        watchdog.block_requested(addr2, block2, now + Duration::from_secs(1));

        assert_eq!(
            watchdog.expired(now + Duration::from_secs(2)).blocks,
            vec![(addr1, block1)]
        );
    }

    #[test]
    fn mark_downloaded_blocks() {
        let mut watchdog = Watchdog::new(Duration::ZERO, Duration::from_secs(2));
        let now = Instant::now();

        let addr = "127.0.0.1:6881".parse().unwrap();
        let block = WireRange::new(0, 0, 8);
        watchdog.block_requested(addr, block, now);

        watchdog.block_downloaded(addr, block);

        assert!(
            watchdog
                .expired(now + Duration::from_secs(2))
                .blocks
                .is_empty()
        );
    }

    #[test]
    fn cancelled_request_does_not_expire_but_other_requests_of_the_block_do() {
        let mut watchdog = Watchdog::new(Duration::ZERO, Duration::from_secs(2));
        let now = Instant::now();

        let addr1 = "127.0.0.1:6881".parse().unwrap();
        let addr2 = "127.0.0.2:6881".parse().unwrap();
        let block = WireRange::new(0, 0, 8);
        watchdog.block_requested(addr1, block, now);
        watchdog.block_requested(addr2, block, now);

        watchdog.request_cancelled(addr1, block);

        assert_eq!(
            watchdog.expired(now + Duration::from_secs(2)).blocks,
            vec![(addr2, block)]
        );
    }
}
