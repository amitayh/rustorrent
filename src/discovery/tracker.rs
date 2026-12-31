//! Finds peers by announcing to the torrent's trackers.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use anyhow::{Context, Error, Result, bail};
use futures::future::join_all;
use log::{error, info, warn};
use tokio::sync::mpsc;
use tokio::time::timeout;
use url::Url;

use super::config::TrackerConfig;
use super::request::AnnounceRequest;
use super::response::AnnounceResponse;
use super::{http, udp};
use crate::core::{PeerId, Sha1};
use crate::swarm::event::{AnnounceEvent, Progress, TrackerId, TrackerIds};

/// The torrent that we announce, and what we tell trackers about ourselves.
#[derive(Debug)]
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
        event: Option<AnnounceEvent>,
        progress: Progress,
    ) -> AnnounceRequest {
        let registration = tracker.registration();
        let tracker_id = registration.as_ref().and_then(|it| it.tracker_id.clone());
        AnnounceRequest {
            info_hash: self.info_hash.clone(),
            peer_id: self.peer_id.clone(),
            port: self.port,
            uploaded: progress.uploaded,
            downloaded: progress.downloaded,
            left: progress.left,
            event,
            tracker_id,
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

    /// Fails when it takes longer than `limit`.
    async fn announce(
        &self,
        client: &reqwest::Client,
        request: &AnnounceRequest,
        limit: Duration,
        config: &TrackerConfig,
    ) -> Result<AnnounceResponse> {
        let exchange = async {
            match self {
                Self::Http(url) => http::announce(client, url, request, config).await,
                Self::Udp { host, port } => udp::announce(host, *port, request, config).await,
            }
        };
        timeout(limit, exchange).await?
    }
}

/// The torrent's trackers, and what they know of us.
pub struct Trackers {
    trackers: HashMap<TrackerId, Tracker>,
    announcement: Announcement,
    client: reqwest::Client,
    found: mpsc::Sender<SocketAddr>,
}

struct Tracker {
    url: TrackerUrl,
    /// `None` until the first answer
    registration: Mutex<Option<Registration>>,
}

/// An announce succeeded, so the tracker knows of us.
#[derive(Default)]
struct Registration {
    tracker_id: Option<Vec<u8>>,
}

impl Tracker {
    fn new(url: TrackerUrl) -> Self {
        Self {
            url,
            registration: Mutex::new(None),
        }
    }

    /// From now on, it knows of us. If it gives us no id, the one from before stays.
    fn answered(&self, tracker_id: Option<Vec<u8>>) {
        let mut registration = self.registration();
        let known = registration.get_or_insert_default();
        known.tracker_id = tracker_id.or(known.tracker_id.take());
    }

    fn registration(&self) -> MutexGuard<'_, Option<Registration>> {
        self.registration.lock().expect("no holder panics")
    }
}

impl Trackers {
    /// The peers that the trackers know go into `found`. Returns the ids too, in the same
    /// groups as `urls`.
    pub fn new(
        urls: Vec<Vec<TrackerUrl>>,
        announcement: Announcement,
        client: reqwest::Client,
        found: mpsc::Sender<SocketAddr>,
    ) -> (Self, Vec<Vec<TrackerId>>) {
        let mut ids = TrackerIds::default();
        let mut trackers = HashMap::new();
        let mut add = |url| {
            let id = ids.next_id();
            trackers.insert(id, Tracker::new(url));
            id
        };
        let groups = urls
            .into_iter()
            .map(|group| group.into_iter().map(&mut add).collect())
            .collect();
        let trackers = Self {
            trackers,
            announcement,
            client,
            found,
        };
        (trackers, groups)
    }

    /// Tells every tracker that ever answered, all at once. So this takes one
    /// `stop_timeout` at most.
    pub async fn announce_stopped(&self, progress: Progress) {
        let config = &self.announcement.config;
        let tell = async |tracker: &Tracker| {
            let host = tracker.url.host();
            info!("telling {host} we stopped");
            let stopped = Some(AnnounceEvent::Stopped);
            let request = self.announcement.request(tracker, stopped, progress);
            let limit = config.stop_timeout;
            let exchange = tracker.url.announce(&self.client, &request, limit, config);
            if let Err(err) = exchange.await {
                error!("failed to tell {host} we stopped: {err:#}");
            }
        };
        let trackers = self.trackers.values();
        let know_us = trackers.filter(|tracker| tracker.registration().is_some());
        join_all(know_us.map(tell)).await;
    }

    /// Does what [`Discovery::announce`](super::Discovery::announce) says.
    pub async fn announce(
        &self,
        tracker: TrackerId,
        event: Option<AnnounceEvent>,
        progress: Progress,
    ) -> Result<Duration> {
        let tracker = &self.trackers[&tracker];
        let host = tracker.url.host();
        let config = &self.announcement.config;
        let request = self.announcement.request(tracker, event, progress);

        info!("announcing to {host}...");
        let limit = config.request_timeout;
        let exchange = tracker.url.announce(&self.client, &request, limit, config);
        let response = exchange
            .await
            .with_context(|| format!("announce to {host} failed"))?;
        info!("got {} peers from {host}", response.peers.len());
        if response.skipped_peers > 0 {
            warn!(
                "skipped {} unreadable peers from {host}",
                response.skipped_peers
            );
        }
        // Before the peers, because this may be dropped while it waits for room for them
        tracker.answered(response.tracker_id);
        for peer in response.peers {
            if self.found.send(peer).await.is_err() {
                // Nobody wants peers any more
                break;
            }
        }
        Ok(response.interval)
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::{Instant, sleep};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::bencoding::Value;
    use crate::fixtures::{LOOPBACK, UdpTracker, soon};

    const PEER: &str = "1.2.3.4:1234";
    const OTHER_PEER: &str = "5.6.7.8:5678";
    const PORT: u16 = 6881;
    const SHORT: Duration = Duration::from_millis(100);
    /// Longer than any test waits
    const FOREVER: Duration = Duration::from_mins(1);

    const STARTED: Option<AnnounceEvent> = Some(AnnounceEvent::Started);
    const PROGRESS: Progress = Progress {
        uploaded: 10,
        downloaded: 20,
        left: 100,
    };

    // The trackers

    fn peers(interval: i64) -> ResponseTemplate {
        let response = Value::dictionary()
            .with_entry("interval", Value::Integer(interval))
            .with_entry("tracker id", Value::string("abc"))
            .with_entry(
                "peers",
                Value::String(b"\x01\x02\x03\x04\x04\xD2\x05\x06\x07\x08\x16\x2E".to_vec()),
            );
        ResponseTemplate::new(200).set_body_bytes(response.encode())
    }

    fn raw(body: &[u8]) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_bytes(body)
    }

    /// An answer with one peer
    fn known_as(tracker_id: char) -> ResponseTemplate {
        let body = format!("d8:intervali600e5:peers6:aaaaaa10:tracker id1:{tracker_id}e");
        raw(body.as_bytes())
    }

    fn failure() -> ResponseTemplate {
        ResponseTemplate::new(500)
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

    /// The query of each request so far
    async fn queries(server: &MockServer) -> Vec<String> {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .map(|request| request.url.query().unwrap_or_default().to_string())
            .collect()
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

    async fn has_heard(server: &MockServer, count: usize) {
        soon(async {
            while queries(server).await.len() < count {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
    }

    // What we do with them

    /// Trackers, and the peers that they find
    struct Announcing {
        trackers: Trackers,
        groups: Vec<Vec<TrackerId>>,
        found: mpsc::Receiver<SocketAddr>,
    }

    impl Announcing {
        /// There is room for so many peers in `found`.
        fn new(groups: Vec<Vec<Url>>, config: TrackerConfig, room: usize) -> Self {
            let announcement = Announcement {
                info_hash: Sha1([1; 20]),
                peer_id: PeerId([b'p'; 20]),
                port: PORT,
                config,
            };
            let supported = |url: Url| url.try_into().unwrap();
            let urls = groups
                .into_iter()
                .map(|group| group.into_iter().map(supported).collect())
                .collect();
            let (found_tx, found) = mpsc::channel(room);
            let (trackers, groups) =
                Trackers::new(urls, announcement, reqwest::Client::new(), found_tx);
            Self {
                trackers,
                groups,
                found,
            }
        }

        /// One group with a tracker at each path
        fn on(server: &MockServer, paths: &[&str], config: TrackerConfig) -> Self {
            Self::new(vec![urls(server, paths)], config, 8)
        }

        /// To the tracker at `index` of the first group
        async fn announce(&self, index: usize, event: Option<AnnounceEvent>) -> Result<Duration> {
            let tracker = self.groups[0][index];
            soon(self.trackers.announce(tracker, event, PROGRESS)).await
        }

        /// The same, when nothing else is interesting about it
        async fn succeeds(&self, index: usize, event: Option<AnnounceEvent>) {
            self.announce(index, event).await.unwrap();
        }

        async fn fails(&self, index: usize, event: Option<AnnounceEvent>) {
            self.announce(index, event).await.unwrap_err();
        }

        async fn stop(&self) {
            soon(self.trackers.announce_stopped(PROGRESS)).await
        }

        /// The peers that nobody has read yet
        fn found(&mut self) -> Vec<String> {
            std::iter::from_fn(|| self.found.try_recv().ok())
                .map(|peer| peer.to_string())
                .collect()
        }
    }

    fn urls(server: &MockServer, paths: &[&str]) -> Vec<Url> {
        let url = |path: &&str| format!("{}{path}", server.uri()).parse().unwrap();
        paths.iter().map(url).collect()
    }

    #[tokio::test]
    async fn announces_progress_and_remembers_what_the_tracker_said() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let mut announcing = Announcing::on(
            &server,
            &["/announce?passkey=x%2F1"],
            TrackerConfig::default(),
        );

        let interval = announcing.announce(0, STARTED).await.unwrap();
        assert_eq!(interval, Duration::from_secs(600));
        assert_eq!(announcing.found(), [PEER, OTHER_PEER]);
        announcing.succeeds(0, None).await;
        announcing.stop().await;

        let queries = queries(&server).await;
        for query in &queries {
            assert!(query.starts_with("passkey=x%2F1&info_hash="), "{query}");
            assert!(
                query.contains("&uploaded=10&downloaded=20&left=100&compact=1"),
                "{query}"
            );
        }
        assert_eq!(
            announces(&server).await,
            [
                "/announce started -",
                "/announce - abc",
                "/announce stopped abc"
            ]
        );
    }

    #[tokio::test]
    async fn returns_the_interval_as_the_tracker_sent_it() {
        let server = MockServer::start().await;
        answer_once(&server, peers(0)).await;
        answer(&server, peers(i64::MAX)).await;
        let announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());

        for interval in [0, i64::MAX as u64] {
            let answered = announcing.announce(0, None).await.unwrap();
            assert_eq!(answered, Duration::from_secs(interval));
        }
    }

    #[tokio::test]
    async fn the_ids_are_in_the_same_groups_as_the_urls() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let groups = vec![urls(&server, &["/a", "/b"]), urls(&server, &["/c"])];
        let announcing = Announcing::new(groups, TrackerConfig::default(), 8);

        let sizes: Vec<_> = announcing.groups.iter().map(Vec::len).collect();
        assert_eq!(sizes, [2, 1]);
        for tracker in announcing.groups.iter().flatten() {
            let announce = announcing.trackers.announce(*tracker, STARTED, PROGRESS);
            soon(announce).await.unwrap();
        }
        assert_eq!(
            announces(&server).await,
            ["/a started -", "/b started -", "/c started -"]
        );
    }

    #[tokio::test]
    async fn a_request_that_hangs_ends_after_the_request_timeout() {
        let server = MockServer::start().await;
        answer(&server, peers(600).set_delay(FOREVER)).await;
        let config = TrackerConfig {
            request_timeout: SHORT,
            ..TrackerConfig::default()
        };
        let announcing = Announcing::on(&server, &["/announce"], config);
        let started = Instant::now();

        announcing.fails(0, STARTED).await;

        assert!(started.elapsed() >= SHORT, "{:?}", started.elapsed());
    }

    #[tokio::test]
    async fn an_error_names_the_host_but_not_the_passkey() {
        const PASSKEY: &str = "0cc175b9c0f1b6a8";
        let server = MockServer::start().await;
        answer(&server, failure()).await;
        let refuses = format!("{}/{PASSKEY}?key={PASSKEY}", server.uri());
        // Nobody listens there
        let absent = format!("http://127.0.0.1:1/{PASSKEY}?key={PASSKEY}");
        let urls = [refuses, absent].map(|url| url.parse().unwrap());
        let announcing = Announcing::new(vec![urls.to_vec()], TrackerConfig::default(), 8);

        for index in [0, 1] {
            let error = announcing.announce(index, STARTED).await.unwrap_err();

            let error = format!("{error:#}");
            let start = "announce to 127.0.0.1 failed: ";
            assert!(error.starts_with(start), "{error}");
            assert!(!error.contains(PASSKEY), "{error}");
        }
    }

    #[tokio::test]
    async fn an_empty_list_of_peers_is_a_success() {
        let server = MockServer::start().await;
        answer(&server, raw(b"d8:intervali600e5:peers0:e")).await;
        let mut announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());

        let interval = announcing.announce(0, STARTED).await.unwrap();

        assert_eq!(interval, Duration::from_secs(600));
        assert!(announcing.found().is_empty());
        announcing.stop().await;
        assert_eq!(
            announces(&server).await,
            ["/announce started -", "/announce stopped -"]
        );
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
        let mut announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());

        announcing.succeeds(0, STARTED).await;
        assert_eq!(announcing.found(), [PEER]);

        announcing.succeeds(0, None).await;
        let queries = queries(&server).await;
        assert!(queries[1].contains("&trackerid=%FF%00"), "{queries:?}");
    }

    #[tokio::test]
    async fn keeps_the_tracker_id_when_a_later_answer_leaves_it_out() {
        let server = MockServer::start().await;
        answer_once(&server, peers(600)).await;
        answer(&server, raw(b"d8:intervali600e5:peers0:e")).await;
        let announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());

        for event in [STARTED, None, None] {
            announcing.succeeds(0, event).await;
        }

        assert_eq!(
            announces(&server).await,
            ["/announce started -", "/announce - abc", "/announce - abc"]
        );
    }

    #[tokio::test]
    async fn an_announce_succeeds_when_nobody_wants_the_peers() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let mut announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());
        announcing.found.close();

        announcing.succeeds(0, STARTED).await;
    }

    #[tokio::test]
    async fn a_tracker_whose_peers_nobody_reads_is_still_told_that_we_stopped() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        // Room for one of the two peers
        let groups = vec![urls(&server, &["/announce"])];
        let announcing = Announcing::new(groups, TrackerConfig::default(), 1);

        tokio::select! {
            ended = announcing.announce(0, STARTED) => panic!("it ended: {ended:?}"),
            () = async {
                while announcing.found.is_empty() {
                    sleep(Duration::from_millis(10)).await;
                }
            } => {}
        }
        announcing.stop().await;

        assert_eq!(
            announces(&server).await,
            ["/announce started -", "/announce stopped abc"]
        );
    }

    #[tokio::test]
    async fn stopped_reports_the_progress_that_it_is_given() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());
        announcing.succeeds(0, STARTED).await;

        let progress = Progress {
            uploaded: 111,
            downloaded: 222,
            left: 0,
        };
        soon(announcing.trackers.announce_stopped(progress)).await;

        let queries = queries(&server).await;
        assert!(
            queries[1].contains("&uploaded=111&downloaded=222&left=0&"),
            "{queries:?}"
        );
    }

    #[tokio::test]
    async fn stopped_is_given_up_on_after_its_timeout() {
        let server = MockServer::start().await;
        answer_once(&server, peers(600)).await;
        answer(&server, peers(600).set_delay(FOREVER)).await;
        let config = TrackerConfig {
            stop_timeout: SHORT,
            ..TrackerConfig::default()
        };
        let announcing = Announcing::on(&server, &["/announce"], config);
        announcing.succeeds(0, STARTED).await;
        let started = Instant::now();

        announcing.stop().await;

        assert!(started.elapsed() >= SHORT, "{:?}", started.elapsed());
        assert_eq!(queries(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn all_trackers_that_ever_answered_are_told_at_once_that_we_stopped() {
        let server = MockServer::start().await;
        let hangs = || known_as('x').set_delay(FOREVER);
        script(&server, "/a", [known_as('a'), failure()], hangs()).await;
        script(&server, "/b", [known_as('b')], hangs()).await;
        let config = TrackerConfig {
            stop_timeout: Duration::MAX,
            ..TrackerConfig::default()
        };
        let announcing = Announcing::on(&server, &["/a", "/b"], config);
        announcing.succeeds(0, STARTED).await;
        announcing.fails(0, None).await;
        announcing.succeeds(1, STARTED).await;

        tokio::select! {
            () = announcing.trackers.announce_stopped(PROGRESS) => panic!("nobody answered"),
            () = has_heard(&server, 5) => {}
        }

        let mut announces = announces(&server).await;
        announces[3..].sort();
        assert_eq!(
            announces,
            [
                "/a started -",
                "/a - a",
                "/b started -",
                "/a stopped a",
                "/b stopped b",
            ]
        );
    }

    #[tokio::test]
    async fn a_tracker_that_never_answered_is_not_told_that_we_stopped() {
        let server = MockServer::start().await;
        script(&server, "/fails", [], failure()).await;
        script(&server, "/hangs", [], peers(600).set_delay(FOREVER)).await;
        let announcing = Announcing::on(
            &server,
            &["/fails", "/hangs", "/unused"],
            TrackerConfig::default(),
        );
        announcing.fails(0, STARTED).await;
        tokio::select! {
            ended = announcing.announce(1, STARTED) => panic!("it ended: {ended:?}"),
            () = has_heard(&server, 2) => {}
        }

        announcing.stop().await;

        assert_eq!(
            announces(&server).await,
            ["/fails started -", "/hangs started -"]
        );
    }

    /// So that a slow machine sends nothing twice
    fn without_resending() -> TrackerConfig {
        TrackerConfig {
            first_resend: Duration::MAX,
            ..TrackerConfig::default()
        }
    }

    #[tokio::test]
    async fn a_udp_tracker_is_used_like_the_others() {
        let tracker = UdpTracker::start(LOOPBACK).await;
        let groups = vec![vec![tracker.url()]];
        let mut announcing = Announcing::new(groups, without_resending(), 8);
        let peer = b"\x20\x01\x0D\xB8\0\0\0\0\0\0\0\0\0\0\0\x01\x04\xD2";

        let packets = soon(async {
            let (interval, first) =
                tokio::join!(announcing.announce(0, STARTED), tracker.serve(600, peer));
            assert_eq!(interval.unwrap(), Duration::from_secs(600));
            let ((), second) = tokio::join!(announcing.succeeds(0, None), tracker.serve(600, b""));
            let ((), last) = tokio::join!(announcing.stop(), tracker.serve(600, b""));
            [first, second, last]
        })
        .await;

        assert_eq!(announcing.found(), ["[2001:db8::1]:1234"]);
        let events = packets.map(|packet| packet[83]);
        // Started, none and stopped
        assert_eq!(events, [2, 0, 3]);
    }

    #[tokio::test]
    async fn a_silent_udp_tracker_takes_the_whole_request_timeout() {
        let tracker = UdpTracker::start(LOOPBACK).await;
        let config = TrackerConfig {
            request_timeout: SHORT,
            ..without_resending()
        };
        let announcing = Announcing::new(vec![vec![tracker.url()]], config, 8);
        let started = Instant::now();

        announcing.fails(0, STARTED).await;

        assert!(started.elapsed() >= SHORT, "{:?}", started.elapsed());
    }
}
