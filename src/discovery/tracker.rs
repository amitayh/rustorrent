//! Finds peers by announcing to the torrent's trackers.

use std::io;
use std::net::SocketAddr;
use std::num::NonZeroUsize;
use std::time::Duration;

use anyhow::{Result, bail};
use futures::future::join_all;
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

/// The torrent that we announce, and what we tell trackers about ourselves.
#[derive(Debug, Clone)]
pub struct Announcement {
    pub info_hash: Sha1,
    pub peer_id: PeerId,
    /// Where we listen for peers
    pub port: u16,
    pub config: TrackerConfig,
}

impl Announcement {
    fn request(
        &self,
        tracker: &Tracker,
        stats: &watch::Receiver<Stats>,
        event: Option<AnnounceEvent>,
    ) -> AnnounceRequest {
        let registration = tracker.registration.as_ref();
        let stats = stats.borrow();
        AnnounceRequest {
            announce: tracker.url.clone(),
            info_hash: self.info_hash.clone(),
            peer_id: self.peer_id.clone(),
            port: self.port,
            uploaded: stats.upload.bytes,
            downloaded: stats.download.bytes,
            left: stats.left,
            event,
            tracker_id: registration.and_then(|known| known.tracker_id.clone()),
        }
    }
}

struct Tracker {
    url: Url,
    /// `None` until the first answer
    registration: Option<Registration>,
}

impl Tracker {
    fn new(url: Url) -> Self {
        Self {
            url,
            registration: None,
        }
    }

    /// What the log calls it. The rest of the URL may hold a passkey.
    fn host(&self) -> &str {
        self.url.host_str().unwrap_or_default()
    }
}

/// An announce succeeded, so the tracker knows of us.
#[derive(Default)]
struct Registration {
    tracker_id: Option<Vec<u8>>,
}

/// Announces to one of `trackers` at a time until `stop`: on the interval it asks
/// for, and with growing delays while all of them fail. The peers it knows go into
/// `found`. On the way out it tells every tracker that ever answered that we "stopped".
pub async fn announce(
    trackers: Vec<Url>,
    announcement: Announcement,
    client: reqwest::Client,
    stats: watch::Receiver<Stats>,
    found: mpsc::Sender<SocketAddr>,
    stop: CancellationToken,
) {
    let mut trackers: Vec<_> = trackers.into_iter().map(Tracker::new).collect();
    tokio::select! {
        biased;
        () = stop.cancelled() => {}
        () = keep_announcing(&client, &announcement, &mut trackers, &stats, &found) => {}
    }

    let tell = async |tracker: &Tracker| {
        let host = tracker.host();
        info!("telling {host} we stopped");
        let request = announcement.request(tracker, &stats, Some(AnnounceEvent::Stopped));
        if let Err(err) = send_stopped(&client, request, &announcement.config).await {
            error!("failed to tell {host} we stopped: {err:#}");
        }
    };
    trackers.retain(|tracker| tracker.registration.is_some());
    // All at once, so that shutdown takes one `stop_timeout` at most
    join_all(trackers.iter().map(tell)).await;
}

/// Never returns: it is dropped to stop it, whatever it is waiting for.
async fn keep_announcing(
    client: &reqwest::Client,
    announcement: &Announcement,
    trackers: &mut [Tracker],
    stats: &watch::Receiver<Stats>,
    found: &mpsc::Sender<SocketAddr>,
) {
    let config = &announcement.config;
    let mut retry = config.first_retry;
    loop {
        let wait = match first_answer(client, announcement, trackers, stats).await {
            Some(response) => {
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
            None => {
                error!("no tracker left to try, retrying in {retry:?}");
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

/// Announces to one tracker after the other until one answers. That one goes to the
/// front, so that it is the first to be tried the next time (BEP 12).
async fn first_answer(
    client: &reqwest::Client,
    announcement: &Announcement,
    trackers: &mut [Tracker],
    stats: &watch::Receiver<Stats>,
) -> Option<AnnounceResponse> {
    let timeout = announcement.config.request_timeout;
    let limit = announcement.config.max_answer_bytes;
    for index in 0..trackers.len() {
        let tracker = &mut trackers[index];
        // "started" until the tracker has heard it
        let event = match tracker.registration {
            Some(_) => None,
            None => Some(AnnounceEvent::Started),
        };
        let request = announcement.request(tracker, stats, event);

        info!("announcing to {}...", tracker.host());
        let answer = send(client, request, timeout, limit)
            .await
            .and_then(|answer| AnnounceResponse::try_from(answer?));
        match answer {
            Ok(response) => {
                info!("got {} peers from {}", response.peers.len(), tracker.host());
                if response.skipped_peers > 0 {
                    warn!(
                        "skipped {} unreadable peers from {}",
                        response.skipped_peers,
                        tracker.host()
                    );
                }
                let registration = tracker.registration.get_or_insert_default();
                if let Some(id) = &response.tracker_id {
                    registration.tracker_id = Some(id.clone());
                }
                trackers[..=index].rotate_right(1);
                return Some(response);
            }
            Err(err) => error!("announce to {} failed: {err:#}", tracker.host()),
        }
    }
    None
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
    use std::collections::HashMap;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::task::JoinHandle;
    use tokio::time::{Instant, sleep, timeout};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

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

    /// The tracker at this path gives each answer in `once`, and from then on `last`.
    async fn script<const N: usize>(
        server: &MockServer,
        tracker: &str,
        once: [ResponseTemplate; N],
        last: ResponseTemplate,
    ) {
        let mock = |answer| Mock::given(path(tracker)).respond_with(answer);
        for answer in once {
            mock(answer).up_to_n_times(1).mount(server).await;
        }
        mock(last).mount(server).await;
    }

    fn failure() -> ResponseTemplate {
        ResponseTemplate::new(500)
    }

    /// Retries soon
    fn config() -> TrackerConfig {
        TrackerConfig {
            first_retry: SHORT,
            ..TrackerConfig::default()
        }
    }

    /// The trackers of one task, and what to tell them
    type Group = (Vec<Url>, Announcement);

    fn group(trackers: Vec<Url>, config: TrackerConfig) -> Group {
        let announcement = Announcement {
            info_hash: Sha1([1; 20]),
            peer_id: PeerId([b'p'; 20]),
            port: PORT,
            config,
        };
        (trackers, announcement)
    }

    /// A tracker at each path
    fn trackers(server: &MockServer, paths: &[&str], config: TrackerConfig) -> Group {
        let url = |path: &&str| format!("{}{path}", server.uri()).parse().unwrap();
        group(paths.iter().map(url).collect(), config)
    }

    fn tracker(server: &MockServer, path: &str) -> Group {
        trackers(server, &[path], config())
    }

    fn tracker_with(server: &MockServer, config: TrackerConfig) -> Group {
        trackers(server, &["/announce"], config)
    }

    struct Announcing {
        task: JoinHandle<()>,
        found: mpsc::Receiver<SocketAddr>,
        stats: watch::Sender<Stats>,
        stop: CancellationToken,
    }

    impl Announcing {
        fn start((trackers, announcement): Group, left: u64, room: usize) -> Self {
            let (found_tx, found) = mpsc::channel(room);
            let stop = CancellationToken::new();
            let (stats, stats_rx) = self::stats(left);
            let client = reqwest::Client::new();
            let task = tokio::spawn(announce(
                trackers,
                announcement,
                client,
                stats_rx,
                found_tx,
                stop.clone(),
            ));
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
        let url = url.parse().unwrap();
        let config = TrackerConfig {
            // Longer than we wait for the next announce
            request_timeout: Duration::from_secs(60),
            ..config()
        };
        let announcing = Announcing::start(group(vec![url], config), 100, 8);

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
        let (mut trackers, announcement) = tracker_with(&server, config);
        let tracker = Tracker::new(trackers.remove(0));
        let request = announcement.request(&tracker, &stats(0).1, Some(AnnounceEvent::Stopped));

        send_stopped(&reqwest::Client::new(), request, &announcement.config).await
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

    /// Every announce so far: the path of the tracker, the event, and the tracker id
    async fn announces(server: &MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        let announce = |request: &Request| {
            let query: HashMap<_, _> = request.url.query_pairs().collect();
            let value = |key| query.get(key).map_or("-", |value| value);
            let (event, id) = (value("event"), value("trackerid"));
            format!("{} {event} {id}", request.url.path())
        };
        requests.iter().map(announce).collect()
    }

    /// An answer with one peer
    fn known_as(tracker_id: char, interval: u32) -> ResponseTemplate {
        let body = format!("d8:intervali{interval}e5:peers6:aaaaaa10:tracker id1:{tracker_id}e");
        raw(body.as_bytes())
    }

    #[tokio::test]
    async fn the_next_tracker_is_tried_at_once_after_a_failure() {
        let server = MockServer::start().await;
        script(&server, "/a", [], failure()).await;
        script(&server, "/b", [], peers(600)).await;
        let config = TrackerConfig {
            first_retry: Duration::from_secs(60),
            ..config()
        };

        let group = trackers(&server, &["/a", "/b"], config);
        let mut announcing = Announcing::start(group, 100, 8);

        assert_eq!(announcing.next_peer().await, PEER.parse().unwrap());
        announcing.stop().await;
    }

    #[tokio::test]
    async fn the_delay_comes_after_all_trackers_have_failed() {
        let server = MockServer::start().await;
        script(&server, "/a", [], failure()).await;
        script(&server, "/b", [], failure()).await;
        let config = TrackerConfig {
            first_retry: SHORT * 4,
            ..config()
        };
        let started = Instant::now();

        let announcing = Announcing::start(trackers(&server, &["/a", "/b"], config), 100, 8);
        wait_for_requests(&server, 4).await;

        assert!(started.elapsed() >= SHORT * 4, "{:?}", started.elapsed());
        let announces = announces(&server).await;
        assert_eq!(
            announces[..4],
            [
                "/a started -",
                "/b started -",
                "/a started -",
                "/b started -"
            ]
        );
        announcing.stop().await;
    }

    /// The second example of BEP 12
    #[tokio::test]
    async fn a_tracker_that_answers_moves_to_the_front() {
        let server = MockServer::start().await;
        script(&server, "/a", [], failure()).await;
        let known = || known_as('b', 0);
        script(&server, "/b", [known(), failure()], known()).await;
        script(&server, "/c", [known_as('c', 0)], failure()).await;

        let group = trackers(&server, &["/a", "/b", "/c"], config());
        let announcing = Announcing::start(group, 100, 100);
        wait_for_requests(&server, 8).await;

        let announces = announces(&server).await;
        assert_eq!(
            announces[..8],
            [
                "/a started -",
                "/b started -",
                // b, a, c
                "/b - b",
                "/a started -",
                "/c started -",
                // c, b, a
                "/c - c",
                "/b - b",
                // b, c, a
                "/b - b",
            ]
        );
        announcing.stop().await;
    }

    #[tokio::test]
    async fn all_trackers_that_ever_answered_are_told_at_once_that_we_stopped() {
        let server = MockServer::start().await;
        let hangs = || known_as('x', 0).set_delay(Duration::from_secs(60));
        script(&server, "/a", [], failure()).await;
        script(&server, "/b", [known_as('b', 0), failure()], hangs()).await;
        script(&server, "/c", [known_as('c', 600)], hangs()).await;
        let config = TrackerConfig {
            stop_timeout: Duration::MAX,
            ..config()
        };

        let group = trackers(&server, &["/a", "/b", "/c"], config);
        let mut announcing = Announcing::start(group, 100, 100);
        announcing.next_peer().await;
        announcing.next_peer().await;
        announcing.stop.cancel();
        wait_for_requests(&server, 7).await;

        let mut announces = announces(&server).await;
        announces[5..].sort();
        assert_eq!(
            announces,
            [
                "/a started -",
                "/b started -",
                "/b - b",
                "/a started -",
                "/c started -",
                "/b stopped b",
                "/c stopped c",
            ]
        );
        announcing.task.abort();
    }

    #[tokio::test]
    async fn spaces_in_the_info_hash_are_sent_as_percent_20() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let mut info_hash = [b' '; 20];
        info_hash[0] = b'+';
        let (trackers, announcement) = tracker(&server, "/announce");
        let announcement = Announcement {
            info_hash: Sha1(info_hash),
            peer_id: PeerId([b' '; 20]),
            ..announcement
        };

        let announcing = Announcing::start((trackers, announcement), 100, 8);
        let queries = wait_for_requests(&server, 1).await;

        let spaces = "%20".repeat(19);
        assert!(
            queries[0].starts_with(&format!("info_hash=%2B{spaces}&peer_id=%20{spaces}&port=")),
            "{queries:?}"
        );
        announcing.stop().await;
    }
}
