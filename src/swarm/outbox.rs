use std::collections::VecDeque;

use tokio::time::Instant;

use super::event::ToPeer;

/// Why a session sends nothing, and since when.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Silence {
    /// Nothing waits to be sent
    Idle { since: Instant },
    /// Something has waited since then, and nothing was sent. More messages don't
    /// change that.
    Stuck { since: Instant },
}

/// The messages that a session was told to send and has not reported as sent.
pub struct Outbox {
    /// How many messages there were since the session started
    told: u64,
    sent: u64,
    /// Which of the messages that wait are blocks: how many were told before each
    blocks: VecDeque<u64>,
    /// The latest of these: the session started, a message was sent, or one was told while
    /// no other waited
    since: Instant,
}

impl Outbox {
    /// Of a session that starts now.
    pub fn new(now: Instant) -> Self {
        Self {
            told: 0,
            sent: 0,
            blocks: VecDeque::new(),
            since: now,
        }
    }

    pub fn told(&mut self, now: Instant, message: &ToPeer) {
        if self.waiting() == 0 {
            self.since = now;
        }
        match message {
            ToPeer::Block { range: _, data: _ } => self.blocks.push_back(self.told),
            ToPeer::Choke
            | ToPeer::Unchoke
            | ToPeer::Interested
            | ToPeer::NotInterested
            | ToPeer::Have(_)
            | ToPeer::Bitfield(_)
            | ToPeer::Request(_)
            | ToPeer::Cancel(_)
            | ToPeer::KeepAlive => {}
        }
        self.told += 1;
    }

    /// The session has sent so many `messages` more. Returns how many of them are blocks.
    pub fn sent(&mut self, now: Instant, messages: usize) -> usize {
        self.sent += messages as u64;
        self.since = now;
        let blocks = self.blocks.partition_point(|index| *index < self.sent);
        self.blocks.drain(..blocks);
        blocks
    }

    pub fn waiting(&self) -> usize {
        (self.told - self.sent) as usize
    }

    pub fn silence(&self) -> Silence {
        let since = self.since;
        if self.waiting() == 0 {
            Silence::Idle { since }
        } else {
            Silence::Stuck { since }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::geometry::tests::geometry;
    use crate::message::WireRange;

    const SECOND: Duration = Duration::from_secs(1);

    fn block() -> ToPeer {
        let range = geometry(100, 1, &[100]).check_range(WireRange::new(0, 0, 3));
        ToPeer::Block {
            range: range.unwrap(),
            data: vec![1, 2, 3].into(),
        }
    }

    fn have() -> ToPeer {
        let geometry = geometry(100, 1, &[100]);
        ToPeer::Have(geometry.piece(0).unwrap())
    }

    #[test]
    fn counts_what_waits() {
        let now = Instant::now();
        let mut outbox = Outbox::new(now);
        assert_eq!(outbox.waiting(), 0);
        for _ in 0..3 {
            outbox.told(now, &have());
        }
        assert_eq!(outbox.waiting(), 3);
        outbox.sent(now, 2);
        assert_eq!(outbox.waiting(), 1);
    }

    #[test]
    fn says_which_of_the_messages_were_blocks() {
        let now = Instant::now();
        let mut outbox = Outbox::new(now);
        for message in [have(), block(), have(), block()] {
            outbox.told(now, &message);
        }
        assert_eq!(outbox.sent(now, 3), 1);
        assert_eq!(outbox.sent(now, 1), 1);
    }

    #[test]
    fn more_messages_give_no_more_time() {
        let now = Instant::now();
        let mut outbox = Outbox::new(now);
        assert_eq!(outbox.silence(), Silence::Idle { since: now });
        for seconds in 1..5 {
            outbox.told(now + seconds * SECOND, &have());
            let since = now + SECOND;
            assert_eq!(outbox.silence(), Silence::Stuck { since });
        }
    }

    #[test]
    fn every_sent_message_gives_more_time() {
        let now = Instant::now();
        let mut outbox = Outbox::new(now);
        for _ in 0..5 {
            outbox.told(now, &have());
        }
        for seconds in 1..5 {
            let sent_at = now + seconds * SECOND;
            outbox.sent(sent_at, 1);
            assert_eq!(outbox.silence(), Silence::Stuck { since: sent_at });
        }
        outbox.sent(now + 5 * SECOND, 1);
        let since = now + 5 * SECOND;
        assert_eq!(outbox.silence(), Silence::Idle { since });
    }

    #[test]
    fn it_is_quiet_since_the_last_one_was_sent() {
        let now = Instant::now();
        let mut outbox = Outbox::new(now);
        outbox.told(now + SECOND, &have());
        outbox.told(now + SECOND, &have());
        let since = now + SECOND;
        assert_eq!(outbox.silence(), Silence::Stuck { since });
        outbox.sent(now + 2 * SECOND, 1);
        let since = now + 2 * SECOND;
        assert_eq!(outbox.silence(), Silence::Stuck { since });
        outbox.sent(now + 3 * SECOND, 1);
        let since = now + 3 * SECOND;
        assert_eq!(outbox.silence(), Silence::Idle { since });
    }

    #[test]
    fn a_new_one_is_quiet_since_the_start() {
        let now = Instant::now();
        let outbox = Outbox::new(now);
        assert_eq!(outbox.silence(), Silence::Idle { since: now });
    }
}
