use std::collections::VecDeque;
use std::num::NonZeroUsize;

use tokio_util::bytes::Bytes;

use crate::geometry::ByteRange;

/// What one peer asked us for, until its session has sent it. Blocks go out in the order
/// that the peer asked for them.
pub struct Uploads {
    /// They come after the ones in `reading`
    waiting: VecDeque<ByteRange>,
    reading: VecDeque<Reading>,
    /// The reads in progress that nobody waits for any more. A read can't be stopped, and
    /// if these didn't count, a peer could start any number of them.
    abandoned: usize,
    /// The blocks that the session has
    sending: VecDeque<ByteRange>,
}

struct Reading {
    range: ByteRange,
    /// `None` until the disk answers
    data: Option<Bytes>,
}

impl Uploads {
    pub fn new() -> Self {
        Self {
            waiting: VecDeque::new(),
            reading: VecDeque::new(),
            abandoned: 0,
            sending: VecDeque::new(),
        }
    }

    /// The peer asks for `range`. Ignored if it did so before and the block is not sent
    /// yet, or if `max_requests` others wait to be read.
    pub fn add(&mut self, range: ByteRange, max_requests: NonZeroUsize) {
        if self.waiting.len() < max_requests.get()
            && !self.waiting.contains(&range)
            && self.reading.iter().all(|reading| reading.range != range)
            && !self.sending.contains(&range)
        {
            self.waiting.push_back(range);
        }
    }

    /// The peer doesn't want `range` any more. Too late if the session has it.
    pub fn cancel(&mut self, range: ByteRange) {
        if self.is_reading(range) {
            self.abandoned += 1;
        }
        self.waiting.retain(|waiting| *waiting != range);
        self.reading.retain(|reading| reading.range != range);
    }

    /// Drops all but what the session has already.
    pub fn clear(&mut self) {
        let unread = self.reading.iter().filter(|reading| reading.data.is_none());
        self.abandoned += unread.count();
        self.waiting.clear();
        self.reading.clear();
    }

    /// Whether a block waits, and fewer than `reads_ahead` are between the start of their
    /// read and [`Self::sent`].
    pub fn can_read(&self, reads_ahead: NonZeroUsize) -> bool {
        let ahead = self.reading.len() + self.abandoned + self.sending.len();
        !self.waiting.is_empty() && ahead < reads_ahead.get()
    }

    /// Starts the read of the block that waits for the longest. It ends with
    /// [`Self::was_read`] or [`Self::failed`].
    pub fn start_read(&mut self) -> Option<ByteRange> {
        let range = self.waiting.pop_front()?;
        self.reading.push_back(Reading { range, data: None });
        Some(range)
    }

    /// Whether the peer waits for a read of `range` that has not ended.
    pub fn is_reading(&self, range: ByteRange) -> bool {
        let mut reading = self.reading.iter();
        reading.any(|reading| reading.range == range && reading.data.is_none())
    }

    pub fn was_read(&mut self, range: ByteRange, data: Bytes) {
        let mut reading = self.reading.iter_mut();
        match reading.find(|reading| reading.range == range && reading.data.is_none()) {
            Some(reading) => reading.data = Some(data),
            None => self.abandoned -= 1,
        }
    }

    pub fn failed(&mut self, range: ByteRange) {
        if self.is_reading(range) {
            self.cancel(range);
        }
        self.abandoned -= 1;
    }

    /// The next block for the session, once those before it are with the session,
    /// cancelled or failed.
    pub fn next_block(&mut self) -> Option<(ByteRange, Bytes)> {
        let next = self.reading.front_mut()?;
        let (range, data) = (next.range, next.data.take()?);
        self.reading.pop_front();
        self.sending.push_back(range);
        Some((range, data))
    }

    /// The session has sent this many blocks more. Returns how many bytes those have.
    pub fn sent(&mut self, blocks: usize) -> usize {
        self.sending.drain(..blocks).map(ByteRange::length).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::geometry::tests::geometry;
    use crate::message::WireRange;

    const READS_AHEAD: NonZeroUsize = NonZeroUsize::new(4).unwrap();
    const MAX_REQUESTS: NonZeroUsize = NonZeroUsize::new(250).unwrap();
    const LENGTH: usize = 100;

    /// This many different ranges of 100 bytes
    fn ranges(count: u32) -> Vec<ByteRange> {
        let geometry = geometry(1 << 20, 1, &[1 << 20]);
        (0..count)
            .map(|offset| {
                let range = WireRange::new(0, offset, LENGTH as u32);
                geometry.check_range(range).unwrap()
            })
            .collect()
    }

    /// What is on disk at `range`
    fn data(range: ByteRange) -> Bytes {
        format!("the data at {}", range.offset()).into()
    }

    impl Uploads {
        /// The peer asks for each of `ranges`.
        fn add_all(&mut self, ranges: &[ByteRange]) {
            for range in ranges {
                self.add(*range, MAX_REQUESTS);
            }
        }

        /// Starts to read as much as it may. Returns what that is.
        fn start_reads(&mut self) -> Vec<ByteRange> {
            let mut started = Vec::new();
            while self.can_read(READS_AHEAD) {
                started.extend(self.start_read());
            }
            started
        }

        /// The disk is done with `range`.
        fn read(&mut self, range: ByteRange) {
            self.was_read(range, data(range));
        }

        /// All blocks that the session gets now
        fn next_blocks(&mut self) -> Vec<ByteRange> {
            let mut blocks = Vec::new();
            while let Some((range, sent)) = self.next_block() {
                assert_eq!(sent, data(range));
                blocks.push(range);
            }
            blocks
        }
    }

    /// The peer asks for all of `ranges`, and as many as may be are being read
    fn reading(ranges: &[ByteRange]) -> Uploads {
        let mut uploads = Uploads::new();
        uploads.add_all(ranges);
        let started = uploads.start_reads();
        assert_eq!(started, ranges[..ranges.len().min(READS_AHEAD.get())]);
        uploads
    }

    #[test]
    fn blocks_go_out_in_the_order_asked() {
        let ranges = ranges(3);
        let mut uploads = reading(&ranges);
        uploads.read(ranges[1]);
        uploads.read(ranges[2]);
        assert_eq!(uploads.next_block(), None);
        uploads.read(ranges[0]);
        assert_eq!(uploads.next_blocks(), ranges);
    }

    #[test]
    fn a_cancelled_block_lets_the_next_one_go() {
        let ranges = ranges(2);
        let mut uploads = reading(&ranges);
        uploads.read(ranges[1]);
        uploads.cancel(ranges[0]);
        assert_eq!(uploads.next_blocks(), ranges[1..]);
    }

    #[test]
    fn a_failed_read_lets_the_next_one_go() {
        let ranges = ranges(2);
        let mut uploads = reading(&ranges);
        uploads.read(ranges[1]);
        uploads.failed(ranges[0]);
        assert_eq!(uploads.next_blocks(), ranges[1..]);
    }

    #[test]
    fn only_so_many_blocks_are_read_ahead() {
        let ranges = ranges(5);
        let mut uploads = reading(&ranges);
        assert!(!uploads.can_read(READS_AHEAD));
        for range in &ranges[..4] {
            uploads.read(*range);
        }
        assert!(!uploads.can_read(READS_AHEAD));
        assert_eq!(uploads.next_blocks(), ranges[..4]);
        assert!(!uploads.can_read(READS_AHEAD));

        uploads.sent(1);
        assert!(uploads.can_read(READS_AHEAD));
        assert_eq!(uploads.start_reads(), ranges[4..]);
        assert!(!uploads.can_read(READS_AHEAD));
    }

    #[test]
    fn a_cancelled_read_counts_until_the_disk_answers() {
        let ranges = ranges(5);
        let mut uploads = reading(&ranges[..4]);
        for range in &ranges[..4] {
            uploads.cancel(*range);
        }
        uploads.add_all(&ranges[4..]);
        assert!(!uploads.can_read(READS_AHEAD));

        uploads.read(ranges[2]);
        assert!(uploads.can_read(READS_AHEAD));
        assert_eq!(uploads.next_block(), None);
        assert_eq!(uploads.start_reads(), ranges[4..]);
        assert!(!uploads.can_read(READS_AHEAD));
    }

    #[test]
    fn a_block_is_asked_for_once_until_it_is_sent() {
        let ranges = ranges(1);
        let a = ranges[0];
        let mut uploads = Uploads::new();
        uploads.add_all(&[a, a]);
        assert_eq!(uploads.start_reads(), [a]);
        uploads.add_all(&[a]);
        assert_eq!(uploads.start_reads(), []);
        uploads.read(a);
        uploads.add_all(&[a]);
        assert_eq!(uploads.start_reads(), []);
        assert_eq!(uploads.next_blocks(), [a]);
        uploads.add_all(&[a]);
        assert_eq!(uploads.start_reads(), []);

        uploads.sent(1);
        uploads.add_all(&[a]);
        assert_eq!(uploads.start_reads(), [a]);
    }

    #[test]
    fn a_block_cancelled_and_asked_for_again_goes_out_once() {
        let ranges = ranges(4);
        let a = ranges[0];
        let mut uploads = reading(&[a]);
        uploads.cancel(a);
        uploads.add_all(&[a]);
        assert_eq!(uploads.start_reads(), [a]);

        // The first answer is enough, and the other read still counts
        uploads.read(a);
        assert_eq!(uploads.next_blocks(), [a]);
        uploads.add_all(&ranges[1..]);
        assert_eq!(uploads.start_reads(), ranges[1..3]);
        uploads.read(a);
        assert_eq!(uploads.next_block(), None);
        assert_eq!(uploads.start_reads(), ranges[3..]);
    }

    #[test]
    fn a_read_that_nobody_waits_for_does_not_touch_the_block_that_is_read() {
        let ranges = ranges(5);
        let a = ranges[0];
        for late_answer in [Uploads::read, Uploads::failed] {
            let mut uploads = reading(&[a]);
            uploads.cancel(a);
            uploads.add_all(&[a]);
            assert_eq!(uploads.start_reads(), [a]);
            uploads.read(a);
            late_answer(&mut uploads, a);
            assert_eq!(uploads.next_blocks(), [a]);
            uploads.add_all(&ranges[1..]);
            assert_eq!(uploads.start_reads(), ranges[1..4]);
        }
    }

    #[test]
    fn too_many_requests_are_ignored() {
        let ranges = ranges(10_000);
        let mut uploads = Uploads::new();
        uploads.add_all(&ranges);
        let kept: Vec<_> = std::iter::from_fn(|| uploads.start_read()).collect();
        assert_eq!(kept, ranges[..250]);
    }

    #[test]
    fn a_cancel_makes_room_for_another() {
        let ranges = ranges(252);
        let mut uploads = Uploads::new();
        uploads.add_all(&ranges[..250]);
        uploads.cancel(ranges[100]);
        // There is room for the first of these
        uploads.add_all(&ranges[250..]);
        let kept: Vec<_> = std::iter::from_fn(|| uploads.start_read()).collect();
        assert_eq!(kept, [&ranges[..100], &ranges[101..251]].concat());
    }

    #[test]
    fn clear_keeps_only_what_the_session_has() {
        let ranges = ranges(6);
        let mut uploads = reading(&ranges);
        uploads.read(ranges[0]);
        assert_eq!(uploads.next_blocks(), ranges[..1]);
        uploads.read(ranges[1]);
        uploads.read(ranges[2]);
        uploads.next_block();
        // Two are with the session, one is read, one is being read, and two wait
        uploads.clear();
        assert_eq!(uploads.next_block(), None);
        assert_eq!(uploads.start_read(), None);

        // The disk still has one of them
        uploads.read(ranges[3]);
        assert_eq!(uploads.next_block(), None);
        assert_eq!(uploads.sent(2), 2 * LENGTH);
    }

    #[test]
    fn sent_says_how_many_bytes() {
        let geometry = geometry(1000, 1, &[1000]);
        let mut uploads = Uploads::new();
        for length in [100, 20, 3] {
            let range = geometry.check_range(WireRange::new(0, 0, length)).unwrap();
            uploads.add(range, MAX_REQUESTS);
            uploads.start_read();
            uploads.read(range);
        }
        assert_eq!(uploads.next_blocks().len(), 3);
        assert_eq!(uploads.sent(0), 0);
        assert_eq!(uploads.sent(2), 120);
        assert_eq!(uploads.sent(1), 3);
    }
}
