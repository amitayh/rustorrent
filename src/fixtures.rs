//! What the tests of several modules use: the Alice torrent, folders for its files, a
//! disk that hangs, a UDP tracker, a DHT, and the log.

use std::fs::Permissions;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::ops::Range;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{LazyLock, Mutex, mpsc};
use std::time::Duration;

use env_logger::{Env, Logger};
use log::{Level, Metadata, Record};
use mainline::{Dht, DhtBuilder, Testnet};
use tokio::net::UdpSocket;
use tokio::sync::oneshot;
use tokio::task::spawn_blocking;
use tokio::time::{sleep, timeout};
use url::Url;

use crate::core::{MaxRate, Md5, NonZeroDuration, RateCap, Sha1, TransferRate};
use crate::metainfo::{FileEntry, Info, Metainfo, Visibility};

/// Where a test dials another client that listens on all addresses.
///
/// Not 127.0.0.1: macOS can give the same port to a server that listens only there,
/// like the mock tracker of another test. The dial would end up at that one.
pub const LOOPBACK: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);

/// For what should happen: long, so that a starved machine passes too
pub const PATIENCE: Duration = Duration::from_secs(10);

/// Waits for `what`, but not for longer than [`PATIENCE`].
pub async fn soon<R>(what: impl Future<Output = R>) -> R {
    timeout(PATIENCE, what).await.expect("it takes too long")
}

pub const fn non_zero_duration(duration: Duration) -> NonZeroDuration {
    NonZeroDuration::new(duration).unwrap()
}

pub fn at_most(rate: TransferRate) -> MaxRate {
    MaxRate::AtMost(RateCap::new(rate).unwrap())
}

/// The file with the text of "Alice in Wonderland"
pub const ALICE: &str = "alice_in_wonderland.txt";

/// The text as three files, so that pieces 1 and 4 are in two of them
pub const PARTS: [(&str, Range<usize>); 3] = [
    ("part1.txt", 0..40_000),
    ("chapters/part2.txt", 40_000..140_000),
    ("part3.txt", 140_000..170_597),
];

/// The whole text: 170,597 bytes
pub fn alice() -> Vec<u8> {
    std::fs::read(Path::new("assets").join(ALICE)).unwrap()
}

/// The text as one file, in 6 pieces of 32 KiB. The last one is shorter.
///
/// The tracker is on this machine and doesn't answer, so no test can reach another
/// machine by mistake.
pub fn test_metainfo() -> Metainfo {
    Metainfo {
        trackers: vec![vec!["http://127.0.0.1:1/announce".parse().unwrap()]],
        info: Info {
            info_hash: Sha1::from_hex("e90cf5ec83e174d7dcb94821560dac201ae1f663").unwrap(),
            piece_length: 1024 * 32,
            piece_hashes: vec![
                Sha1::from_hex("35d2d43083c603e8afdf9762a6bb29ad6e12d216").unwrap(),
                Sha1::from_hex("e0abb4bae6a0bd01fa554138a83450371d552917").unwrap(),
                Sha1::from_hex("6bf99993625de463dd7c2c584c7c590767762058").unwrap(),
                Sha1::from_hex("0656e1ab2f59bf11f0c11fcbd3c0cab87326ab53").unwrap(),
                Sha1::from_hex("5be107ddea900b7710f619beafe81a14164d3dee").unwrap(),
                Sha1::from_hex("08a840f1713e297bf07c077fd76e5476ed9b9edd").unwrap(),
            ],
            files: vec![FileEntry {
                path: ALICE.into(),
                size: 170597,
                md5sum: Some(Md5::from_hex("1399df3245f0d70f4b25d4ae748f008e").unwrap()),
            }],
            visibility: Visibility::Public,
        },
    }
}

/// The same pieces as in [`test_metainfo`], but the files are [`PARTS`].
pub fn three_files() -> Metainfo {
    let mut metainfo = test_metainfo();
    metainfo.info.files = PARTS
        .iter()
        .map(|(path, range)| FileEntry {
            path: format!("alice/{path}").into(),
            size: range.len(),
            md5sum: None,
        })
        .collect();
    metainfo
}

/// An empty folder in the system's temp folder, removed on drop.
pub struct TempDir(PathBuf);

impl TempDir {
    /// `name` is part of the path. Several folders can have the same.
    pub fn new(name: &str) -> Self {
        static FOLDERS: AtomicUsize = AtomicUsize::new(0);
        let number = FOLDERS.fetch_add(1, Ordering::Relaxed);
        let process = std::process::id();
        let path = std::env::temp_dir().join(format!("rustorrent-{name}-{process}-{number}"));
        // An earlier process can have had the same id
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// Has the whole text in one file.
    pub fn with_alice(name: &str) -> Self {
        let folder = Self::new(name);
        std::fs::write(folder.path().join(ALICE), alice()).unwrap();
        folder
    }

    /// For [`three_files`], where the first has other contents and is read-only.
    /// Pieces 0 and 1 can't be written.
    pub fn with_read_only_part(name: &str) -> Self {
        let folder = Self::new(name);
        let part1 = folder.path().join("alice/part1.txt");
        std::fs::create_dir_all(part1.parent().unwrap()).unwrap();
        std::fs::write(&part1, vec![b'x'; 40_000]).unwrap();
        std::fs::set_permissions(&part1, Permissions::from_mode(0o444)).unwrap();
        folder
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs a test with a single thread for blocking work.
pub fn with_one_blocking_thread(test: impl Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(test);
}

/// Occupies the only thread for blocking work, as a disk that is slow or hangs would.
pub struct SlowDisk {
    /// Dropping this gives the thread back
    _busy: mpsc::Sender<()>,
}

impl SlowDisk {
    /// Returns when all the work before this is done, and the thread is occupied.
    pub async fn occupy() -> Self {
        Self::queue().await.unwrap()
    }

    /// Goes behind the work that is waiting now.
    pub fn queue() -> oneshot::Receiver<Self> {
        let (started, has_started) = oneshot::channel();
        spawn_blocking(move || {
            let (busy, wait) = mpsc::channel();
            if started.send(Self { _busy: busy }).is_ok() {
                let _ = wait.recv();
            }
        });
        has_started
    }
}

/// A UDP tracker on this machine. It does nothing by itself: the test receives what we
/// send, and answers.
pub struct UdpTracker(UdpSocket);

/// What a [`UdpTracker`] received
pub struct UdpRequest {
    pub packet: Vec<u8>,
    pub from: SocketAddr,
}

impl UdpTracker {
    pub async fn start(ip: IpAddr) -> Self {
        Self(UdpSocket::bind((ip, 0)).await.unwrap())
    }

    pub fn addr(&self) -> SocketAddr {
        self.0.local_addr().unwrap()
    }

    pub fn url(&self) -> Url {
        format!("udp://{}/announce", self.addr()).parse().unwrap()
    }

    pub async fn receive(&self) -> UdpRequest {
        let mut packet = vec![0; 1024];
        let (len, from) = self.0.recv_from(&mut packet).await.unwrap();
        packet.truncate(len);
        UdpRequest { packet, from }
    }

    pub async fn send(&self, packet: &[u8], to: SocketAddr) {
        self.0.send_to(packet, to).await.unwrap();
    }

    /// Sends what an answer to `request` starts with, and then `body`.
    pub async fn answer(&self, request: &UdpRequest, body: &[u8]) {
        let packet = [&request.packet[8..16], body].concat();
        self.send(&packet, request.from).await;
    }

    /// Answers one whole announce, and returns what it said.
    pub async fn serve(&self, interval: u32, peers: &[u8]) -> Vec<u8> {
        let connect = self.receive().await;
        self.answer(&connect, &[7; 8]).await;
        let announce = self.receive().await;
        let body = [&interval.to_be_bytes()[..], &[0; 8], peers].concat();
        self.answer(&announce, &body).await;
        announce.packet
    }
}

/// A DHT on this machine. It ends when this is dropped.
pub fn testnet() -> Testnet {
    Testnet::builder(10).build().expect("no testnet")
}

/// Every lookup takes as long as its timeout, because some node never answers.
pub fn node_of(testnet: &Testnet) -> DhtBuilder {
    let mut builder = Dht::builder();
    builder
        .bootstrap(&testnet.bootstrap)
        .bind_address(Ipv4Addr::LOCALHOST)
        .request_timeout(Duration::from_millis(300));
    builder
}

/// A UDP port on 127.0.0.1 that was free a moment ago
pub fn unused_udp_port() -> u16 {
    let socket = std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    socket.local_addr().unwrap().port()
}

/// Waits until nobody has this UDP port on 127.0.0.1.
pub async fn udp_port_is_free(port: u16) {
    soon(async {
        while std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).is_err() {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
}

/// What all tests log together. A test looks for words that are only in its own lines,
/// such as the path of its folder.
///
/// Also prints the lines that `RUST_LOG` asks for. There is one logger for all the tests
/// of a run, so this has to do both.
pub struct Log {
    lines: Mutex<Vec<(Level, String)>>,
    printer: Logger,
}

/// The lines of lower levels are not kept: there is one for every message.
const KEPT: Level = Level::Info;

static LOG: LazyLock<Log> = LazyLock::new(|| Log {
    lines: Mutex::new(Vec::new()),
    // Without `RUST_LOG`, the errors that tests cause on purpose would be printed
    printer: Logger::from_env(Env::default().default_filter_or("off")),
});

impl Log {
    /// From here on, every line down to `info` is kept.
    pub fn start() -> &'static Self {
        let log = &*LOG;
        // An error means that another test was first
        let _ = log::set_logger(log);
        log::set_max_level(log.printer.filter().max(KEPT.to_level_filter()));
        log
    }

    /// The level of each line that has `words` in it
    pub fn levels_of(&self, words: &str) -> Vec<Level> {
        let lines = self.lines.lock().unwrap();
        let found = lines.iter().filter(|(_, line)| line.contains(words));
        found.map(|(level, _)| *level).collect()
    }
}

impl log::Log for Log {
    fn enabled(&self, _: &Metadata) -> bool {
        true
    }

    fn log(&self, record: &Record) {
        if record.level() <= KEPT {
            let line = (record.level(), record.args().to_string());
            self.lines.lock().unwrap().push(line);
        }
        self.printer.log(record);
    }

    fn flush(&self) {}
}
