use std::net::{IpAddr, SocketAddr};
use std::time::Duration;

use anyhow::{Error, Result, anyhow};

use crate::bencoding::Value;

#[derive(Debug, PartialEq)]
pub struct AnnounceResponse {
    /// Interval that the client should wait between sending regular requests to the tracker.
    pub interval: Duration,
    /// A string that the client should send back on its next announcements. If absent and a
    /// previous announce sent a tracker id, do not discard the old value; keep using it.
    pub tracker_id: Option<Vec<u8>>,
    pub peers: Vec<SocketAddr>,
    /// Entries of the peer list that could not be read
    pub skipped_peers: usize,
}

/// The most characters of a failure reason that we keep.
const MAX_REASON: usize = 200;

/// Why the tracker turned the announce down, if it did.
pub fn failure_reason(answer: &Value) -> Option<String> {
    let entries = match answer {
        Value::Dictionary(entries) => entries,
        Value::String(_) | Value::Integer(_) | Value::List(_) => return None,
    };
    entries.get("failure reason").map(|reason| match reason {
        // The tracker's words go into our log: one line, and not a long one
        Value::String(text) => String::from_utf8_lossy(text)
            .chars()
            .take(MAX_REASON)
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect(),
        Value::Integer(_) | Value::List(_) | Value::Dictionary(_) => "(not a text)".to_string(),
    })
}

impl TryFrom<Value> for AnnounceResponse {
    type Error = Error;

    fn try_from(mut value: Value) -> Result<Self> {
        let interval = value.remove_entry("interval")?.try_into()?;
        let tracker_id = match value.try_remove_entry("tracker id")? {
            Some(value) => Some(value.try_into()?),
            None => None,
        };
        let peers6 = value.try_remove_entry("peers6")?;
        let mut skipped_peers = 0;
        let mut peers = match value.try_remove_entry("peers")? {
            Some(Value::String(peers)) => compact_addresses::<4>(&peers)?,
            Some(Value::List(peers)) => peers
                .into_iter()
                .filter_map(|peer| {
                    listed_address(peer)
                        .inspect_err(|_| skipped_peers += 1)
                        .ok()
                })
                .collect(),
            Some(Value::Integer(_) | Value::Dictionary(_)) => {
                return Err(anyhow!("peers are neither a string nor a list"));
            }
            None if peers6.is_some() => Vec::new(),
            None => return Err(anyhow!("the answer has neither peers nor peers6")),
        };
        if let Some(peers6) = peers6 {
            let peers6: Vec<u8> = peers6.try_into()?;
            peers.extend(compact_addresses::<16>(&peers6)?);
        }
        Ok(AnnounceResponse {
            interval,
            tracker_id,
            peers,
            skipped_peers,
        })
    }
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

/// Reads a peer from a tracker that answers with a list of dictionaries.
fn listed_address(mut peer: Value) -> Result<SocketAddr> {
    let ip: String = peer.remove_entry("ip")?.try_into()?;
    let port = peer.remove_entry("port")?.try_into()?;
    Ok(SocketAddr::new(ip.parse::<IpAddr>()?.to_canonical(), port))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `[2600:1702:6aa3:b210::72]:51413` and `[2001:db8::1]:1234`
    const IPV6_PEERS: &[u8; 36] = b"\
        \x26\x00\x17\x02\x6A\xA3\xB2\x10\x00\x00\x00\x00\x00\x00\x00\x72\xC8\xD5\
        \x20\x01\x0D\xB8\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x01\x04\xD2";

    fn without_peers() -> Value {
        Value::dictionary().with_entry("interval", Value::Integer(1800))
    }

    fn response(peers: Value) -> Value {
        without_peers().with_entry("peers", peers)
    }

    #[test]
    fn peer_list() {
        let peer = Value::dictionary()
            .with_entry("ip", Value::string("12.34.56.78"))
            .with_entry("peer id", Value::string("-TR3000-47qm0ov7eav4"))
            .with_entry("port", Value::Integer(51413));
        let body = response(Value::list().with_value(peer))
            .with_entry("complete", Value::Integer(12))
            .with_entry("incomplete", Value::Integer(34))
            .with_entry("tracker id", Value::string("foo"));

        let response = AnnounceResponse::try_from(body).expect("invalid response body");

        assert_eq!(
            response,
            AnnounceResponse {
                interval: Duration::from_secs(1800),
                tracker_id: Some(b"foo".to_vec()),
                peers: vec!["12.34.56.78:51413".parse().unwrap()],
                skipped_peers: 0,
            }
        );
    }

    #[test]
    fn peer_ip_v6() {
        let peer = Value::dictionary()
            .with_entry("ip", Value::string("2600:1702:6aa3:b210::72"))
            .with_entry("port", Value::Integer(51413));

        let response = AnnounceResponse::try_from(response(Value::list().with_value(peer)))
            .expect("invalid response body");

        assert_eq!(
            response.peers,
            vec!["[2600:1702:6aa3:b210::72]:51413".parse().unwrap()]
        );
    }

    #[test]
    fn compact_peers() {
        let peers = Value::String(b"\x01\x02\x03\x04\x04\xD2\x05\x06\x07\x08\x16\x2E".to_vec());

        let response = AnnounceResponse::try_from(response(peers)).expect("invalid response body");

        assert_eq!(
            response.peers,
            vec![
                "1.2.3.4:1234".parse().unwrap(),
                "5.6.7.8:5678".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn truncated_compact_peers_are_rejected() {
        let peers = Value::String(b"\x01\x02\x03\x04\x04".to_vec());

        assert!(AnnounceResponse::try_from(response(peers)).is_err());
    }

    #[test]
    fn compact_ipv6_peers() {
        let body = without_peers().with_entry("peers6", Value::String(IPV6_PEERS.to_vec()));

        let response = AnnounceResponse::try_from(body).expect("invalid response body");

        assert_eq!(
            response.peers,
            vec![
                "[2600:1702:6aa3:b210::72]:51413".parse().unwrap(),
                "[2001:db8::1]:1234".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn ipv6_peers_come_after_the_others() {
        let peers = Value::String(b"\x01\x02\x03\x04\x04\xD2".to_vec());
        let peers6 = Value::String(IPV6_PEERS[..18].to_vec());
        let body = response(peers).with_entry("peers6", peers6);

        let response = AnnounceResponse::try_from(body).expect("invalid response body");

        assert_eq!(
            response.peers,
            vec![
                "1.2.3.4:1234".parse().unwrap(),
                "[2600:1702:6aa3:b210::72]:51413".parse().unwrap(),
            ]
        );
    }

    #[test]
    fn ipv4_peer_in_ipv6_form_is_the_same_as_in_ipv4_form() {
        let mapped = b"\0\0\0\0\0\0\0\0\0\0\xFF\xFF\x01\x02\x03\x04\x04\xD2";
        let compact = without_peers().with_entry("peers6", Value::String(mapped.to_vec()));
        let peer = Value::dictionary()
            .with_entry("ip", Value::string("::ffff:1.2.3.4"))
            .with_entry("port", Value::Integer(1234));
        let listed = response(Value::list().with_value(peer));

        for body in [compact, listed] {
            let response = AnnounceResponse::try_from(body).expect("invalid response body");
            assert_eq!(response.peers, vec!["1.2.3.4:1234".parse().unwrap()]);
        }
    }

    #[test]
    fn an_answer_without_any_peer_list_is_rejected() {
        assert!(AnnounceResponse::try_from(without_peers()).is_err());
    }

    #[test]
    fn malformed_ipv6_peers_are_rejected() {
        let cut = |len| Value::String(IPV6_PEERS[..len].to_vec());
        for peers6 in [cut(1), cut(16), cut(17), cut(35), Value::list()] {
            let body = response(Value::string("")).with_entry("peers6", peers6.clone());
            let result = AnnounceResponse::try_from(body);
            assert!(result.is_err(), "accepted {peers6:?}");
        }
    }

    #[test]
    fn reads_the_failure_reason() {
        let body =
            Value::dictionary().with_entry("failure reason", Value::string("unknown passkey"));

        assert_eq!(failure_reason(&body), Some("unknown passkey".to_string()));
        assert_eq!(failure_reason(&response(Value::list())), None);
    }

    #[test]
    fn bad_peers_are_counted() {
        let bad = Value::dictionary().with_entry("ip", Value::string("example.com"));
        let good = Value::dictionary()
            .with_entry("ip", Value::string("1.2.3.4"))
            .with_entry("port", Value::Integer(1234));
        let peers = Value::list()
            .with_value(bad.clone())
            .with_value(good)
            .with_value(Value::Integer(7))
            .with_value(bad);

        let response = AnnounceResponse::try_from(response(peers)).expect("invalid response body");

        assert_eq!(response.peers, vec!["1.2.3.4:1234".parse().unwrap()]);
        assert_eq!(response.skipped_peers, 3);
    }

    #[test]
    fn a_failure_reason_is_one_short_line() {
        let reason = format!("no\r\nway\t{}", "\n".repeat(1 << 20));
        let body = Value::dictionary().with_entry("failure reason", Value::string(&reason));

        let reason = failure_reason(&body).expect("no reason");

        assert!(reason.starts_with("no  way "), "{reason:?}");
        assert_eq!(reason.chars().count(), 200);
        assert_eq!(reason.lines().count(), 1);
    }

    #[test]
    fn the_error_for_a_big_answer_of_the_wrong_type_is_short() {
        let answer = Value::List(vec![Value::Integer(0); 100_000]);

        let error = AnnounceResponse::try_from(answer).expect_err("accepted a list");

        let error = format!("{error:#}");
        assert!(error.len() < 100, "{} bytes", error.len());
    }
}
