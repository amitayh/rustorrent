//! How the swarm stops, one step after the other.

use std::collections::BTreeSet;
use std::mem;

use super::Swarm;
use super::event::{Command, StoreError, TrackerId};

/// How far we are with stopping. What a step waits for has to be over before the next
/// one starts.
pub enum Shutdown {
    /// We have not begun to stop
    Running,
    /// Waits for the end of every connection, every announce and the search. Before that,
    /// blocks and answers that were on their way can still arrive.
    Ending {
        /// What the client ends with
        result: Result<(), StoreError>,
        /// The trackers whose answer this waits for
        unanswered: BTreeSet<TrackerId>,
    },
    /// Waits for the disk, which has complete pieces to write
    Storing { result: Result<(), StoreError> },
    /// Waits for the trackers, which hear that we stopped
    Telling {
        result: Result<(), StoreError>,
        unanswered: BTreeSet<TrackerId>,
    },
    /// [`Command::Finish`] has been returned
    Finished,
}

impl Shutdown {
    pub fn is_running(&self) -> bool {
        match self {
            Self::Running => true,
            Self::Ending { .. } | Self::Storing { .. } | Self::Telling { .. } | Self::Finished => {
                false
            }
        }
    }

    pub fn is_finished(&self) -> bool {
        match self {
            Self::Finished => true,
            Self::Running | Self::Ending { .. } | Self::Storing { .. } | Self::Telling { .. } => {
                false
            }
        }
    }

    /// The announce to `tracker` is over, whether or not it succeeded.
    pub fn answered(&mut self, tracker: TrackerId) {
        match self {
            Self::Ending { unanswered, .. } | Self::Telling { unanswered, .. } => {
                unanswered.remove(&tracker);
            }
            Self::Running | Self::Storing { .. } | Self::Finished => {}
        }
    }
}

impl Swarm {
    /// Begins to stop. Changes nothing if we have done so before.
    pub(super) fn stop(&mut self, commands: &mut Vec<Command>) {
        if self.shutdown.is_running() {
            self.begin_stopping(Ok(()), commands);
        }
    }

    /// Ends the client, if it isn't stopping already.
    pub(super) fn store_failed(&mut self, error: StoreError, commands: &mut Vec<Command>) {
        self.downloading.store_failed();
        match &mut self.shutdown {
            Shutdown::Running => {
                // The disk may take forever for the other pieces
                self.downloading.give_up_stores();
                self.begin_stopping(Err(error), commands);
            }
            Shutdown::Ending { result, .. }
            | Shutdown::Storing { result }
            | Shutdown::Telling { result, .. } => {
                if result.is_ok() {
                    *result = Err(error);
                }
            }
            Shutdown::Finished => {}
        }
    }

    /// Takes the first step, from [`Shutdown::Running`].
    fn begin_stopping(&mut self, result: Result<(), StoreError>, commands: &mut Vec<Command>) {
        let unanswered = self.finder.announcing();
        self.shutdown = Shutdown::Ending { result, unanswered };
        self.connections.close(commands);
        self.peers.hang_up_on_all(commands);
        commands.push(Command::StopDiscovery);
    }

    /// Takes as many steps as it can: some have nothing to wait for.
    pub(super) fn go_on_stopping(&mut self, commands: &mut Vec<Command>) {
        loop {
            // `Finished` only fills the gap while an arm runs. Each arm says what comes next,
            // also when the step is not over.
            self.shutdown = match mem::replace(&mut self.shutdown, Shutdown::Finished) {
                Shutdown::Ending { result, unanswered }
                    if unanswered.is_empty() && self.has_ended() =>
                {
                    Shutdown::Storing { result }
                }
                Shutdown::Storing { result } if !self.downloading.is_storing() => {
                    let unanswered = self.tell_trackers(commands);
                    Shutdown::Telling { result, unanswered }
                }
                Shutdown::Telling { result, unanswered } if unanswered.is_empty() => {
                    commands.push(Command::Publish(self.stats()));
                    commands.push(Command::Finish(result));
                    Shutdown::Finished
                }
                waiting @ (Shutdown::Running
                | Shutdown::Ending { .. }
                | Shutdown::Storing { .. }
                | Shutdown::Telling { .. }
                | Shutdown::Finished) => {
                    self.shutdown = waiting;
                    return;
                }
            };
        }
    }

    /// Whether every connection and the search are over, which [`Shutdown::Ending`] waits
    /// for besides the announces
    fn has_ended(&self) -> bool {
        self.connections.is_empty() && !self.finder.is_searching()
    }

    /// Tells all trackers that know us, at once, and returns them.
    fn tell_trackers(&mut self, commands: &mut Vec<Command>) -> BTreeSet<TrackerId> {
        let due = self.finder.last_announces();
        let told = due.iter().map(|due| due.tracker).collect();
        self.announce_to(due, self.config.announcing.stop_timeout, commands);
        told
    }
}
