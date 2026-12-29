use crate::core::{PeerId, Sha1};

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
    pub tracker_id: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy)]
pub enum AnnounceEvent {
    /// The first request to the tracker must include the event key with this value.
    Started,
    /// Must be sent to the tracker if the client is shutting down gracefully.
    Stopped,
}
