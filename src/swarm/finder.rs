//! How the swarm looks for peers: when it asks the trackers, and when it searches the DHT.

use std::collections::BTreeSet;
use std::time::Duration;

use log::info;
use tokio::time::Instant;

use super::PeerSources;
use super::config::{AnnounceConfig, SearchConfig};
use super::event::{AnnounceEvent, Command, TrackerId, TrackerToken};
use super::search_waits::SearchWaits;
use super::stats::Phase;
use super::tracker_group::{DueAnnounce, TrackerGroup};
use crate::metainfo::Visibility;

/// Where we look for peers, and when.
pub struct Finder {
    tracker_groups: Vec<TrackerGroup>,
    /// `None` if we don't search the DHT
    search_waits: Option<SearchWaits>,
}

impl Finder {
    pub fn new(
        sources: PeerSources,
        announcing: &AnnounceConfig,
        searching: &SearchConfig,
    ) -> Self {
        let tracker_groups = sources.tracker_groups.into_iter();
        Self {
            tracker_groups: tracker_groups
                .map(|trackers| TrackerGroup::new(trackers, announcing))
                .collect(),
            search_waits: match sources.visibility {
                Visibility::Public => Some(SearchWaits::new(searching)),
                Visibility::Private => {
                    info!("the torrent is private, so it stays off the DHT");
                    None
                }
            },
        }
    }

    /// The announces to make now. Each is in progress until `answered` or `failed`.
    pub fn announce(&mut self, now: Instant) -> Vec<DueAnnounce> {
        let groups = self.tracker_groups.iter_mut();
        groups.filter_map(|group| group.announce(now)).collect()
    }

    /// Changes nothing if nobody waits for `tracker`, because the answer is late.
    pub fn answered(
        &mut self,
        now: Instant,
        tracker: TrackerId,
        interval: Duration,
        token: Option<TrackerToken>,
    ) {
        if let Some(group) = self.announcing_to(tracker) {
            group.answered(now, interval, token);
        }
    }

    /// Changes nothing if nobody waits for `tracker`, because the failure is late.
    pub fn failed(&mut self, now: Instant, tracker: TrackerId) {
        if let Some(group) = self.announcing_to(tracker) {
            group.failed(now);
        }
    }

    /// The group that waits for `tracker` to answer
    fn announcing_to(&mut self, tracker: TrackerId) -> Option<&mut TrackerGroup> {
        let mut groups = self.tracker_groups.iter_mut();
        groups.find(|group| group.announcing() == Some(tracker))
    }

    /// The trackers of the announces in progress
    pub fn announcing(&self) -> BTreeSet<TrackerId> {
        let groups = self.tracker_groups.iter();
        groups.filter_map(TrackerGroup::announcing).collect()
    }

    /// What to tell the trackers that know us when we stop: "stopped", to all at once
    pub fn last_announces(&self) -> Vec<DueAnnounce> {
        let groups = self.tracker_groups.iter();
        let registered = groups.flat_map(TrackerGroup::registered);
        registered
            .map(|(tracker, token)| DueAnnounce {
                tracker,
                event: Some(AnnounceEvent::Stopped),
                token: token.cloned(),
            })
            .collect()
    }

    /// Searches the DHT if that is due. Has to be called at every tick, because the waits
    /// go by who is connected meanwhile.
    pub fn search(
        &mut self,
        now: Instant,
        connected_peers: usize,
        phase: Phase,
        commands: &mut Vec<Command>,
    ) {
        if let Some(waits) = &mut self.search_waits
            && waits.is_due(now, connected_peers, phase)
        {
            waits.begin(connected_peers);
            commands.push(Command::SearchDht);
        }
    }

    pub fn search_ended(&mut self, now: Instant) {
        if let Some(waits) = &mut self.search_waits {
            waits.ended(now);
        }
    }

    pub fn is_searching(&self) -> bool {
        let waits = self.search_waits.as_ref();
        waits.is_some_and(SearchWaits::is_searching)
    }
}
