use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Result, anyhow};

use crate::swarm::event::TrackerToken;

#[derive(Debug, Default, PartialEq)]
pub struct AnnounceResponse {
    /// Interval that the client should wait between sending regular requests to the tracker.
    pub interval: Duration,
    /// The "tracker id" of the protocol: a string that the client should send back on its next
    /// announcements. If absent and a previous announce sent a tracker id, do not discard the
    /// old value; keep using it.
    pub token: Option<TrackerToken>,
    pub peers: Vec<SocketAddr>,
    /// Entries of the peer list that could not be read
    pub skipped_peers: usize,
}

/// Reads a compact list. Each peer is an address of `IP_LEN` bytes, 4 for IPv4 and 16
/// for IPv6, and then a port, in network byte order.
pub fn compact_addresses<const IP_LEN: usize>(list: &[u8]) -> Result<Vec<SocketAddr>>
where
    IpAddr: From<[u8; IP_LEN]>,
{
    let peer_len = IP_LEN + 2;
    list.chunks(peer_len)
        .map(|peer| match peer.split_first_chunk() {
            Some((ip, &[high, low])) => {
                let port = u16::from_be_bytes([high, low]);
                // `::ffff:1.2.3.4` is the same peer as `1.2.3.4`
                Ok(SocketAddr::new(IpAddr::from(*ip).to_canonical(), port))
            }
            _ => Err(anyhow!(
                "compact peers of {} bytes, which is not a multiple of {peer_len}",
                list.len()
            )),
        })
        .collect()
}

/// The most characters of a tracker's message that we keep
const MAX_MESSAGE: usize = 200;

/// A tracker's message, for our log: one line, and not a long one.
pub fn one_line(message: &[u8]) -> String {
    String::from_utf8_lossy(message)
        .chars()
        .take(MAX_MESSAGE)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
