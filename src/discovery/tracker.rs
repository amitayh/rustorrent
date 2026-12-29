//! Finds peers by announcing to the torrent's tracker.

use std::io;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::time::Duration;

use anyhow::{Result, bail};
use log::{error, info, warn};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::config::TrackerConfig;
use super::request::{AnnounceEvent, AnnounceRequest};
use super::response::{AnnounceResponse, failure_reason};
use crate::bencoding::Value;
use crate::core::{AsyncDecoder, PeerId, Sha1};
use crate::swarm::stats::Stats;

/// A torrent's tracker, and what we tell it about ourselves.
#[derive(Debug, Clone)]
pub struct Tracker {
    url: Url,
    info_hash: Sha1,
    peer_id: PeerId,
    /// Where we listen for peers
    port: u16,
    config: TrackerConfig,
}

impl Tracker {
    pub fn new(
        url: Url,
        info_hash: Sha1,
        peer_id: PeerId,
        port: u16,
        config: TrackerConfig,
    ) -> Self {
        Self {
            url,
            info_hash,
            peer_id,
            port,
            config,
        }
    }

    fn request(
        &self,
        stats: &watch::Receiver<Stats>,
        event: Option<AnnounceEvent>,
        tracker_id: Option<Vec<u8>>,
    ) -> AnnounceRequest {
        let stats = stats.borrow();
        AnnounceRequest {
            announce: self.url.clone(),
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

/// An announce succeeded, so the tracker knows of us.
struct Registration {
    tracker_id: Option<Vec<u8>>,
}

/// Announces to `tracker` until `stop`: on the interval it asks for, and with
/// growing delays while it fails. The peers it knows go into `found`. On the way
/// out it tells the tracker that we "stopped", if the tracker ever answered.
pub async fn announce(
    tracker: Tracker,
    stats: watch::Receiver<Stats>,
    found: mpsc::Sender<SocketAddr>,
    stop: CancellationToken,
) {
    let client = reqwest::Client::new();
    let mut registration = None;
    tokio::select! {
        biased;
        () = stop.cancelled() => {}
        () = keep_announcing(&client, &tracker, &stats, &found, &mut registration) => {}
    }

    if let Some(Registration { tracker_id }) = registration {
        info!("telling the tracker we stopped");
        let request = tracker.request(&stats, Some(AnnounceEvent::Stopped), tracker_id);
        if let Err(err) = send_stopped(&client, request, &tracker.config).await {
            error!("failed to tell the tracker we stopped: {err:#}");
        }
    }
}

/// Never returns: it is dropped to stop it, whatever it is waiting for.
async fn keep_announcing(
    client: &reqwest::Client,
    tracker: &Tracker,
    stats: &watch::Receiver<Stats>,
    found: &mpsc::Sender<SocketAddr>,
    registration: &mut Option<Registration>,
) {
    let config = &tracker.config;
    let mut retry = config.first_retry;
    loop {
        // "started" until the tracker has heard it
        let event = match registration {
            Some(_) => None,
            None => Some(AnnounceEvent::Started),
        };
        let tracker_id = registration
            .as_ref()
            .and_then(|known| known.tracker_id.clone());
        let request = tracker.request(stats, event, tracker_id.clone());

        info!("announcing to the tracker...");
        let limit = config.max_answer_bytes;
        let answer = send(client, request, config.request_timeout, limit)
            .await
            .and_then(|answer| AnnounceResponse::try_from(answer?));
        let wait = match answer {
            Ok(response) => {
                info!("got {} peers from the tracker", response.peers.len());
                if response.skipped_peers > 0 {
                    warn!(
                        "skipped {} unreadable peers from the tracker",
                        response.skipped_peers
                    );
                }
                *registration = Some(Registration {
                    tracker_id: response.tracker_id.or(tracker_id),
                });
                retry = config.first_retry;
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
                    .min(config.max_interval)
                    .max(config.first_retry)
            }
            Err(err) => {
                error!("announce failed, retrying in {retry:?}: {err:#}");
                let wait = retry;
                retry = retry
                    .saturating_mul(2)
                    .min(config.max_retry)
                    .max(config.first_retry);
                wait
            }
        };
        tokio::time::sleep(wait).await;
    }
}

/// Sends the last announce. The tracker owes us no peers for it, so all that
/// matters is that it did not turn it down.
async fn send_stopped(
    client: &reqwest::Client,
    request: AnnounceRequest,
    config: &TrackerConfig,
) -> Result<()> {
    let limit = config.max_answer_bytes;
    let _ = send(client, request, config.stop_timeout, limit).await?;
    Ok(())
}

/// Sends one announce, and returns the answer unless the tracker turned it down.
/// Whether the answer makes sense is the caller's business. The errors leave out
/// the URL, which may hold a passkey.
async fn send(
    client: &reqwest::Client,
    request: AnnounceRequest,
    timeout: Duration,
    max_answer_bytes: NonZeroUsize,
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
            if body.len() + chunk.len() > max_answer_bytes.get() {
                bail!("the tracker's answer is over {max_answer_bytes} bytes");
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
    tokio::time::timeout(timeout, exchange).await?
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio::time::{Instant, sleep, timeout};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::core::Encoder;
    use crate::swarm::stats::Traffic;

    const PEER: &str = "1.2.3.4:1234";
    const OTHER_PEER: &str = "5.6.7.8:5678";
    const PORT: u16 = 6881;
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

    /// Retries soon
    fn config() -> TrackerConfig {
        TrackerConfig {
            first_retry: SHORT,
            ..TrackerConfig::default()
        }
    }

    fn tracker_at(url: &str, config: TrackerConfig) -> Tracker {
        Tracker::new(
            url.parse().unwrap(),
            Sha1([1; 20]),
            PeerId([b'p'; 20]),
            PORT,
            config,
        )
    }

    fn tracker(server: &MockServer, path: &str) -> Tracker {
        tracker_at(&format!("{}{path}", server.uri()), config())
    }

    fn tracker_with(server: &MockServer, config: TrackerConfig) -> Tracker {
        tracker_at(&format!("{}/announce", server.uri()), config)
    }

    struct Announcing {
        task: JoinHandle<()>,
        found: mpsc::Receiver<SocketAddr>,
        stats: watch::Sender<Stats>,
        stop: CancellationToken,
    }

    impl Announcing {
        fn start(tracker: Tracker, left: u64, room: usize) -> Self {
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
        let config = TrackerConfig {
            request_timeout: Duration::from_millis(200),
            ..config()
        };
        let tracker = tracker_with(&server, config);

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
        let config = TrackerConfig {
            first_retry: Duration::from_millis(500),
            ..config()
        };
        let tracker = tracker_with(&server, config);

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
        let config = TrackerConfig {
            first_retry: Duration::from_millis(100),
            ..config()
        };
        let tracker = tracker_with(&server, config);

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
        let config = TrackerConfig {
            stop_timeout: Duration::from_millis(100),
            ..config()
        };
        let tracker = tracker_with(&server, config);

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
        let config = TrackerConfig {
            first_retry: Duration::from_secs(60),
            ..config()
        };
        let tracker = tracker_with(&server, config);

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
    async fn the_config_says_how_long_an_answer_may_be() {
        let body = b"d8:intervali600e5:peers6:\x01\x02\x03\x04\x04\xD2e";
        let with_limit = |max_answer_bytes| TrackerConfig {
            max_answer_bytes,
            ..config()
        };
        for limit in [body.len(), usize::MAX] {
            let server = MockServer::start().await;
            answer(&server, raw(body)).await;
            let config = with_limit(NonZeroUsize::new(limit).unwrap());
            let mut announcing = Announcing::start(tracker_with(&server, config), 100, 8);

            assert_eq!(announcing.next_peer().await, PEER.parse().unwrap());
            assert_eq!(queries(&server).await.len(), 1);
            announcing.stop().await;
        }

        let server = MockServer::start().await;
        answer(&server, raw(body)).await;
        let config = with_limit(NonZeroUsize::new(body.len() - 1).unwrap());
        let mut announcing = Announcing::start(tracker_with(&server, config), 100, 8);

        wait_for_requests(&server, 2).await;
        assert!(announcing.found.try_recv().is_err(), "it read the answer");
        announcing.stop().await;
    }

    #[tokio::test]
    async fn gives_up_on_an_endless_answer() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/announce", listener.local_addr().unwrap());
        let config = TrackerConfig {
            // Longer than we wait for the next announce
            request_timeout: Duration::from_secs(60),
            ..config()
        };
        let announcing = Announcing::start(tracker_at(&url, config), 100, 8);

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
        let config = TrackerConfig {
            stop_timeout: PATIENCE,
            ..config()
        };
        let tracker = tracker_with(&server, config);
        let request = tracker.request(&stats(0).1, Some(AnnounceEvent::Stopped), None);

        send_stopped(&reqwest::Client::new(), request, &tracker.config).await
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
        let config = TrackerConfig {
            max_retry: SHORT * 2,
            ..config()
        };
        let tracker = tracker_with(&server, config);

        let announcing = Announcing::start(tracker, 100, 8);
        // Capped, the tenth comes after 850 ms. Still doubling, after 25 s
        timeout(Duration::from_secs(5), wait_for_requests(&server, 10))
            .await
            .expect("the delay kept growing");
        announcing.stop().await;
    }

    #[tokio::test]
    async fn the_retry_delay_never_gets_shorter_than_the_first() {
        let server = MockServer::start().await;
        answer(&server, ResponseTemplate::new(500)).await;
        let config = TrackerConfig {
            first_retry: Duration::from_millis(500),
            max_retry: Duration::ZERO,
            ..config()
        };

        let announcing = Announcing::start(tracker_with(&server, config), 100, 8);
        wait_for_requests(&server, 2).await;
        sleep(Duration::from_millis(200)).await;

        assert_eq!(queries(&server).await.len(), 2);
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
        let config = TrackerConfig {
            max_interval: SHORT * 2,
            ..config()
        };
        let tracker = tracker_with(&server, config);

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
        let peer_id = PeerId([b' '; 20]);
        let tracker = Tracker::new(
            url,
            Sha1(info_hash),
            peer_id,
            PORT,
            TrackerConfig::default(),
        );

        let announcing = Announcing::start(tracker, 100, 8);
        let queries = wait_for_requests(&server, 1).await;

        let spaces = "%20".repeat(19);
        assert!(
            queries[0].starts_with(&format!("info_hash=%2B{spaces}&peer_id=%20{spaces}&port=")),
            "{queries:?}"
        );
        announcing.stop().await;
    }
}
