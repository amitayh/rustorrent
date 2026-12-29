//! Finds peers by announcing to the torrent's trackers.

use std::net::SocketAddr;
use std::time::Duration;

use anyhow::{Error, Result, bail};
use futures::future::join_all;
use log::{error, info, warn};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use url::Url;

use super::config::TrackerConfig;
use super::request::{AnnounceEvent, AnnounceRequest};
use super::response::AnnounceResponse;
use super::{http, udp};
use crate::core::{PeerId, Sha1};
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

/// A tracker that we know how to announce to
#[derive(Debug, PartialEq, Eq, Hash)]
pub enum TrackerUrl {
    /// Also HTTPS
    Http(Url),
    Udp {
        host: String,
        port: u16,
    },
}

impl TryFrom<Url> for TrackerUrl {
    type Error = Error;

    /// The error leaves out the URL, which may hold a passkey.
    fn try_from(url: Url) -> Result<Self> {
        match (url.scheme(), url.host_str(), url.port()) {
            ("http" | "https", _, _) => Ok(Self::Http(url)),
            ("udp", Some(host), Some(port)) => Ok(Self::Udp {
                host: host.to_string(),
                port,
            }),
            ("udp", _, _) => bail!("udp needs a host and a port"),
            (scheme, _, _) => bail!("we don't support {scheme}"),
        }
    }
}

impl TrackerUrl {
    /// What the log calls the tracker. The rest of the URL may hold a passkey.
    fn host(&self) -> &str {
        match self {
            Self::Http(url) => url.host_str().unwrap_or_default(),
            Self::Udp { host, .. } => host,
        }
    }

    async fn announce(
        &self,
        client: &reqwest::Client,
        request: &AnnounceRequest,
        config: &TrackerConfig,
    ) -> Result<AnnounceResponse> {
        match self {
            Self::Http(url) => http::announce(client, url, request, config).await,
            Self::Udp { host, port } => udp::announce(host, *port, request, config).await,
        }
    }

    async fn announce_stopped(
        &self,
        client: &reqwest::Client,
        request: &AnnounceRequest,
        config: &TrackerConfig,
    ) -> Result<()> {
        match self {
            Self::Http(url) => http::announce_stopped(client, url, request, config).await,
            Self::Udp { host, port } => udp::announce(host, *port, request, config).await.map(drop),
        }
    }
}

struct Tracker {
    url: TrackerUrl,
    /// `None` until the first answer
    registration: Option<Registration>,
}

impl Tracker {
    fn new(url: TrackerUrl) -> Self {
        Self {
            url,
            registration: None,
        }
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
    trackers: Vec<TrackerUrl>,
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

    let config = &announcement.config;
    let tell = async |tracker: &Tracker| {
        let host = tracker.url.host();
        info!("telling {host} we stopped");
        let request = announcement.request(tracker, &stats, Some(AnnounceEvent::Stopped));
        let exchange = tracker.url.announce_stopped(&client, &request, config);
        if let Err(err) = within(config.stop_timeout, exchange).await {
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
    let config = &announcement.config;
    for index in 0..trackers.len() {
        let tracker = &mut trackers[index];
        // "started" until the tracker has heard it
        let event = match tracker.registration {
            Some(_) => None,
            None => Some(AnnounceEvent::Started),
        };
        let request = announcement.request(tracker, stats, event);

        info!("announcing to {}...", tracker.url.host());
        let exchange = tracker.url.announce(client, &request, config);
        match within(config.request_timeout, exchange).await {
            Ok(response) => {
                info!(
                    "got {} peers from {}",
                    response.peers.len(),
                    tracker.url.host()
                );
                if response.skipped_peers > 0 {
                    warn!(
                        "skipped {} unreadable peers from {}",
                        response.skipped_peers,
                        tracker.url.host()
                    );
                }
                let registration = tracker.registration.get_or_insert_default();
                if let Some(id) = &response.tracker_id {
                    registration.tracker_id = Some(id.clone());
                }
                trackers[..=index].rotate_right(1);
                return Some(response);
            }
            Err(err) => error!("announce to {} failed: {err:#}", tracker.url.host()),
        }
    }
    None
}

/// What `exchange` returns, unless it takes longer than `limit`
async fn within<R>(limit: Duration, exchange: impl Future<Output = Result<R>>) -> Result<R> {
    tokio::time::timeout(limit, exchange).await?
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use tokio::task::JoinHandle;
    use tokio::time::{Instant, sleep, timeout};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::bencoding::Value;
    use crate::core::Encoder;
    use crate::fixtures::{LOOPBACK, UdpTracker};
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
    type Group = (Vec<TrackerUrl>, Announcement);

    fn group(trackers: Vec<Url>, config: TrackerConfig) -> Group {
        let announcement = Announcement {
            info_hash: Sha1([1; 20]),
            peer_id: PeerId([b'p'; 20]),
            port: PORT,
            config,
        };
        let trackers = trackers.into_iter().map(|url| url.try_into().unwrap());
        (trackers.collect(), announcement)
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
    async fn a_udp_tracker_is_used_like_the_others() {
        let tracker = UdpTracker::start(LOOPBACK).await;
        let config = TrackerConfig {
            // So that a slow machine sends nothing twice
            first_resend: Duration::MAX,
            ..config()
        };
        let peer = b"\x20\x01\x0D\xB8\0\0\0\0\0\0\0\0\0\0\0\x01\x04\xD2";

        let mut announcing = Announcing::start(group(vec![tracker.url()], config), 100, 8);
        let served = timeout(PATIENCE, async {
            let first = tracker.serve(0, peer).await;
            let second = tracker.serve(600, b"").await;
            let found = announcing.next_peer().await;
            assert_eq!(found, "[2001:db8::1]:1234".parse().unwrap());
            let (last, ()) = tokio::join!(tracker.serve(600, b""), announcing.stop());
            [first, second, last]
        });

        let events = served.await.expect("too few announces").map(|it| it[83]);
        // Started, none and stopped
        assert_eq!(events, [2, 0, 3]);
    }

    #[tokio::test]
    async fn a_silent_udp_tracker_takes_the_whole_request_timeout() {
        let tracker = UdpTracker::start(LOOPBACK).await;
        let config = TrackerConfig {
            request_timeout: SHORT * 4,
            first_resend: Duration::MAX,
            ..config()
        };
        let started = Instant::now();

        let announcing = Announcing::start(group(vec![tracker.url()], config), 100, 8);
        timeout(PATIENCE, async {
            tracker.receive().await;
            // The next announce, after `first_retry`
            tracker.receive().await;
        })
        .await
        .expect("still waiting for the first answer");

        assert!(started.elapsed() >= SHORT * 5, "{:?}", started.elapsed());
        announcing.stop().await;
    }
}
