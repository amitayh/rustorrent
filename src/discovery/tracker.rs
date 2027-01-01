//! Finds peers by announcing to the torrent's trackers.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context, Error, Result, bail};
use log::{info, warn};
use tokio::time::timeout;
use url::Url;

use super::config::TrackerConfig;
use super::request::AnnounceRequest;
use super::response::AnnounceResponse;
use super::{http, udp};
use crate::core::{PeerId, Sha1};
use crate::swarm::event::{Announce, AnnounceEvent, TrackerId, TrackerIds};

/// The torrent that we announce, and what we tell trackers about ourselves.
#[derive(Debug)]
pub struct Announcement {
    pub info_hash: Sha1,
    pub peer_id: PeerId,
    /// Where we listen for peers
    pub port: u16,
    pub config: TrackerConfig,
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

/// The torrent's trackers.
pub struct Trackers {
    urls: HashMap<TrackerId, TrackerUrl>,
    announcement: Announcement,
    client: reqwest::Client,
}

impl Trackers {
    /// Returns the ids too, in the same groups as `urls`.
    pub fn new(
        urls: Vec<Vec<TrackerUrl>>,
        announcement: Announcement,
        client: reqwest::Client,
    ) -> (Self, Vec<Vec<TrackerId>>) {
        let mut ids = TrackerIds::default();
        let mut by_id = HashMap::new();
        let mut add = |url| {
            let id = ids.next_id();
            by_id.insert(id, url);
            id
        };
        let groups = urls
            .into_iter()
            .map(|group| group.into_iter().map(&mut add).collect())
            .collect();
        let trackers = Self {
            urls: by_id,
            announcement,
            client,
        };
        (trackers, groups)
    }

    /// Does what [`Discovery::announce`](super::Discovery::announce) says.
    pub async fn announce(&self, announce: Announce) -> Result<AnnounceResponse> {
        let Announce {
            tracker,
            event,
            progress,
            token,
            timeout: limit,
        } = announce;
        let url = &self.urls[&tracker];
        let host = url.host();
        let config = &self.announcement.config;
        let request = AnnounceRequest {
            info_hash: self.announcement.info_hash.clone(),
            peer_id: self.announcement.peer_id.clone(),
            port: self.announcement.port,
            uploaded: progress.uploaded,
            downloaded: progress.downloaded,
            left: progress.left,
            event,
            token,
        };
        let exchange = url.announce(&self.client, &request, limit, config);
        match event {
            Some(AnnounceEvent::Stopped) => {
                info!("telling {host} we stopped");
                exchange
                    .await
                    .with_context(|| format!("failed to tell {host} we stopped"))
            }
            Some(AnnounceEvent::Started) | None => {
                info!("announcing to {host}...");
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
                Ok(response)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::time::Instant;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::bencoding::Value;
    use crate::core::NonZeroDuration;
    use crate::fixtures::{LOOPBACK, UdpTracker, soon};
    use crate::swarm::event::{Progress, TrackerToken};

    const PEER: &str = "1.2.3.4:1234";
    const OTHER_PEER: &str = "5.6.7.8:5678";
    const PORT: u16 = 6881;
    const SHORT: Duration = Duration::from_millis(100);
    /// Longer than any test waits
    const FOREVER: Duration = Duration::from_mins(1);

    const STARTED: Option<AnnounceEvent> = Some(AnnounceEvent::Started);
    const STOPPED: Option<AnnounceEvent> = Some(AnnounceEvent::Stopped);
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

    // What we do with them

    struct Announcing {
        trackers: Trackers,
        groups: Vec<Vec<TrackerId>>,
        /// How long each announce may take
        timeout: Duration,
    }

    impl Announcing {
        fn new(groups: Vec<Vec<Url>>, config: TrackerConfig) -> Self {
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
            let (trackers, groups) = Trackers::new(urls, announcement, reqwest::Client::new());
            Self {
                trackers,
                groups,
                timeout: Duration::from_secs(15),
            }
        }

        /// One group with a tracker at each path
        fn on(server: &MockServer, paths: &[&str], config: TrackerConfig) -> Self {
            Self::new(vec![urls(server, paths)], config)
        }

        /// To the tracker at `index` of the first group
        async fn announce(
            &self,
            index: usize,
            event: Option<AnnounceEvent>,
        ) -> Result<AnnounceResponse> {
            self.announce_as(None, index, event).await
        }

        /// The same, to a tracker that calls us `token`
        async fn announce_as(
            &self,
            token: Option<TrackerToken>,
            index: usize,
            event: Option<AnnounceEvent>,
        ) -> Result<AnnounceResponse> {
            let tracker = self.groups[0][index];
            self.send(Announce {
                tracker,
                event,
                progress: PROGRESS,
                token,
                timeout: self.timeout,
            })
            .await
        }

        async fn send(&self, announce: Announce) -> Result<AnnounceResponse> {
            soon(self.trackers.announce(announce)).await
        }
    }

    fn addresses(response: &AnnounceResponse) -> Vec<String> {
        response.peers.iter().map(ToString::to_string).collect()
    }

    fn urls(server: &MockServer, paths: &[&str]) -> Vec<Url> {
        let url = |path: &&str| format!("{}{path}", server.uri()).parse().unwrap();
        paths.iter().map(url).collect()
    }

    #[tokio::test]
    async fn announces_progress_and_what_the_tracker_calls_us() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let announcing = Announcing::on(
            &server,
            &["/announce?passkey=x%2F1"],
            TrackerConfig::default(),
        );

        let response = announcing.announce(0, STARTED).await.unwrap();
        assert_eq!(response.interval, Duration::from_secs(600));
        assert_eq!(addresses(&response), [PEER, OTHER_PEER]);
        assert_eq!(response.token, Some(TrackerToken(b"abc".to_vec())));
        for event in [None, STOPPED] {
            let token = response.token.clone();
            announcing.announce_as(token, 0, event).await.unwrap();
        }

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
            assert_eq!(answered.interval, Duration::from_secs(interval));
        }
    }

    #[tokio::test]
    async fn the_ids_are_in_the_same_groups_as_the_urls() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let groups = vec![urls(&server, &["/a", "/b"]), urls(&server, &["/c"])];
        let announcing = Announcing::new(groups, TrackerConfig::default());

        let sizes: Vec<_> = announcing.groups.iter().map(Vec::len).collect();
        assert_eq!(sizes, [2, 1]);
        for tracker in announcing.groups.iter().flatten() {
            let announce = Announce {
                tracker: *tracker,
                event: STARTED,
                progress: PROGRESS,
                token: None,
                timeout: announcing.timeout,
            };
            announcing.send(announce).await.unwrap();
        }
        assert_eq!(
            announces(&server).await,
            ["/a started -", "/b started -", "/c started -"]
        );
    }

    #[tokio::test]
    async fn a_request_that_hangs_ends_after_the_timeout() {
        let server = MockServer::start().await;
        answer(&server, peers(600).set_delay(FOREVER)).await;
        let mut announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());
        announcing.timeout = SHORT;
        let started = Instant::now();

        announcing.announce(0, STARTED).await.unwrap_err();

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
        let announcing = Announcing::new(vec![urls.to_vec()], TrackerConfig::default());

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
        let announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());

        let response = announcing.announce(0, STARTED).await.unwrap();

        assert_eq!(response.interval, Duration::from_secs(600));
        assert!(response.peers.is_empty());
        assert_eq!(response.token, None);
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
        let announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());

        let response = announcing.announce(0, STARTED).await.unwrap();
        assert_eq!(addresses(&response), [PEER]);

        let token = response.token;
        announcing.announce_as(token, 0, None).await.unwrap();
        let queries = queries(&server).await;
        assert!(queries[1].contains("&trackerid=%FF%00"), "{queries:?}");
    }

    #[tokio::test]
    async fn stopped_reports_the_progress_that_it_is_given() {
        let server = MockServer::start().await;
        answer(&server, peers(600)).await;
        let announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());

        let progress = Progress {
            uploaded: 111,
            downloaded: 222,
            left: 0,
        };
        let announce = Announce {
            tracker: announcing.groups[0][0],
            event: STOPPED,
            progress,
            token: None,
            timeout: announcing.timeout,
        };
        announcing.send(announce).await.unwrap();

        let queries = queries(&server).await;
        assert!(
            queries[0].contains("&uploaded=111&downloaded=222&left=0&"),
            "{queries:?}"
        );
    }

    #[tokio::test]
    async fn stopped_is_given_up_on_after_its_timeout() {
        let server = MockServer::start().await;
        answer(&server, peers(600).set_delay(FOREVER)).await;
        let mut announcing = Announcing::on(&server, &["/announce"], TrackerConfig::default());
        announcing.timeout = SHORT;
        let started = Instant::now();

        let error = announcing.announce(0, STOPPED).await.unwrap_err();

        assert!(started.elapsed() >= SHORT, "{:?}", started.elapsed());
        assert_eq!(announces(&server).await, ["/announce stopped -"]);
        let error = format!("{error:#}");
        let start = "failed to tell 127.0.0.1 we stopped: ";
        assert!(error.starts_with(start), "{error}");
    }

    /// So that a slow machine sends nothing twice
    fn without_resending() -> TrackerConfig {
        TrackerConfig {
            first_resend: NonZeroDuration::MAX,
            ..TrackerConfig::default()
        }
    }

    #[tokio::test]
    async fn a_udp_tracker_is_used_like_the_others() {
        let tracker = UdpTracker::start(LOOPBACK).await;
        let groups = vec![vec![tracker.url()]];
        let announcing = Announcing::new(groups, without_resending());
        let peer = b"\x20\x01\x0D\xB8\0\0\0\0\0\0\0\0\0\0\0\x01\x04\xD2";

        let packets = soon(async {
            let (response, first) =
                tokio::join!(announcing.announce(0, STARTED), tracker.serve(600, peer));
            let response = response.unwrap();
            assert_eq!(response.interval, Duration::from_secs(600));
            assert_eq!(addresses(&response), ["[2001:db8::1]:1234"]);
            let (response, second) =
                tokio::join!(announcing.announce(0, None), tracker.serve(600, b""));
            response.unwrap();
            let (response, last) =
                tokio::join!(announcing.announce(0, STOPPED), tracker.serve(600, b""));
            response.unwrap();
            [first, second, last]
        })
        .await;

        let events = packets.map(|packet| packet[83]);
        // Started, none and stopped
        assert_eq!(events, [2, 0, 3]);
    }

    #[tokio::test]
    async fn a_silent_udp_tracker_takes_the_whole_timeout() {
        let tracker = UdpTracker::start(LOOPBACK).await;
        let groups = vec![vec![tracker.url()]];
        let mut announcing = Announcing::new(groups, without_resending());
        announcing.timeout = SHORT;
        let started = Instant::now();

        announcing.announce(0, STARTED).await.unwrap_err();

        assert!(started.elapsed() >= SHORT, "{:?}", started.elapsed());
    }
}
