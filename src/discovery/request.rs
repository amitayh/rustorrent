use url::Url;
use url::form_urlencoded::byte_serialize;

use crate::core::{PeerId, Sha1};

#[derive(Debug)]
pub struct AnnounceRequest {
    /// The tracker's URL, which may have a query of its own
    pub announce: Url,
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

impl From<AnnounceRequest> for Url {
    fn from(request: AnnounceRequest) -> Self {
        let mut url = request.announce;
        // The tracker's own query, such as a passkey, goes first
        let mut query = match url.query() {
            Some(own) if !own.is_empty() => format!("{own}&"),
            _ => String::new(),
        };
        // We always ask for the compact list of peers: 6 bytes for each, or 18 with IPv6
        query.push_str(&format!(
            "info_hash={}&peer_id={}&port={}&uploaded={}&downloaded={}&left={}&compact=1",
            url_encode(&request.info_hash.0),
            url_encode(&request.peer_id.0),
            request.port,
            request.uploaded,
            request.downloaded,
            request.left,
        ));
        if let Some(event) = request.event {
            query.push_str("&event=");
            query.push_str(event.into());
        }
        if let Some(id) = &request.tracker_id {
            query.push_str("&trackerid=");
            query.push_str(&url_encode(id));
        }
        url.set_query(Some(&query));
        url
    }
}

/// Percent-encodes `bytes` for a query.
fn url_encode(bytes: &[u8]) -> String {
    // byte_serialize writes a space as "+", which some trackers take literally.
    // A real "+" comes out as "%2B", so every "+" here is a space.
    String::from_iter(byte_serialize(bytes)).replace('+', "%20")
}

#[derive(Debug, Clone, Copy)]
pub enum AnnounceEvent {
    /// The first request to the tracker must include the event key with this value.
    Started,
    /// Must be sent to the tracker if the client is shutting down gracefully.
    Stopped,
}

impl From<AnnounceEvent> for &str {
    fn from(value: AnnounceEvent) -> Self {
        match value {
            AnnounceEvent::Started => "started",
            AnnounceEvent::Stopped => "stopped",
        }
    }
}
