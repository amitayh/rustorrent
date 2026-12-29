//! Announces over HTTP(S).

use std::io;
use std::net::{IpAddr, SocketAddr};

use anyhow::{Error, Result, anyhow, bail};
use url::Url;
use url::form_urlencoded::byte_serialize;

use super::config::TrackerConfig;
use super::request::{AnnounceEvent, AnnounceRequest};
use super::response::{AnnounceResponse, compact_addresses};
use crate::bencoding::Value;
use crate::core::AsyncDecoder;

/// Announces to `tracker`, and returns what it says. The errors leave out its URL,
/// which may hold a passkey. The caller limits the time.
pub async fn announce(
    client: &reqwest::Client,
    tracker: &Url,
    request: &AnnounceRequest,
    config: &TrackerConfig,
) -> Result<AnnounceResponse> {
    let answer = send(client, tracker, request, config).await??;
    AnnounceResponse::try_from(answer)
}

/// [`announce`] for the last time. The tracker owes us no peers for it, so all that
/// matters is that it did not turn it down.
pub async fn announce_stopped(
    client: &reqwest::Client,
    tracker: &Url,
    request: &AnnounceRequest,
    config: &TrackerConfig,
) -> Result<()> {
    let _ = send(client, tracker, request, config).await?;
    Ok(())
}

/// Sends one announce, and returns the answer unless the tracker turned it down.
/// Whether the answer makes sense is the caller's business.
async fn send(
    client: &reqwest::Client,
    tracker: &Url,
    request: &AnnounceRequest,
    config: &TrackerConfig,
) -> Result<io::Result<Value>> {
    let mut response = client
        .get(announce_url(tracker, request))
        .send()
        .await
        .map_err(reqwest::Error::without_url)?;
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)?
    {
        if body.len() + chunk.len() > config.max_answer_bytes.get() {
            bail!(
                "the tracker's answer is over {} bytes",
                config.max_answer_bytes
            );
        }
        body.extend_from_slice(&chunk);
    }
    // Read the body whatever the status: it may say why we were refused
    let answer = Value::decode(&mut body.as_slice()).await;
    if let Some(reason) = answer.as_ref().ok().and_then(failure_reason) {
        bail!("tracker refused the announce with status {status}: {reason}");
    }
    if !status.is_success() {
        bail!("tracker returned status {status}");
    }
    Ok(answer)
}

/// The URL to get: the tracker's own, with the request in its query
fn announce_url(tracker: &Url, request: &AnnounceRequest) -> Url {
    let mut url = tracker.clone();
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

/// Percent-encodes `bytes` for a query.
fn url_encode(bytes: &[u8]) -> String {
    // byte_serialize writes a space as "+", which some trackers take literally.
    // A real "+" comes out as "%2B", so every "+" here is a space.
    String::from_iter(byte_serialize(bytes)).replace('+', "%20")
}

impl From<AnnounceEvent> for &str {
    fn from(value: AnnounceEvent) -> Self {
        match value {
            AnnounceEvent::Started => "started",
            AnnounceEvent::Stopped => "stopped",
        }
    }
}

/// The most characters of a failure reason that we keep.
const MAX_REASON: usize = 200;

/// Why the tracker turned the announce down, if it did.
fn failure_reason(answer: &Value) -> Option<String> {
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

/// Reads a peer from a tracker that answers with a list of dictionaries.
fn listed_address(mut peer: Value) -> Result<SocketAddr> {
    let ip: String = peer.remove_entry("ip")?.try_into()?;
    let port = peer.remove_entry("port")?.try_into()?;
    Ok(SocketAddr::new(ip.parse::<IpAddr>()?.to_canonical(), port))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::time::timeout;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::core::{PeerId, Sha1};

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

    fn request() -> AnnounceRequest {
        AnnounceRequest {
            info_hash: Sha1([1; 20]),
            peer_id: PeerId([b'p'; 20]),
            port: 6881,
            uploaded: 10,
            downloaded: 20,
            left: 100,
            event: None,
            tracker_id: None,
        }
    }

    async fn tracker(response: ResponseTemplate) -> (MockServer, Url) {
        let server = MockServer::start().await;
        let mock = Mock::given(method("GET")).respond_with(response);
        mock.mount(&server).await;
        let url = format!("{}/announce", server.uri()).parse().unwrap();
        (server, url)
    }

    /// How an announce goes with a tracker that answers `body`
    async fn announce_to(body: &[u8], config: &TrackerConfig) -> Result<AnnounceResponse> {
        let (_server, url) = tracker(ResponseTemplate::new(200).set_body_bytes(body)).await;
        announce(&reqwest::Client::new(), &url, &request(), config).await
    }

    /// How a "stopped" goes with a tracker that answers `response`
    async fn say_stopped(response: ResponseTemplate) -> Result<()> {
        let (_server, url) = tracker(response).await;
        let request = AnnounceRequest {
            event: Some(AnnounceEvent::Stopped),
            ..request()
        };
        let config = TrackerConfig::default();
        announce_stopped(&reqwest::Client::new(), &url, &request, &config).await
    }

    #[tokio::test]
    async fn hostile_answers_are_errors() {
        let huge_length = b"d5:peers99999999999999999:".to_vec();
        let deep_nesting = [b"l".repeat(20_000), b"e".repeat(20_000)].concat();
        for hostile in [huge_length, deep_nesting] {
            let result = announce_to(&hostile, &TrackerConfig::default()).await;
            result.expect_err("accepted a hostile answer");
        }
    }

    #[tokio::test]
    async fn an_answer_over_1_mib_is_an_error() {
        // Well formed, so only its size is wrong
        let mut body =
            b"d8:intervali600e5:peers6:\x09\x09\x09\x09\x00\x097:warning1048576:".to_vec();
        body.extend_from_slice(&[b'a'; 1 << 20]);
        body.push(b'e');

        let result = announce_to(&body, &TrackerConfig::default()).await;

        result.expect_err("read all of it");
    }

    #[tokio::test]
    async fn the_config_says_how_long_an_answer_may_be() {
        let body = b"d8:intervali600e5:peers6:\x01\x02\x03\x04\x04\xD2e";
        let limit = |bytes| TrackerConfig {
            max_answer_bytes: NonZeroUsize::new(bytes).unwrap(),
            ..TrackerConfig::default()
        };

        for enough in [body.len(), usize::MAX] {
            let response = announce_to(body, &limit(enough)).await.unwrap();
            assert_eq!(response.peers, vec!["1.2.3.4:1234".parse().unwrap()]);
        }
        let result = announce_to(body, &limit(body.len() - 1)).await;
        result.expect_err("read all of it");
    }

    #[tokio::test]
    async fn gives_up_on_an_endless_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/announce", listener.local_addr().unwrap());
        let url = url.parse().unwrap();
        let endless = tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = connection.read(&mut request).await;
            let _ = connection.write_all(b"HTTP/1.1 200 OK\r\n\r\nl").await;
            let chunk = b"0:".repeat(32 * 1024);
            // Stops early once the client hangs up
            for _ in 0..64 {
                if connection.write_all(&chunk).await.is_err() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        });

        let (client, request) = (reqwest::Client::new(), request());
        let config = TrackerConfig::default();
        let announcing = announce(&client, &url, &request, &config);

        // Long, so that a starved machine passes too
        let result = timeout(Duration::from_secs(10), announcing).await;
        let result = result.expect("still reading the answer");
        result.expect_err("accepted an endless answer");
        endless.abort();
    }

    #[tokio::test]
    async fn stopped_needs_no_peers_in_its_answer() {
        say_stopped(ResponseTemplate::new(200))
            .await
            .expect("an empty answer is enough");
    }

    #[tokio::test]
    async fn the_reason_for_a_refusal_is_in_the_error_whatever_the_status() {
        for status in [200, 403] {
            let body = b"d14:failure reason15:unknown passkeye".as_slice();
            let response = ResponseTemplate::new(status).set_body_bytes(body);

            let error = say_stopped(response).await.expect_err("accepted a refusal");

            let error = format!("{error:#}");
            assert!(error.contains("unknown passkey"), "{error}");
            assert!(error.contains(&status.to_string()), "{error}");
        }
    }

    #[tokio::test]
    async fn an_empty_error_answer_reports_only_the_status() {
        let error = say_stopped(ResponseTemplate::new(418))
            .await
            .expect_err("accepted an error status");

        let error = format!("{error:#}");
        assert!(error.contains("418"), "{error}");
        assert!(!error.contains("incomplete"), "{error}");
    }

    #[tokio::test]
    async fn spaces_in_the_info_hash_are_sent_as_percent_20() {
        let (server, url) = tracker(ResponseTemplate::new(200)).await;
        let mut info_hash = [b' '; 20];
        info_hash[0] = b'+';
        let request = AnnounceRequest {
            info_hash: Sha1(info_hash),
            peer_id: PeerId([b' '; 20]),
            ..request()
        };

        let config = TrackerConfig::default();
        let sent = announce_stopped(&reqwest::Client::new(), &url, &request, &config).await;

        sent.unwrap();
        let requests = server.received_requests().await.unwrap();
        let query = requests[0].url.query().unwrap();
        let spaces = "%20".repeat(19);
        assert!(
            query.starts_with(&format!("info_hash=%2B{spaces}&peer_id=%20{spaces}&port=")),
            "{query}"
        );
    }
}
