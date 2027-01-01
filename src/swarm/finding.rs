//! How the swarm looks for peers: when it asks the trackers, and when it searches the DHT.

use std::time::Duration;

use tokio::time::Instant;

use super::Swarm;
use super::event::{Announce, Command, Progress, TrackerId};
use super::tracker_group::{DueAnnounce, TrackerGroup};

impl Swarm {
    /// Announces to the trackers that are due.
    pub(super) fn announce(&mut self, now: Instant, commands: &mut Vec<Command>) {
        if !self.shutdown.is_running() {
            return;
        }
        let groups = self.tracker_groups.iter_mut();
        let due = groups.filter_map(|group| group.announce(now)).collect();
        self.announce_to(due, self.config.announcing.timeout, commands);
    }

    /// Announces to each tracker in `due`.
    pub(super) fn announce_to(
        &self,
        due: Vec<DueAnnounce>,
        timeout: Duration,
        commands: &mut Vec<Command>,
    ) {
        if due.is_empty() {
            return;
        }
        let progress = Progress::from(&self.stats());
        commands.extend(due.into_iter().map(|due| {
            let DueAnnounce {
                tracker,
                event,
                token,
            } = due;
            Command::Announce(Announce {
                tracker,
                event,
                progress,
                token,
                timeout,
            })
        }));
    }

    pub(super) fn announce_failed(
        &mut self,
        now: Instant,
        tracker: TrackerId,
        commands: &mut Vec<Command>,
    ) {
        self.shutdown.answered(tracker);
        // Otherwise the group would say in the log when it tries again
        if self.shutdown.is_running()
            && let Some(group) = self.announcing_to(tracker)
        {
            group.failed(now);
        }
        // The next tracker may be due at once
        self.announce(now, commands);
    }

    /// The group that waits for `tracker` to answer. If the answer is late, none does.
    pub(super) fn announcing_to(&mut self, tracker: TrackerId) -> Option<&mut TrackerGroup> {
        let mut groups = self.tracker_groups.iter_mut();
        groups.find(|group| group.announcing() == Some(tracker))
    }

    /// Searches the DHT if that is due. Has to be called at every tick, because the waits
    /// go by who is connected meanwhile.
    pub(super) fn search(&mut self, now: Instant, commands: &mut Vec<Command>) {
        if !self.shutdown.is_running() {
            return;
        }
        let (connected_peers, phase) = (self.peers.len(), self.phase());
        if let Some(waits) = &mut self.search_waits
            && waits.is_due(now, connected_peers, phase)
        {
            waits.begin(connected_peers);
            commands.push(Command::SearchDht);
        }
    }
}
