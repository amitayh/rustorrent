use crate::core::{PeerId, Sha1};
use crate::swarm::event::{AnnounceEvent, TrackerToken};

#[derive(Debug)]
pub struct AnnounceRequest {
    pub info_hash: Sha1,
    pub peer_id: PeerId,
    /// The port number that the client is listening on.
    pub port: u16,
    /// The total amount uploaded (since the client sent the 'started' event to the tracker).
    pub uploaded: u64,
    /// The total amount downloaded (since the client sent the 'started' event to the tracker).
    pub downloaded: u64,
    /// The number of bytes needed to download to be 100% complete and get all the included files
    /// in the torrent.
    pub left: u64,
    pub event: Option<AnnounceEvent>,
    /// The "tracker id" of the protocol
    pub token: Option<TrackerToken>,
}
