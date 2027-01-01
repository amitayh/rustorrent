//! What the swarm may do and has to do once the client has to end.

use std::collections::BTreeSet;
use std::mem;
use std::time::Duration;

use super::{Case, Publishing, Rules, Search, Turn};
use crate::swarm::event::{Announce, AnnounceEvent, Progress, SessionId, StoreError, TrackerId};

/// Another one than by default, so that nobody can take it for the time of other announces
pub const STOP_TIMEOUT: Duration = Duration::from_secs(4);

/// How far the client is with stopping, as the swarm has to see it.
pub struct Stopping {
    stage: Stage,
    /// The connections that have to be hung up on at this event
    to_hang_up: BTreeSet<SessionId>,
    /// Everybody who heard that we stopped
    told: BTreeSet<TrackerId>,
    /// Those of `told` that have not answered
    pub telling: BTreeSet<TrackerId>,
    /// What the client has to end with
    result: Result<(), StoreError>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Running,
    /// The announces and the search in progress have to be stopped at this event
    Begins,
    /// What went on before has to end, and then the trackers have to be told
    Stopping,
    Finished,
}

impl Stopping {
    pub fn new() -> Self {
        Self {
            stage: Stage::Running,
            to_hang_up: BTreeSet::new(),
            told: BTreeSet::new(),
            telling: BTreeSet::new(),
            result: Ok(()),
        }
    }

    pub fn is_running(&self) -> bool {
        self.stage == Stage::Running
    }

    pub fn is_finished(&self) -> bool {
        self.stage == Stage::Finished
    }

    pub fn print(&self) {
        eprintln!("{:?}, ends with {:?}", self.stage, self.result);
        eprintln!("told {:?}, and waits for {:?}", self.told, self.telling);
    }
}

impl Rules {
    /// The client was told to stop.
    pub fn observe_stop(&mut self) {
        let is_complete = self.have.len() == self.geometry.total_pieces();
        if self.stopping.is_running() && !is_complete {
            self.cases.push(Case::StoppedHalfway);
        }
        self.begin_to_stop();
    }

    pub fn observe_failed_store(&mut self, error: &StoreError) {
        self.disk.answered(error.piece);
        if self.stopping.is_running() {
            self.disk.give_up();
            self.cases.push(Case::StoreFailed);
        } else {
            self.cases.push(Case::StoreFailedWhileStopping);
        }
        if self.stopping.result.is_ok() {
            self.stopping.result = Err(error.clone());
        }
        self.begin_to_stop();
    }

    fn begin_to_stop(&mut self) {
        if !self.stopping.is_running() {
            return;
        }
        self.stopping.stage = Stage::Begins;
        let connecting = self.places.connecting().map(|(id, _)| id);
        let sessions = self.suppliers.keys().copied();
        let open = sessions.filter(|id| !self.hung_up.contains(id));
        self.stopping.to_hang_up = connecting.chain(open).collect();
        self.places.close();
    }

    /// Nobody may be announced to and nothing may be searched, but what goes on already
    /// still has to end.
    pub fn end_waits(&mut self) {
        for group in &mut self.tracker_groups {
            match group.turn {
                Turn::Announcing(_) => {}
                Turn::Announce | Turn::Wait { .. } | Turn::Over => group.turn = Turn::Over,
            }
        }
        match self.search {
            Search::InProgress => {}
            Search::Never | Search::Due | Search::Wait { .. } => self.search = Search::Never,
        }
    }

    /// What the trackers have to wait for, if anything
    fn unfinished(&self) -> Option<&'static str> {
        let mut turns = self.tracker_groups.iter().map(|group| group.turn);
        if self.places.connecting().next().is_some() || !self.suppliers.is_empty() {
            Some("a connection")
        } else if turns.any(|turn| matches!(turn, Turn::Announcing(_))) {
            Some("an announce")
        } else if self.is_searching() {
            Some("the search")
        } else if self.disk.is_busy() {
            Some("the disk")
        } else {
            None
        }
    }

    /// Returns whether it is up to the stop that we hung up.
    pub fn check_last_hang_up(&mut self, id: SessionId) -> bool {
        self.stopping.to_hang_up.remove(&id)
    }

    pub fn check_stop_discovery(&mut self) {
        let stage = mem::replace(&mut self.stopping.stage, Stage::Stopping);
        assert_eq!(stage, Stage::Begins, "stopped discovery");
    }

    /// An announce after the client was told to stop.
    pub fn check_last_announce(&mut self, announce: Announce) {
        let Announce {
            tracker,
            event,
            progress,
            token,
            timeout,
        } = announce;
        let last = format!("the last announce to {tracker:?}");
        assert_eq!(event, Some(AnnounceEvent::Stopped), "{last}");
        assert_eq!(self.unfinished(), None, "{last} did not wait");
        let known = &self.group_of(tracker).answered;
        let expected = known.get(&tracker);
        let expected = expected.unwrap_or_else(|| panic!("{last}: it never answered"));
        assert_eq!(token, *expected, "{last}");
        assert!(self.stopping.told.insert(tracker), "{last} came twice");
        self.stopping.telling.insert(tracker);

        let Progress {
            uploaded,
            downloaded,
            left,
        } = progress;
        assert_eq!(uploaded, self.customers.uploaded(), "{last}");
        assert_eq!(downloaded, self.downloaded, "{last}");
        assert_eq!(left, self.missing_bytes(), "{last}");
        assert_eq!(timeout, STOP_TIMEOUT, "{last}");
    }

    /// How much is not on disk
    fn missing_bytes(&self) -> u64 {
        let pieces = self.geometry.pieces();
        let missing = pieces.filter(|piece| !self.have.contains(*piece));
        missing
            .map(|piece| self.geometry.piece_size(piece) as u64)
            .sum()
    }

    pub fn check_finish(&mut self, result: Result<(), StoreError>) {
        assert_eq!(self.unfinished(), None, "the end did not wait");
        let telling = &self.stopping.telling;
        assert!(telling.is_empty(), "{telling:?} have not answered");
        assert_eq!(self.untold(), None, "it was not told");
        assert_eq!(result, self.stopping.result);
        self.stopping.stage = Stage::Finished;
        self.publishing = Publishing::Due;
    }

    /// A tracker that has answered, but has not heard that we stopped
    fn untold(&self) -> Option<TrackerId> {
        let groups = self.tracker_groups.iter();
        let mut known = groups.flat_map(|group| group.answered.keys().copied());
        known.find(|tracker| !self.stopping.told.contains(tracker))
    }

    /// The swarm has done everything it wants to do about an event.
    pub fn check_stop_goes_on(&self) {
        let to_hang_up = &self.stopping.to_hang_up;
        assert!(to_hang_up.is_empty(), "{to_hang_up:?} were not hung up on");
        match self.stopping.stage {
            Stage::Running | Stage::Finished => {}
            Stage::Begins => panic!("discovery goes on"),
            Stage::Stopping => {
                if self.unfinished().is_none() {
                    assert_eq!(self.untold(), None, "it was not told");
                    let telling = &self.stopping.telling;
                    assert!(!telling.is_empty(), "there is nothing left to wait for");
                }
            }
        }
    }
}
