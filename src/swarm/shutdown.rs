//! How the swarm stops, one step after the other.

use std::collections::BTreeSet;
use std::mem;

use super::Swarm;
use super::event::{AnnounceEvent, Command, StoreError, TrackerId};
use super::search_waits::SearchWaits;
use super::tracker_group::{DueAnnounce, TrackerGroup};

/// How far we are with stopping.
pub struct Shutdown {
    step: Step,
    /// What the client ends with
    result: Result<(), StoreError>,
    /// The trackers whose answer this step waits for
    unanswered: BTreeSet<TrackerId>,
}

/// What a step waits for has to be over before the next one starts.
enum Step {
    Running,
    /// The end of every connection, every announce and the search. Before that, blocks and
    /// answers that were on their way can still arrive.
    Ending,
    /// The disk, which has complete pieces to write
    Storing,
    /// The trackers, which hear that we stopped
    Telling,
    Finished,
}

impl Shutdown {
    pub fn new() -> Self {
        Self {
            step: Step::Running,
            result: Ok(()),
            unanswered: BTreeSet::new(),
        }
    }

    /// Whether we have not begun to stop
    pub fn is_running(&self) -> bool {
        match self.step {
            Step::Running => true,
            Step::Ending | Step::Storing | Step::Telling | Step::Finished => false,
        }
    }

    /// Whether [`Command::Finish`] has been returned
    pub fn is_finished(&self) -> bool {
        match self.step {
            Step::Finished => true,
            Step::Running | Step::Ending | Step::Storing | Step::Telling => false,
        }
    }

    /// The announce to `tracker` is over, whether or not it succeeded.
    pub fn answered(&mut self, tracker: TrackerId) {
        self.unanswered.remove(&tracker);
    }
}

impl Swarm {
    /// Begins to stop. Changes nothing if we have done so before.
    pub(super) fn stop(&mut self, commands: &mut Vec<Command>) {
        if !self.shutdown.is_running() {
            return;
        }
        self.shutdown.step = Step::Ending;
        let groups = self.tracker_groups.iter();
        self.shutdown.unanswered = groups.filter_map(TrackerGroup::announcing).collect();
        self.hang_up_on_all(commands);
        commands.push(Command::StopDiscovery);
    }

    /// Ends the client, if it isn't stopping already.
    pub(super) fn store_failed(&mut self, error: StoreError, commands: &mut Vec<Command>) {
        self.stores.ended();
        if self.shutdown.is_running() {
            // The disk may take forever for the other pieces
            self.stores.give_up();
        }
        if self.shutdown.result.is_ok() {
            self.shutdown.result = Err(error);
        }
        self.stop(commands);
    }

    /// Takes as many steps as it can: some have nothing to wait for.
    pub(super) fn go_on_stopping(&mut self, commands: &mut Vec<Command>) {
        loop {
            self.shutdown.step = match self.shutdown.step {
                Step::Ending if self.has_ended() => Step::Storing,
                Step::Storing if !self.stores.is_busy() => {
                    self.tell_trackers(commands);
                    Step::Telling
                }
                Step::Telling if self.shutdown.unanswered.is_empty() => {
                    let result = mem::replace(&mut self.shutdown.result, Ok(()));
                    commands.push(Command::Publish(self.stats()));
                    commands.push(Command::Finish(result));
                    Step::Finished
                }
                Step::Running | Step::Ending | Step::Storing | Step::Telling | Step::Finished => {
                    return;
                }
            };
        }
    }

    /// Whether everything is over that [`Step::Ending`] waits for
    fn has_ended(&self) -> bool {
        let searching = self.search_waits.as_ref();
        self.connections.len() == 0
            && self.peers.is_empty()
            && self.shutdown.unanswered.is_empty()
            && !searching.is_some_and(SearchWaits::is_searching)
    }

    /// Tells all trackers that know us, at once.
    fn tell_trackers(&mut self, commands: &mut Vec<Command>) {
        let groups = self.tracker_groups.iter();
        let registered = groups.flat_map(TrackerGroup::registered);
        let due: Vec<_> = registered
            .map(|(tracker, token)| DueAnnounce {
                tracker,
                event: Some(AnnounceEvent::Stopped),
                token: token.cloned(),
            })
            .collect();
        self.shutdown.unanswered = due.iter().map(|due| due.tracker).collect();
        self.announce_to(due, self.config.announcing.stop_timeout, commands);
    }
}
