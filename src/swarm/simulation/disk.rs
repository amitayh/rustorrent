//! What the swarm may do and has to do with complete pieces.

use std::collections::{BTreeSet, VecDeque};

use super::{Case, list};
use crate::geometry::PieceIndex;

/// The complete pieces that are not on disk, as the swarm has to see them.
pub struct Disk {
    /// How many pieces it may have at once
    max_at_once: usize,
    /// The first to come is the first to go
    waiting: VecDeque<PieceIndex>,
    /// The pieces that it has not answered for
    writing: BTreeSet<PieceIndex>,
    state: State,
    /// What came up so far
    pub cases: Vec<Case>,
}

enum State {
    Works,
    /// A write failed before the client was told to stop, so nothing else is written
    Failed,
}

impl Disk {
    pub fn new(max_at_once: usize) -> Self {
        Self {
            max_at_once,
            waiting: VecDeque::new(),
            writing: BTreeSet::new(),
            state: State::Works,
            cases: Vec::new(),
        }
    }

    /// All blocks of `piece` have arrived.
    pub fn completed(&mut self, piece: PieceIndex) {
        match self.state {
            State::Works => {
                self.waiting.push_back(piece);
                if !self.has_room() {
                    self.cases.push(Case::StoreWaited);
                }
            }
            State::Failed => {}
        }
    }

    /// The disk has answered for `piece`.
    pub fn answered(&mut self, piece: PieceIndex) {
        assert!(self.writing.remove(&piece), "the disk has no piece {piece}");
    }

    /// Nothing that waits is written any more.
    pub fn give_up(&mut self) {
        self.state = State::Failed;
        self.waiting.clear();
    }

    fn has_room(&self) -> bool {
        self.writing.len() < self.max_at_once
    }

    /// How many pieces are complete, but not on disk
    pub fn len(&self) -> usize {
        self.waiting.len() + self.writing.len()
    }

    /// Whether there is a piece that the end of the client has to wait for
    pub fn is_busy(&self) -> bool {
        match self.state {
            State::Works => self.len() > 0,
            State::Failed => false,
        }
    }

    pub fn check_store(&mut self, piece: PieceIndex) {
        let store = format!("stored piece {piece}");
        assert!(self.has_room(), "{store}: the disk has too many");
        let next = self.waiting.pop_front();
        assert_eq!(next, Some(piece), "{store}: it is not the turn of this one");
        self.writing.insert(piece);
    }

    /// The swarm has done everything it wants to do about an event.
    pub fn check_nothing_is_forgotten(&self) {
        if let Some(piece) = self.waiting.front() {
            assert!(!self.has_room(), "the disk has room for piece {piece}");
        }
    }

    pub fn print(&self) {
        eprintln!("being stored: {}", list(self.writing.iter()));
        eprintln!("wait for the disk: {}", list(self.waiting.iter()));
    }
}
