//! Finds peers by announcing to the torrent's trackers.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Result, bail};
use log::{error, info, warn};
use tokio::sync::{mpsc, watch};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use url::Url;

use super::request::{AnnounceEvent, AnnounceRequest};
use super::response::{AnnounceResponse, failure_reason};
use super::udp;
use crate::bencoding::Value;
use crate::core::{AsyncDecoder, PeerId, Sha1};
use crate::swarm::stats::Stats;

/// The longest answer we read from a tracker.
const MAX_ANSWER: usize = 1024 * 1024;

/// Trackers that stand in for each other (a "tier" in BEP 12), and what we tell them
/// about ourselves.
#[derive(Debug, Clone)]
pub struct Tier {
    /// In the order to try them. The last one that answered moves to the front.
    urls: Vec<Url>,
    info_hash: Sha1,
    peer_id: PeerId,
    /// Where we listen for peers
    port: u16,
    /// The wait after all of them failed for the first time
    first_retry: Duration,
    /// The delay doubles up to this while all of them fail
    max_retry: Duration,
    /// The longest wait the tracker can ask for
    max_interval: Duration,
    request_timeout: Duration,
    /// How long to wait for a UDP packet before sending it again
    resend: Duration,
    /// The time allowed for "stopped", which holds up shutdown
    stop_timeout: Duration,
}

impl Tier {
    pub fn new(urls: Vec<Url>, info_hash: Sha1, peer_id: PeerId, port: u16) -> Self {
        Self {
            urls,
            info_hash,
            peer_id,
            port,
            first_retry: Duration::from_secs(15),
            max_retry: Duration::from_secs(30 * 60),
            max_interval: Duration::from_secs(3 * 60 * 60),
            request_timeout: Duration::from_secs(15),
            resend: Duration::from_secs(4),
            stop_timeout: Duration::from_secs(5),
        }
    }

    fn request(
        &self,
        url: &Url,
        stats: &watch::Receiver<Stats>,
        event: Option<AnnounceEvent>,
        tracker_id: Option<Vec<u8>>,
    ) -> AnnounceRequest {
        let stats = stats.borrow();
        AnnounceRequest {
            announce: url.clone(),
            info_hash: self.info_hash.clone(),
            peer_id: self.peer_id.clone(),
            port: self.port,
            uploaded: stats.upload.bytes,
            downloaded: stats.download.bytes,
            left: stats.left,
            event,
            tracker_id,
        }
    }
}

/// An announce succeeded, so the tracker at `url` knows of us.
struct Registration {
    url: Url,
    tracker_id: Option<Vec<u8>>,
}

/// Announces to one tracker of `tier` until `stop`: on the interval it asks for. If it
/// fails, the next one is asked at once, and with growing delays when all of them
/// fail. The peers they know go into `found`. On the way out it tells the last tracker
/// that answered, if any did, that we "stopped".
pub async fn announce(
    mut tier: Tier,
    stats: watch::Receiver<Stats>,
    found: mpsc::Sender<SocketAddr>,
    stop: CancellationToken,
) {
    let client = reqwest::Client::new();
    let mut registration = None;
    tokio::select! {
        biased;
        () = stop.cancelled() => {}
        () = keep_announcing(&client, &mut tier, &stats, &found, &mut registration) => {}
    }

    if let Some(Registration { url, tracker_id }) = registration {
        info!("telling the tracker we stopped");
        let request = tier.request(&url, &stats, Some(AnnounceEvent::Stopped), tracker_id);
        if let Err(err) = send_stopped(&client, request, &tier).await {
            error!("failed to tell the tracker we stopped: {err:#}");
        }
    }
}

/// Never returns: it is dropped to stop it, whatever it is waiting for.
async fn keep_announcing(
    client: &reqwest::Client,
    tier: &mut Tier,
    stats: &watch::Receiver<Stats>,
    found: &mpsc::Sender<SocketAddr>,
    registration: &mut Option<Registration>,
) {
    let mut retry = tier.first_retry;
    loop {
        let wait = match ask_in_turn(client, tier, stats, registration).await {
            Some(response) => {
                retry = tier.first_retry;
                for peer in response.peers {
                    // Nobody wants peers any more, but the tracker still wants
                    // to hear from us
                    if found.send(peer).await.is_err() {
                        break;
                    }
                }
                // The tracker may ask for no wait at all, or for one that
                // would silence us for good
                response
                    .interval
                    .min(tier.max_interval)
                    .max(tier.first_retry)
            }
            None => {
                error!("no tracker answered, retrying in {retry:?}");
                let wait = retry;
                retry = retry.saturating_mul(2).min(tier.max_retry);
                wait
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// Announces to one tracker after the other until one answers. That one is asked first
/// the next time.
async fn ask_in_turn(
    client: &reqwest::Client,
    tier: &mut Tier,
    stats: &watch::Receiver<Stats>,
    registration: &mut Option<Registration>,
) -> Option<AnnounceResponse> {
    for index in 0..tier.urls.len() {
        let url = tier.urls[index].clone();
        let known = registration.as_ref().filter(|known| known.url == url);
        // "started" until the tracker has heard it
        let event = match known {
            Some(_) => None,
            None => Some(AnnounceEvent::Started),
        };
        let tracker_id = known.and_then(|known| known.tracker_id.clone());
        let request = tier.request(&url, stats, event, tracker_id.clone());

        // Without the path and the query, which may hold a passkey
        let name = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        info!("announcing to {name}...");
        match send(client, request, tier).await {
            Ok(response) => {
                info!("got {} peers from {name}", response.peers.len());
                if response.skipped_peers > 0 {
                    warn!(
                        "skipped {} unreadable peers from {name}",
                        response.skipped_peers
                    );
                }
                *registration = Some(Registration {
                    url,
                    tracker_id: response.tracker_id.clone().or(tracker_id),
                });
                tier.urls[..=index].rotate_right(1);
                return Some(response);
            }
            Err(err) => error!("announcing to {name} failed: {err:#}"),
        }
    }
    None
}

/// Sends one announce, over the protocol that the URL names.
async fn send(
    client: &reqwest::Client,
    request: AnnounceRequest,
    tier: &Tier,
) -> Result<AnnounceResponse> {
    match Protocol::of(&request) {
        Protocol::Http => send_http(client, request, tier.request_timeout)
            .await
            .and_then(|answer| AnnounceResponse::try_from(answer?)),
        Protocol::Udp => {
            timeout(tier.request_timeout, udp::announce(&request, tier.resend)).await?
        }
    }
}

enum Protocol {
    Http,
    Udp,
}

impl Protocol {
    /// Parsing the torrent left out the trackers with other schemes.
    fn of(request: &AnnounceRequest) -> Self {
        match request.announce.scheme() {
            "udp" => Self::Udp,
            _ => Self::Http,
        }
    }
}

/// Sends the last announce. The tracker owes us no peers for it, so all that
/// matters is that it did not turn it down.
async fn send_stopped(
    client: &reqwest::Client,
    request: AnnounceRequest,
    tier: &Tier,
) -> Result<()> {
    match Protocol::of(&request) {
        Protocol::Http => {
            let _ = send_http(client, request, tier.stop_timeout).await?;
        }
        Protocol::Udp => {
            timeout(tier.stop_timeout, udp::announce(&request, tier.resend)).await??;
        }
    }
    Ok(())
}

/// Sends one announce over HTTP, and returns the answer unless the tracker turned it down.
/// Whether the answer makes sense is the caller's business. The errors leave out
/// the URL, which may hold a passkey.
async fn send_http(
    client: &reqwest::Client,
    request: AnnounceRequest,
    limit: Duration,
) -> Result<io::Result<Value>> {
    let exchange = async {
        let mut response = client
            .get(Url::from(request))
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
            if body.len() + chunk.len() > MAX_ANSWER {
                bail!("the tracker's answer is over {MAX_ANSWER} bytes");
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
    };
    timeout(limit, exchange).await?
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, UdpSocket};
    use tokio::task::JoinHandle;
    use tokio::time::{Instant, sleep};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::core::Encoder;
    use crate::swarm::stats::Traffic;

    const PEER: &str = "1.2.3.4:1234";
    const OTHER_PEER: &str = "5.6.7.8:5678";
    const SHORT: Duration = Duration::from_millis(50);
    /// For what should happen: long, so that a starved machine passes too
    const PATIENCE: Duration = Duration::from_secs(10);

    fn stats(left: u64) -> (watch::Sender<Stats>, watch::Receiver<Stats>) {
        watch::channel(Stats {
            total_pieces: 6,
            completed_pieces: 0,
            connected_peers: 0,
            left,
            download: Traffic {
                bytes: 20,
                ..Traffic::EMPTY
            },
            upload: Traffic {
                bytes: 10,
                ..Traffic::EMPTY
            },
        })
    }

    fn peers(interval: i64) -> ResponseTemplate {
        let response = Value::dictionary()
            .with_entry("interval", Value::Integer(interval))
            .with_entry("tracker id", Value::string("abc"))
            .with_entry(
                "peers",
                Value::String(b"\x01\x02\x03\x04\x04\xD2\x05\x06\x07\x08\x16\x2E".to_vec()),
            );
        let mut body = Vec::new();
        response.encode(&mut body).unwrap();
        ResponseTemplate::new(200).set_body_bytes(body)
    }

    async fn answer(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .respond_with(response)
            .mount(server)
            .await;
    }

    async fn answer_once(server: &MockServer, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .respond_with(response)
            .up_to_n_times(1)
            .mount(server)
            .await;
    }

    fn tracker(server: &MockServer, path: &str) -> Tier {
        let url = Url::parse(&format!("{}{path}", server.uri())).unwrap();
        Tier {
            first_retry: SHORT,
            ..Tier::new(vec![url], Sha1([1; 20]), PeerId([b'p'; 20]), 6881)
        }
    }

    struct Announcing {
        task: JoinHandle<()>,
        found: mpsc::Receiver<SocketAddr>,
        stats: watch::Sender<Stats>,
        stop: CancellationToken,
    }

    impl Announcing {
        fn start(tracker: Tier, left: u64, room: usize) -> Self {
            let (found_tx, found) = mpsc::channel(room);
            let stop = CancellationToken::new();
            let (stats, stats_rx) = self::stats(left);
            let task = tokio::spawn(announce(tracker, stats_rx, found_tx, stop.clone()));
            Self {
                task,
                found,
                stats,
                stop,
            }
        }

        async fn next_peer(&mut self) -> SocketAddr {
            timeout(PATIENCE, self.found.recv())
                .await
                .expect("no peer found")
                .expect("announcer ended")
        }

        async fn stop(self) {
            self.stop.cancel();
            // Below the 10 s that the tests' trackers stall for
            timeout(Duration::from_secs(5), self.task)
                .await
                .expect("announcer did not stop")
                .expect("announcer panicked");
        }
    }

    /// The query of each request so far
    async fn queries(server: &MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .map(|request| request.url.query().unwrap_or_default().to_string())
            .collect()
    }

    async fn wait_for_requests(server: &MockServer, count: usize) -> Vec<String> {
        timeout(PATIENCE, async {
            loop {
                let queries = queries(server).await;
                if queries.len() >= count {
                    return queries;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("too few requests")
    }

    #[tokio::test]
    async fn retries_after_a_server_error() {
        let server = MockServer::start().await;
        answer_once(&server, ResponseTemplate::new(500)).await;
        answer(&server, peers(600)).await;

        let mut announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);

        assert_eq!(announcing.next_peer().await, PEER.parse().unwrap());
        assert_eq!(announcing.next_peer().await, OTHER_PEER.parse().unwrap());
        let queries = queries(&server).await;
        // The first announce failed, so the tracker has not heard "started"
        assert_eq!(queries.len(), 2);
        assert!(queries[0].contains("event=started"), "{queries:?}");
        assert!(queries[1].contains("event=started"), "{queries:?}");
        announcing.stop().await;
    }

    #[tokio::test]
    async fn retries_after_a_request_that_hangs() {
        let server = MockServer::start().await;
        answer_once(&server, peers(600).set_delay(Duration::from_secs(10))).await;
        answer(&server, peers(600)).await;
        let tracker = Tier {
            request_timeout: Duration::from_millis(200),
            ..tracker(&server, "/announce")
        };

        let mut announcing = Announcing::start(tracker, 100, 8);

        assert_eq!(announcing.next_peer().await, PEER.parse().unwrap());
        announcing.stop().await;
    }

    #[tokio::test]
    async fn announces_progress_and_remembers_what_the_tracker_said() {
        let server = MockServer::start().await;
        answer(&server, peers(0)).await;

        // Nobody reads the peers, which is no reason to stop announcing
        let mut announcing = Announcing::start(tracker(&server, "/announce"), 0, 8);
        announcing.found.close();
        let queries = wait_for_requests(&server, 2).await;

        let first = &queries[0];
        assert!(
            first.contains("&uploaded=10&downloaded=20&left=0&compact=1&event=started"),
            "{first}"
        );
        assert!(!first.contains("trackerid"), "{first}");
        let second = &queries[1];
        assert!(!second.contains("event="), "{second}");
        assert!(second.contains("&trackerid=abc"), "{second}");
        announcing.stop().await;
    }

    #[tokio::test]
    async fn an_interval_of_zero_waits_for_the_first_retry_delay() {
        let server = MockServer::start().await;
        answer(&server, peers(0)).await;
        let tracker = Tier {
            first_retry: Duration::from_millis(500),
            ..tracker(&server, "/announce")
        };

        let announcing = Announcing::start(tracker, 100, 8);
        wait_for_requests(&server, 1).await;
        sleep(Duration::from_millis(200)).await;

        assert_eq!(queries(&server).await.len(), 1);
        announcing.stop().await;
    }

    #[tokio::test]
    async fn the_retry_delay_doubles() {
        let server = MockServer::start().await;
        answer(&server, ResponseTemplate::new(500)).await;
        let tracker = Tier {
            first_retry: Duration::from_millis(100),
            ..tracker(&server, "/announce")
        };

        let announcing = Announcing::start(tracker, 100, 8);
        // Announces at 0, 100 and 300 ms, and next at 700 ms
        sleep(Duration::from_millis(500)).await;

        let count = queries(&server).await.len();
        assert!((2..=3).contains(&count), "{count} announces");
        announcing.stop().await;
    }

    #[tokio::test]
    async fn stopping_announces_stopped_even_when_nobody_reads_the_peers() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;

        // Room for one of the two peers, so the announcer waits for more
        let announcing = Announcing::start(tracker(&server, "/announce?passkey=x%2F1"), 100, 1);
        wait_for_requests(&server, 1).await;
        sleep(SHORT).await;
        announcing.stop().await;

        let queries = queries(&server).await;
        assert_eq!(queries.len(), 2, "{queries:?}");
        assert!(queries[1].contains("&event=stopped"), "{queries:?}");
        assert!(queries[1].contains("&trackerid=abc"), "{queries:?}");
        for query in queries {
            assert!(query.starts_with("passkey=x%2F1&info_hash="), "{query}");
        }
    }

    #[tokio::test]
    async fn stopped_is_given_up_on_after_its_timeout() {
        let server = MockServer::start().await;
        answer_once(&server, peers(600)).await;
        answer(&server, peers(600).set_delay(Duration::from_secs(10))).await;
        let tracker = Tier {
            stop_timeout: Duration::from_millis(100),
            ..tracker(&server, "/announce")
        };

        let mut announcing = Announcing::start(tracker, 100, 8);
        announcing.next_peer().await;
        announcing.stop().await;

        assert_eq!(queries(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn stopping_interrupts_a_request_and_says_nothing_to_a_silent_tracker() {
        let server = MockServer::start().await;
        answer(&server, peers(600).set_delay(Duration::from_secs(10))).await;

        let announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);
        wait_for_requests(&server, 1).await;
        announcing.stop().await;

        assert_eq!(queries(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn stopping_interrupts_a_retry_delay() {
        let server = MockServer::start().await;
        answer(&server, ResponseTemplate::new(500)).await;
        let tracker = Tier {
            first_retry: Duration::from_secs(60),
            ..tracker(&server, "/announce")
        };

        let announcing = Announcing::start(tracker, 100, 8);
        wait_for_requests(&server, 1).await;
        sleep(SHORT).await;
        announcing.stop().await;

        assert_eq!(queries(&server).await.len(), 1);
    }

    fn raw(body: &[u8]) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_bytes(body)
    }

    #[tokio::test]
    async fn an_empty_list_of_peers_is_a_success() {
        let server = MockServer::start().await;
        answer(&server, raw(b"d8:intervali600e5:peers0:e")).await;

        let announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);
        wait_for_requests(&server, 1).await;
        sleep(SHORT * 4).await;
        // It waits as long as the tracker asked
        assert_eq!(queries(&server).await.len(), 1);
        announcing.stop().await;

        let queries = queries(&server).await;
        assert_eq!(queries.len(), 2, "{queries:?}");
        assert!(queries[1].contains("event=stopped"), "{queries:?}");
    }

    /// A hostile answer is an error, and the next announce goes ahead.
    async fn assert_retried(hostile: &[u8]) {
        let server = MockServer::start().await;
        answer_once(&server, raw(hostile)).await;
        answer(&server, peers(600)).await;

        let mut announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);

        assert_eq!(announcing.next_peer().await, PEER.parse().unwrap());
        assert_eq!(queries(&server).await.len(), 2);
        announcing.stop().await;
    }

    #[tokio::test]
    async fn retries_after_a_huge_string_length() {
        assert_retried(b"d5:peers99999999999999999:").await;
    }

    #[tokio::test]
    async fn retries_after_deep_nesting() {
        assert_retried(&[b"l".repeat(20_000), b"e".repeat(20_000)].concat()).await;
    }

    #[tokio::test]
    async fn retries_after_an_answer_over_1_mib() {
        // Well formed, so only its size is wrong
        let mut body =
            b"d8:intervali600e5:peers6:\x09\x09\x09\x09\x00\x097:warning1048576:".to_vec();
        body.extend_from_slice(&[b'a'; 1 << 20]);
        body.push(b'e');

        assert_retried(&body).await;
    }

    #[tokio::test]
    async fn gives_up_on_an_endless_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/announce", listener.local_addr().unwrap());
        let url = url.parse().unwrap();
        let tracker = Tier {
            first_retry: SHORT,
            // Longer than we wait for the next announce
            request_timeout: Duration::from_secs(60),
            ..Tier::new(vec![url], Sha1([1; 20]), PeerId([b'p'; 20]), 6881)
        };
        let announcing = Announcing::start(tracker, 100, 8);

        let (mut connection, _) = listener.accept().await.unwrap();
        let endless = tokio::spawn(async move {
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

        // The next announce
        timeout(PATIENCE, listener.accept())
            .await
            .expect("still reading the first answer")
            .unwrap();
        announcing.stop().await;
        endless.abort();
    }

    #[tokio::test]
    async fn bad_peers_and_an_odd_tracker_id_do_not_spoil_the_rest() {
        let server = MockServer::start().await;
        answer(
            &server,
            raw(b"d8:intervali0e5:peersld2:ip11:example.com4:porti1eed2:ip7:1.2.3.44:porti70000eei7e\
                  d2:ip7:1.2.3.44:porti1234eee10:tracker id2:\xff\x00e"),
        )
        .await;

        let mut announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);

        assert_eq!(announcing.next_peer().await, PEER.parse().unwrap());
        let queries = wait_for_requests(&server, 2).await;
        assert!(queries[1].contains("&trackerid=%FF%00"), "{queries:?}");
        announcing.stop().await;
    }

    /// How a "stopped" goes with a tracker that answers `response`
    async fn say_stopped(response: ResponseTemplate) -> Result<()> {
        let server = MockServer::start().await;
        answer(&server, response).await;
        let tier = tracker(&server, "/announce");
        let request = tier.request(
            &tier.urls[0],
            &stats(0).1,
            Some(AnnounceEvent::Stopped),
            None,
        );

        send_stopped(&reqwest::Client::new(), request, &tier).await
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
    async fn stopped_reports_the_progress_at_that_time() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;

        let mut announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);
        announcing.next_peer().await;
        announcing.stats.send_modify(|stats| {
            stats.upload.bytes = 111;
            stats.download.bytes = 222;
            stats.left = 0;
        });
        announcing.stop().await;

        let queries = queries(&server).await;
        assert!(
            queries[1].contains("&uploaded=111&downloaded=222&left=0&"),
            "{queries:?}"
        );
    }

    #[tokio::test]
    async fn a_success_resets_the_retry_delay() {
        let server = MockServer::start().await;
        for _ in 0..3 {
            answer_once(&server, ResponseTemplate::new(500)).await;
        }
        answer_once(&server, peers(0)).await;
        answer(&server, ResponseTemplate::new(500)).await;

        let announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);
        // The first failure after the success
        wait_for_requests(&server, 5).await;
        let failed = Instant::now();
        wait_for_requests(&server, 6).await;

        // Not reset, the delay would be 400 ms
        assert!(failed.elapsed() < SHORT * 5, "{:?}", failed.elapsed());
        announcing.stop().await;
    }

    #[tokio::test]
    async fn the_retry_delay_stops_growing() {
        let server = MockServer::start().await;
        answer(&server, ResponseTemplate::new(500)).await;
        let tracker = Tier {
            max_retry: SHORT * 2,
            ..tracker(&server, "/announce")
        };

        let announcing = Announcing::start(tracker, 100, 8);
        // Capped, the tenth comes after 850 ms. Still doubling, after 25 s
        timeout(Duration::from_secs(5), wait_for_requests(&server, 10))
            .await
            .expect("the delay kept growing");
        announcing.stop().await;
    }

    #[tokio::test]
    async fn waits_for_the_interval_the_tracker_asks_for() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;

        let announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);
        wait_for_requests(&server, 1).await;
        sleep(SHORT * 4).await;

        assert_eq!(queries(&server).await.len(), 1);
        announcing.stop().await;
    }

    #[tokio::test]
    async fn the_interval_has_a_limit() {
        let server = MockServer::start().await;
        answer(&server, peers(i64::MAX)).await;
        let tracker = Tier {
            max_interval: SHORT * 2,
            ..tracker(&server, "/announce")
        };

        let announcing = Announcing::start(tracker, 100, 8);

        wait_for_requests(&server, 2).await;
        announcing.stop().await;
    }

    #[tokio::test]
    async fn keeps_the_tracker_id_when_a_later_answer_leaves_it_out() {
        let server = MockServer::start().await;
        answer_once(&server, peers(0)).await;
        answer(&server, raw(b"d8:intervali0e5:peers0:e")).await;

        let announcing = Announcing::start(tracker(&server, "/announce"), 100, 8);
        let queries = wait_for_requests(&server, 3).await;

        assert!(queries[2].contains("&trackerid=abc"), "{queries:?}");
        announcing.stop().await;
    }

    #[tokio::test]
    async fn spaces_in_the_info_hash_are_sent_as_percent_20() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let url = Url::parse(&format!("{}/announce", server.uri())).unwrap();
        let mut info_hash = [b' '; 20];
        info_hash[0] = b'+';
        let tracker = Tier::new(vec![url], Sha1(info_hash), PeerId([b' '; 20]), 6881);

        let announcing = Announcing::start(tracker, 100, 8);
        let queries = wait_for_requests(&server, 1).await;

        let spaces = "%20".repeat(19);
        assert!(
            queries[0].starts_with(&format!("info_hash=%2B{spaces}&peer_id=%20{spaces}&port=")),
            "{queries:?}"
        );
        announcing.stop().await;
    }

    /// Asks `first`, and then `second`
    fn both(first: &MockServer, second: &MockServer) -> Tier {
        let mut tier = tracker(first, "/announce");
        tier.urls.extend(tracker(second, "/announce").urls);
        tier
    }

    #[tokio::test]
    async fn when_a_tracker_fails_the_next_one_is_asked_at_once_and_stays_first() {
        let (broken, working) = (MockServer::start().await, MockServer::start().await);
        answer(&broken, ResponseTemplate::new(500)).await;
        answer(&working, peers(0)).await;

        let mut announcing = Announcing::start(both(&broken, &working), 100, 100);
        assert_eq!(announcing.next_peer().await, PEER.parse().unwrap());
        wait_for_requests(&working, 3).await;
        announcing.stop().await;

        assert_eq!(queries(&broken).await.len(), 1);
        let queries = queries(&working).await;
        assert!(queries[0].contains("event=started"), "{queries:?}");
        assert!(!queries[1].contains("event="), "{queries:?}");
        let last = queries.last().unwrap();
        assert!(last.contains("event=stopped"), "{queries:?}");
    }

    #[tokio::test]
    async fn a_tracker_that_takes_over_hears_started_and_no_id_of_another() {
        let (first, second) = (MockServer::start().await, MockServer::start().await);
        answer_once(&first, peers(0)).await;
        answer(&first, ResponseTemplate::new(500)).await;
        answer(&second, peers(600)).await;

        let announcing = Announcing::start(both(&first, &second), 100, 100);
        let queries = wait_for_requests(&second, 1).await;
        announcing.stop().await;

        assert!(queries[0].contains("event=started"), "{queries:?}");
        assert!(!queries[0].contains("trackerid"), "{queries:?}");
    }

    #[tokio::test]
    async fn announces_over_udp_and_says_stopped() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let url = format!("udp://{}/announce", socket.local_addr().unwrap());
        let tier = Tier::new(
            vec![url.parse().unwrap()],
            Sha1([1; 20]),
            PeerId([b'p'; 20]),
            6881,
        );
        let (heard_tx, mut heard) = mpsc::unbounded_channel();
        let server = tokio::spawn(async move {
            let mut packet = [0; 200];
            loop {
                let (len, from) = socket.recv_from(&mut packet).await.unwrap();
                // The action and the transaction id
                let mut answer = packet[8..16].to_vec();
                if len == 16 {
                    answer.extend_from_slice(&[7; 8]);
                } else {
                    heard_tx.send(packet[83]).unwrap();
                    answer.extend_from_slice(b"\0\0\x02\x58\0\0\0\0\0\0\0\0");
                    answer.extend_from_slice(b"\x01\x02\x03\x04\x04\xD2");
                }
                socket.send_to(&answer, from).await.unwrap();
            }
        });

        let mut announcing = Announcing::start(tier, 100, 8);
        assert_eq!(announcing.next_peer().await, PEER.parse().unwrap());
        announcing.stop().await;

        assert_eq!(heard.try_recv(), Ok(2), "started");
        assert_eq!(heard.try_recv(), Ok(3), "stopped");
        server.abort();
    }
}
