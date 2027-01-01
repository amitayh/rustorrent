//! Nothing here calls [`Client::start`], because it searches the real DHT.

use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::num::NonZeroUsize;
use std::path::Path;
use std::pin::pin;
use std::sync::Mutex;
use std::task::{Context, Wake, Waker};
use std::time::Duration;

use log::Level;
use mainline::{Dht, DhtBuilder, Id};
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};
use sha1::Digest;
use tokio::net::{TcpListener, UdpSocket};
use tokio::time::{Instant, sleep, timeout};
use tokio_stream::StreamExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

use super::*;
use crate::bencoding::Value;
use crate::core::{MaxRate, Rates, Sha1, TransferRate};
use crate::fixtures::{
    ALICE, LOOPBACK, Log, SlowDisk, TempDir, UdpTracker, alice, node_of, soon, test_metainfo,
    testnet, three_files, udp_port_is_free, unused_udp_port, with_one_blocking_thread,
};
use crate::metainfo::{FileEntry, Info, Visibility};
use crate::swarm::config::{SwarmConfig, UploadConfig};
use crate::swarm::stats::Phase;
use crate::transport::Tcp;

/// Short, so that no test waits long for a tick
const TICK: Duration = Duration::from_millis(20);

/// Longer than any test takes
const NEVER: Duration = Duration::from_hours(1);

/// Listens on a port that is free. Unchokes at every tick.
///
/// Every client here has one of these, so this starts the log too.
fn config(folder: &TempDir, tick_interval: Duration) -> Config {
    Log::start();
    Config {
        port: 0,
        swarm: SwarmConfig {
            tick_interval,
            uploading: UploadConfig {
                choking_interval: tick_interval,
                ..UploadConfig::default()
            },
            ..SwarmConfig::default()
        },
        ..Config::new(folder.path().into())
    }
}

/// A client that finds peers only through trackers.
async fn start(metainfo: Metainfo, config: Config) -> Result<Client> {
    Client::start_with(metainfo, config, offline()).await
}

/// A DHT node that knows no other, so it reaches nothing
fn offline() -> DhtBuilder {
    let mut builder = Dht::builder();
    builder.no_bootstrap().bind_address(Ipv4Addr::LOCALHOST);
    builder
}

/// A DHT node whose only entry point is this socket, which never answers. So the test
/// hears when the node starts.
async fn unanswered() -> (DhtBuilder, UdpSocket) {
    let entry = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut builder = Dht::builder();
    builder
        .bootstrap(&[entry.local_addr().unwrap()])
        .bind_address(Ipv4Addr::LOCALHOST);
    (builder, entry)
}

/// Why no client starts
async fn refusal(metainfo: Metainfo, config: Config) -> String {
    let refused = start(metainfo, config).await.err();
    format!("{:#}", refused.expect("it started"))
}

async fn completes(client: &Client) {
    let mut stats = client.stats();
    let seeding = stats.wait_for(|stats| stats.phase() == Phase::Seeding);
    soon(seeding).await.expect("the client ended");
}

/// Waits until the client has ended by itself, or was dropped.
async fn ends(mut stats: watch::Receiver<Stats>) {
    soon(async { while stats.changed().await.is_ok() {} }).await
}

fn assert_untouched(folder: &TempDir) {
    let mut entries = std::fs::read_dir(folder.path()).unwrap();
    assert!(entries.next().is_none(), "something is in the folder");
}

/// A tracker on this machine. It tells each peer about the ones that announced
/// before.
struct Tracker {
    server: MockServer,
}

impl Tracker {
    /// All its peers are at `ip`.
    async fn start(ip: IpAddr) -> Self {
        let server = MockServer::start().await;
        let known = Mutex::new(Vec::new());
        let answer = move |request: &Request| {
            let port = parameters(request)["port"].parse().unwrap();
            let mut known = known.lock().unwrap();
            let response = Value::dictionary()
                .with_entry("interval", Value::Integer(600))
                .with_entry("peers", Value::List(known.clone()));
            let peer = Value::dictionary()
                .with_entry("ip", Value::string(&ip.to_string()))
                .with_entry("port", Value::Integer(port));
            known.push(peer);
            ResponseTemplate::new(200).set_body_bytes(response.encode())
        };
        let mock = Mock::given(method("GET")).respond_with(answer);
        mock.mount(&server).await;
        Self { server }
    }

    /// The same torrent, on this tracker
    fn track(&self, mut metainfo: Metainfo) -> Metainfo {
        metainfo.trackers = vec![vec![self.server.uri().parse().unwrap()]];
        metainfo
    }

    /// All announces so far
    async fn announces(&self) -> Vec<HashMap<String, String>> {
        let requests = self.server.received_requests().await.unwrap();
        requests.iter().map(parameters).collect()
    }

    async fn has_heard(&self, announces: usize) {
        soon(async {
            while self.announces().await.len() < announces {
                sleep(TICK).await;
            }
        })
        .await
    }

    /// Starts a seeder, and waits until the tracker knows it.
    async fn seeder(&self, metainfo: Metainfo, config: Config) -> Client {
        let seeder = start(self.track(metainfo), config).await.unwrap();
        self.has_heard(1).await;
        seeder
    }
}

/// What a peer tells the tracker about itself
fn parameters(announce: &Request) -> HashMap<String, String> {
    announce.url.query_pairs().into_owned().collect()
}

#[tokio::test]
async fn a_wrong_number_of_pieces_is_refused() {
    let folder = TempDir::new("client");
    let mut metainfo = test_metainfo();
    metainfo.info.piece_hashes.pop();

    let error = refusal(metainfo, config(&folder, TICK)).await;

    assert!(error.contains("5 piece hashes"), "{error}");
    assert_untouched(&folder);
}

#[tokio::test]
async fn a_tick_interval_of_0_is_refused() {
    let folder = TempDir::new("client");

    let error = refusal(test_metainfo(), config(&folder, Duration::ZERO)).await;

    assert!(error.contains("tick interval"), "{error}");
}

#[tokio::test]
async fn retrying_without_a_pause_is_refused() {
    let folder = TempDir::new("client");
    let mut announcing = config(&folder, TICK);
    announcing.swarm.announcing.first_retry = Duration::ZERO;
    let mut resending = config(&folder, TICK);
    resending.tracker.first_resend = Duration::ZERO;
    let mut searching = config(&folder, TICK);
    searching.swarm.searching.first_retry = Duration::ZERO;
    let mut accepting = config(&folder, TICK);
    accepting.network.accept_retry = Duration::ZERO;
    let mut dialing = config(&folder, TICK);
    dialing.swarm.connecting.first_redial = Duration::ZERO;

    for (config, reason) in [
        (announcing, "retry announcing"),
        (resending, "send a request again"),
        (searching, "retry the DHT search"),
        (accepting, "retry accepting"),
        (dialing, "dial again"),
    ] {
        let error = refusal(test_metainfo(), config).await;
        assert!(error.contains(reason), "{error}");
    }
    assert_untouched(&folder);
}

#[tokio::test]
async fn a_rate_limit_below_1_byte_per_second_is_refused() {
    let folder = TempDir::new("client");
    let mut total_download = config(&folder, TICK);
    total_download.swarm.downloading.rates.total = MaxRate::AtMost(TransferRate::EMPTY);
    let mut total_upload = config(&folder, TICK);
    total_upload.swarm.uploading.rates.total = MaxRate::AtMost(TransferRate::EMPTY);
    let mut peer_download = config(&folder, TICK);
    peer_download.swarm.downloading.rates.per_peer = MaxRate::AtMost(TransferRate::EMPTY);
    let mut peer_upload = config(&folder, TICK);
    peer_upload.swarm.uploading.rates.per_peer =
        MaxRate::AtMost(TransferRate::new(1, Duration::from_secs(2)));

    for (config, limit) in [
        (total_download, "total download"),
        (total_upload, "total upload"),
        (peer_download, "download per peer"),
        (peer_upload, "upload per peer"),
    ] {
        let error = refusal(test_metainfo(), config).await;
        assert!(error.contains(limit), "{error}");
    }
    assert_untouched(&folder);
}

/// Before the files are checked, which can take long
#[tokio::test]
async fn a_port_that_is_taken_is_refused_before_anything_else() {
    let folder = TempDir::new("client");
    let port = Tcp::bind(0).await.unwrap();
    let taken = port.port().unwrap();

    let config = Config {
        port: taken,
        ..config(&folder, TICK)
    };
    let error = refusal(test_metainfo(), config).await;

    assert!(error.contains(&format!("port {taken}")), "{error}");
    assert_untouched(&folder);
}

#[tokio::test]
async fn downloads_from_a_peer_that_the_tracker_knows() {
    let tracker = Tracker::start(LOOPBACK).await;
    let (seeder_folder, folder) = (TempDir::with_alice("client"), TempDir::new("client"));
    let config = |folder| config(folder, TICK);
    let seeder = tracker
        .seeder(test_metainfo(), config(&seeder_folder))
        .await;
    let leecher = start(tracker.track(test_metainfo()), config(&folder)).await;

    let leecher = leecher.unwrap();
    completes(&leecher).await;
    soon(leecher.stop()).await.unwrap();
    soon(seeder.stop()).await.unwrap();

    assert!(std::fs::read(folder.path().join(ALICE)).unwrap() == alice());
}

/// How long a download takes with these limits on the seeder and on the leecher
async fn download_time(upload: Rates, download: Rates) -> Duration {
    let tracker = Tracker::start(LOOPBACK).await;
    let (seeder_folder, folder) = (TempDir::with_alice("client"), TempDir::new("client"));
    let mut seeder_config = config(&seeder_folder, TICK);
    seeder_config.swarm.uploading.rates = upload;
    let seeder = tracker.seeder(test_metainfo(), seeder_config).await;

    let started = Instant::now();
    let mut leecher_config = config(&folder, TICK);
    leecher_config.swarm.downloading.rates = download;
    let leecher = start(tracker.track(test_metainfo()), leecher_config).await;
    let leecher = leecher.unwrap();
    completes(&leecher).await;
    let elapsed = started.elapsed();

    soon(leecher.stop()).await.unwrap();
    soon(seeder.stop()).await.unwrap();
    elapsed
}

/// A limit for all peers together, and the same one for each peer
fn limits() -> [Rates; 2] {
    // The first 70,000 bytes are free, and so is the last block, which has 16,384 at
    // most. The other 84,213 take 1.2 seconds.
    let limit = MaxRate::AtMost(TransferRate::from_bytes_per_second(70_000));
    [
        Rates {
            total: limit,
            ..Rates::default()
        },
        Rates {
            per_peer: limit,
            ..Rates::default()
        },
    ]
}

async fn assert_takes_a_second(upload: Rates, download: Rates) {
    let elapsed = download_time(upload, download).await;
    assert!(
        elapsed >= Duration::from_secs(1),
        "{elapsed:?} with uploads at {upload:?} and downloads at {download:?}"
    );
}

#[tokio::test]
async fn a_seeder_keeps_to_its_upload_limits() {
    let [total, per_peer] = limits().map(|upload| assert_takes_a_second(upload, Rates::default()));
    tokio::join!(total, per_peer);
}

#[tokio::test]
async fn a_leecher_keeps_to_its_download_limits() {
    let [total, per_peer] =
        limits().map(|download| assert_takes_a_second(Rates::default(), download));
    tokio::join!(total, per_peer);
}

#[tokio::test]
async fn downloads_from_a_peer_that_a_udp_tracker_knows() {
    let tracker = UdpTracker::start(LOOPBACK).await;
    let (seeder_folder, folder) = (TempDir::with_alice("client"), TempDir::new("client"));
    let config = |folder| {
        let mut config = config(folder, TICK);
        // So that a slow machine sends nothing twice
        config.tracker.first_resend = Duration::MAX;
        config
    };
    let mut metainfo = test_metainfo();
    metainfo.trackers = vec![vec![tracker.url()]];

    let seeder = start(metainfo.clone(), config(&seeder_folder))
        .await
        .unwrap();
    let announce = soon(tracker.serve(600, b"")).await;
    let port = &announce[96..];
    let peer = [&Ipv6Addr::LOCALHOST.octets(), port].concat();
    let leecher = start(metainfo, config(&folder)).await.unwrap();
    soon(tracker.serve(600, &peer)).await;

    completes(&leecher).await;
    for client in [leecher, seeder] {
        let (stopped, _) = soon(async { tokio::join!(client.stop(), tracker.serve(0, b"")) }).await;
        stopped.unwrap();
    }
}

#[tokio::test]
async fn downloads_from_a_peer_that_the_dht_knows() {
    let testnet = testnet();
    let (seeder_folder, folder) = (TempDir::with_alice("client"), TempDir::new("client"));
    let start = |folder| {
        let mut config = config(folder, TICK);
        // The first search may come before the other client is on the DHT
        config.swarm.searching.first_retry = TICK;
        Client::start_with(test_metainfo(), config, node_of(&testnet))
    };
    let seeder = start(&seeder_folder).await.unwrap();
    let leecher = start(&folder).await.unwrap();

    completes(&leecher).await;

    let info_hash = Id::from(test_metainfo().info.info_hash.0);
    let mut peers = testnet.nodes[0].clone().as_async().get_peers(info_hash);
    assert!(soon(peers.next()).await.is_some(), "it is another torrent");
    soon(leecher.stop()).await.unwrap();
    soon(seeder.stop()).await.unwrap();
}

#[tokio::test]
async fn downloads_from_a_peer_that_the_tracker_of_the_second_tier_knows() {
    let tracker = Tracker::start(LOOPBACK).await;
    let (seeder_folder, folder) = (TempDir::with_alice("client"), TempDir::new("client"));
    let config = |folder| config(folder, TICK);
    let seeder = tracker
        .seeder(test_metainfo(), config(&seeder_folder))
        .await;
    // Connects, but never answers
    let silent = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", silent.local_addr().unwrap());
    let mut metainfo = tracker.track(test_metainfo());
    metainfo.trackers.insert(0, vec![url.parse().unwrap()]);

    let leecher = start(metainfo, config(&folder)).await.unwrap();

    completes(&leecher).await;
    soon(leecher.stop()).await.unwrap();
    soon(seeder.stop()).await.unwrap();
}

#[tokio::test]
async fn a_private_torrent_is_announced_only_to_one_of_its_trackers() {
    let tracker = Tracker::start(LOOPBACK).await;
    let second_tier = Tracker::start(LOOPBACK).await;
    let folder = TempDir::new("client");
    let mut metainfo = tracker.track(test_metainfo());
    let url = second_tier.server.uri().parse().unwrap();
    metainfo.trackers.push(vec![url]);
    metainfo.info.visibility = Visibility::Private;

    let (dht, entry) = unanswered().await;
    let client = Client::start_with(metainfo, config(&folder, TICK), dht).await;
    let client = client.unwrap();

    tracker.has_heard(1).await;
    // Time for a search to send something
    sleep(10 * TICK).await;
    soon(client.stop()).await.unwrap();
    assert!(second_tier.announces().await.is_empty());
    // What came at any time before is still in the socket's buffer
    let mut packet = [0; 1024];
    let heard = timeout(TICK, entry.recv_from(&mut packet)).await;
    assert!(heard.is_err(), "it is on the DHT");
}

#[tokio::test]
async fn stop_returns_once_the_tracker_got_stopped_and_the_last_stats() {
    const FIVE_PIECES: usize = 5 * 32 * 1024;
    let tracker = Tracker::start(LOOPBACK).await;
    let (seeder_folder, folder) = (TempDir::new("client"), TempDir::new("client"));
    let text = &alice()[..FIVE_PIECES];
    std::fs::write(seeder_folder.path().join(ALICE), text).unwrap();
    let seeder_config = config(&seeder_folder, TICK);
    let seeder = tracker.seeder(test_metainfo(), seeder_config).await;

    // It publishes nothing until the end, because it doesn't get the last piece
    let config = config(&folder, NEVER);
    let leecher = start(tracker.track(test_metainfo()), config).await.unwrap();
    let mut stats = leecher.stats();
    soon(async {
        while std::fs::read(folder.path().join(ALICE)).unwrap()[..FIVE_PIECES] != *text {
            sleep(TICK).await;
        }
    })
    .await;
    assert!(!stats.has_changed().unwrap());
    soon(leecher.stop()).await.unwrap();

    let announces = tracker.announces().await;
    let last = announces.last().unwrap();
    assert_eq!(last["event"], "stopped");
    assert_eq!(last["downloaded"], FIVE_PIECES.to_string());
    assert_eq!(last["left"], (alice().len() - FIVE_PIECES).to_string());
    assert_eq!(stats.borrow_and_update().completed_pieces, 5);
    soon(seeder.stop()).await.unwrap();
}

#[tokio::test]
async fn the_port_is_free_after_the_stop() {
    let folder = TempDir::new("client");
    let port = Tcp::bind(0).await.unwrap().port().unwrap();
    let config = Config {
        port,
        ..config(&folder, TICK)
    };
    let client = start(test_metainfo(), config).await.unwrap();
    assert!(Tcp::bind(port).await.is_err(), "nobody listens");

    soon(client.stop()).await.unwrap();

    Tcp::bind(port).await.expect("it still listens");
}

/// It ends whatever the disk does next.
#[tokio::test]
async fn a_client_that_fails_ends_by_itself_and_stop_says_why() {
    let tracker = Tracker::start(LOOPBACK).await;
    let seeder_folder = TempDir::with_alice("client");
    let seeder_config = config(&seeder_folder, TICK);
    let seeder = tracker.seeder(test_metainfo(), seeder_config).await;
    let metainfo = tracker.track(three_files());

    // The leecher has a disk of its own
    let leeching = spawn_blocking(|| {
        with_one_blocking_thread(async move {
            let folder = TempDir::with_read_only_part("client");
            let mut config = config(&folder, TICK);
            config.swarm.downloading.max_concurrent_stores = NonZeroUsize::MIN;
            let leecher = start(metainfo, config).await.unwrap();
            let disk = SlowDisk::occupy().await;
            let mut stats = leecher.stats();
            let all = stats.wait_for(|stats| stats.download.bytes == alice().len() as u64);
            soon(all).await.expect("the client ended");

            // The disk gets to one piece, and then it hangs
            let _hanging = SlowDisk::queue();
            drop(disk);
            ends(leecher.stats()).await;
            // Both have started, and one has stopped
            tracker.has_heard(3).await;
            assert_eq!(tracker.announces().await[2]["event"], "stopped");
            let error = soon(leecher.stop()).await.expect_err("it did not fail");

            let error = format!("{error:#}");
            assert!(error.contains("failed to store piece 0"), "{error}");
            assert!(error.contains("part1.txt"), "{error}");
            // While the tracker is still ours: other tests use its server after that
            soon(seeder.stop()).await.unwrap();
        })
    });
    leeching.await.unwrap();
}

/// Whoever wakes this panics.
struct Alarm;

impl Wake for Alarm {
    fn wake(self: Arc<Self>) {
        panic!("this alarm is part of the test");
    }
}

#[tokio::test]
async fn a_panic_in_the_loop_is_a_failure_like_any_other() {
    let log = Log::start();
    let tracker = Tracker::start(LOOPBACK).await;
    let (seeder_folder, folder) = (TempDir::with_alice("client"), TempDir::new("client"));
    let seeder_config = config(&seeder_folder, TICK);
    let seeder = tracker.seeder(test_metainfo(), seeder_config).await;
    let config = config(&folder, TICK);
    let leecher = start(tracker.track(test_metainfo()), config).await.unwrap();
    // So the tracker has answered it
    completes(&leecher).await;

    // The loop wakes it when it publishes the next stats
    let mut stats = leecher.stats();
    stats.mark_unchanged();
    let alarm = Waker::from(Arc::new(Alarm));
    let mut changed = pin!(stats.changed());
    let polled = changed.as_mut().poll(&mut Context::from_waker(&alarm));
    assert!(polled.is_pending());

    // Nobody else waits for the stats meanwhile. The panic keeps tokio from waking the
    // others too.
    let words = "this alarm is part of the test";
    soon(async {
        while log.levels_of(words).is_empty() {
            sleep(TICK).await;
        }
    })
    .await;
    ends(leecher.stats()).await;
    let error = soon(leecher.stop()).await.expect_err("it did not fail");

    assert!(format!("{error:#}").contains(words), "{error:#}");
    assert_eq!(log.levels_of(words), [Level::Error]);
    // Nobody told the tracker. It knows that both have started.
    assert_eq!(tracker.announces().await.len(), 2);
    soon(seeder.stop()).await.unwrap();
}

#[test]
fn a_check_that_waits_for_its_turn_never_starts_after_a_drop() {
    with_one_blocking_thread(async {
        let folder = TempDir::new("client");
        let disk = SlowDisk::occupy().await;
        let starting = start(test_metainfo(), config(&folder, TICK));
        let started = timeout(5 * TICK, starting).await;
        assert!(started.is_err(), "it did not wait for the disk");

        drop(disk);
        // Behind the check
        SlowDisk::occupy().await;
        assert_untouched(&folder);
    });
}

#[tokio::test]
async fn dropping_it_stops_everything() {
    let tracker = Tracker::start(LOOPBACK).await;
    let folder = TempDir::new("client");
    let (mut dht, entry) = unanswered().await;
    let dht_port = unused_udp_port();
    // The search waits for an answer all through the test, and has the node
    dht.port(dht_port).request_timeout(NEVER);
    let metainfo = tracker.track(test_metainfo());
    let client = Client::start_with(metainfo, config(&folder, TICK), dht).await;
    let client = client.unwrap();
    tracker.has_heard(1).await;
    let port = tracker.announces().await[0]["port"].parse().unwrap();
    let mut packet = [0; 1024];
    soon(entry.recv_from(&mut packet)).await.unwrap();
    assert!(Tcp::bind(port).await.is_err(), "nobody listens");

    let stats = client.stats();
    drop(client);

    ends(stats).await;
    udp_port_is_free(dht_port).await;
    soon(async {
        while Tcp::bind(port).await.is_err() {
            sleep(TICK).await;
        }
    })
    .await;
}

/// Writes `size` seeded random bytes to `path`, one piece at a time, and
/// returns the hashes of the pieces. The same seed gives the same file.
fn write_random_file(path: &Path, size: usize, piece_size: usize, seed: u64) -> Vec<Sha1> {
    let mut rng = StdRng::seed_from_u64(seed);
    let mut file = File::create(path).unwrap();
    let mut data = vec![0; piece_size];
    let hashes = (0..size)
        .step_by(piece_size)
        .map(|offset| {
            let data = &mut data[..piece_size.min(size - offset)];
            rng.fill_bytes(data);
            file.write_all(data).unwrap();
            Sha1(sha1::Sha1::digest(data).into())
        })
        .collect();
    // So the file is not still being flushed while a test is timed
    file.sync_all().unwrap();
    hashes
}

/// Asserts that the file at `path` is made of exactly these pieces.
fn assert_pieces(path: &Path, size: usize, piece_size: usize, hashes: &[Sha1]) {
    let mut file = File::open(path).unwrap();
    assert_eq!(file.metadata().unwrap().len(), size as u64);
    let mut data = vec![0; piece_size];
    for (piece, hash) in hashes.iter().enumerate() {
        let data = &mut data[..piece_size.min(size - piece * piece_size)];
        file.read_exact(data).unwrap();
        let actual = Sha1(sha1::Sha1::digest(data).into());
        assert_eq!(&actual, hash, "piece {piece} differs");
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "speed measurement: run in release mode, with --ignored --nocapture"]
async fn loopback_speed() {
    const SIZE: usize = 2 << 30;
    const PIECE_SIZE: usize = 256 << 10;
    const NAME: &str = "random.bin";
    // Short, so that waiting for a tick doesn't blur the result
    const INTERVAL: Duration = Duration::from_millis(50);

    let seeder_folder = TempDir::new("speed-seeder");
    let folder = TempDir::new("speed-leecher");
    let hashes = write_random_file(&seeder_folder.path().join(NAME), SIZE, PIECE_SIZE, 0);

    let metainfo = Metainfo {
        info: Info {
            info_hash: Sha1([1; 20]),
            piece_length: PIECE_SIZE,
            piece_hashes: hashes.clone(),
            files: vec![FileEntry {
                path: NAME.into(),
                size: SIZE,
                md5sum: None,
            }],
            visibility: Visibility::Public,
        },
        ..test_metainfo()
    };
    // Alone, so no other test has the same port
    let tracker = Tracker::start(Ipv4Addr::LOCALHOST.into()).await;
    let seeder_config = config(&seeder_folder, INTERVAL);
    let seeder = tracker.seeder(metainfo.clone(), seeder_config).await;
    let config = config(&folder, INTERVAL);
    let leecher = start(tracker.track(metainfo), config).await.unwrap();

    let started = Instant::now();
    let (mut stats, mut seeder_stats) = (leecher.stats(), seeder.stats());
    let ended = timeout(Duration::from_mins(10), async {
        tokio::select! {
            _ = stats.wait_for(|stats| stats.phase() == Phase::Seeding) => {}
            // Only when the seeder has ended
            _ = seeder_stats.wait_for(|_| false) => {}
        }
    })
    .await;
    let elapsed = started.elapsed();

    // If one of them has failed, this says why
    seeder.stop().await.expect("the seeder failed");
    leecher.stop().await.expect("the leecher failed");
    ended.expect("the leecher did not complete in time");

    assert_pieces(&folder.path().join(NAME), SIZE, PIECE_SIZE, &hashes);
    let mib_per_second = (SIZE >> 20) as f64 / elapsed.as_secs_f64();
    println!("loopback_speed: {mib_per_second:.1} MiB/s ({elapsed:.2?})");
}
