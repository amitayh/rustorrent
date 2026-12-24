mod config;
mod context;
#[allow(dead_code)]
mod event_loop;
mod notification;
mod stats;
mod timers;

pub use config::*;
pub use context::*;
pub use notification::*;
pub use stats::*;
use timers::Timers;

use std::sync::Arc;

use anyhow::Context;
use bit_set::BitSet;
use log::trace;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio_util::sync::CancellationToken;

use crate::command::CommandExecutor;
use crate::event::{Event, EventHandler};
use crate::peer::transport::{PeerConnector, PeerListener};
use crate::storage::TorrentFiles;

pub struct Client {
    pub notifications: Receiver<Notification>,
    join_handle: tokio::task::JoinHandle<()>,
}

impl Client {
    pub fn spawn<L, C>(
        listener: L,
        connector: C,
        context: Arc<TorrentContext>,
        seeding: bool,
        cancellation_token: CancellationToken,
    ) -> anyhow::Result<Self>
    where
        L: PeerListener,
        C: PeerConnector,
    {
        let has_pieces = {
            let total_pieces = context.metainfo.info.total_pieces();
            if seeding {
                BitSet::from_iter(0..total_pieces)
            } else {
                BitSet::with_capacity(total_pieces)
            }
        };
        let folder = &context.config.download_path;
        let info = &context.metainfo.info;
        let storage = if seeding {
            TorrentFiles::open(info, folder)
        } else {
            TorrentFiles::create(info, folder)
        }
        .with_context(|| format!("failed to open storage in {}", folder.display()))?;
        let storage = Arc::new(storage);

        let (tx, rx) = mpsc::channel(context.config.channel_buffer);
        let join_handle = tokio::spawn(async move {
            run(
                listener,
                connector,
                context,
                storage,
                has_pieces,
                tx,
                cancellation_token,
            )
            .await
        });

        Ok(Self {
            notifications: rx,
            join_handle,
        })
    }

    pub async fn join(self) -> anyhow::Result<()> {
        self.join_handle.await?;
        Ok(())
    }
}

async fn run<L, C>(
    listener: L,
    connector: C,
    context: Arc<TorrentContext>,
    storage: Arc<TorrentFiles>,
    has_pieces: BitSet,
    notifications: Sender<Notification>,
    cancellation_token: CancellationToken,
) where
    L: PeerListener,
    C: PeerConnector,
{
    let (tx, mut rx) = mpsc::channel(context.config.events_buffer);
    let mut handler = EventHandler::new(Arc::clone(&context), has_pieces);
    let mut executor = CommandExecutor::new(
        Arc::clone(&context),
        tx,
        notifications,
        connector,
        storage,
        cancellation_token.clone(),
    );
    let mut timers = Timers::new(&context.config);

    let mut running = true;
    while running {
        let event = tokio::select! {
            _ = cancellation_token.cancelled() => Event::ShutdownRequested,
            event = timers.tick() => event,
            Some(event) = rx.recv() => event,
            res = listener.accept() => match res {
                Ok((socket, addr)) => Event::ConnectionAccepted(addr, socket),
                Err(err) => {
                    log::warn!("failed to accept incoming connection: {}", err);
                    continue;
                }
            }
        };
        trace!("handling event: {:?}", &event);
        for command in handler.handle(event) {
            trace!("command to perform: {:?}", &command);
            if executor.execute(command).is_break() {
                running = false;
            }
        }
    }

    // Nobody reads events any more: close the queue so tasks that are still
    // reporting (such as a peer's final `Disconnected`) fail fast instead of
    // waiting forever for room.
    drop(rx);
    executor.join().await;
}

#[cfg(test)]
pub mod tests {
    use crate::peer::transport::{TcpConnector, TcpListenerAdapter};
    use std::fs::File;
    use std::io::{Read, Write};
    use std::path::{Path, PathBuf};
    use std::time::Instant;
    use std::{net::SocketAddr, time::Duration};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use rand::{RngCore, SeedableRng, rngs::StdRng};
    use sha1::Digest;
    use url::Url;
    use wiremock::{
        Mock, MockServer, Request, ResponseTemplate,
        matchers::{method, path},
    };

    use crate::{
        bencoding::Value,
        core::{Encoder, Md5, Sha1},
        metainfo::{FileEntry, FileLayout, Info, Metainfo},
    };

    use super::*;

    /// An empty directory in the system temp dir, removed on drop.
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("rustorrent-{}-{}", name, std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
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

    pub fn test_config(download_path: impl Into<PathBuf>) -> Config {
        Config::new(download_path.into())
            .with_keep_alive_interval(Duration::from_secs(5))
            .with_unchoking_interval(Duration::from_secs(1))
            .with_optimistic_unchoking_cycle(2)
    }

    /// The test torrent with the default config
    pub fn create_context() -> TorrentContext {
        context_with(Config::new("/tmp".into()))
    }

    /// The test torrent with the given config
    pub fn context_with(config: Config) -> TorrentContext {
        TorrentContext {
            metainfo: test_metainfo(),
            config,
        }
    }

    pub fn test_metainfo() -> Metainfo {
        test_metainfo_with_announce_url("https://foo.bar".try_into().unwrap())
    }

    pub fn test_metainfo_with_announce_url(announce_url: Url) -> Metainfo {
        Metainfo {
            announce: announce_url,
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
                file_layout: FileLayout::SingleFile {
                    name: "alice_in_wonderland.txt".to_string(),
                    size: 170597,
                    md5sum: Some(Md5::from_hex("1399df3245f0d70f4b25d4ae748f008e").unwrap()),
                },
            },
        }
    }

    /// The server must outlive the test: wiremock returns a dropped server to a
    /// shared pool, where another test can take it over and remount its mocks.
    async fn mock_tracker(peers: &[SocketAddr]) -> (MockServer, Url) {
        let mock_tracker = MockServer::start().await;
        let peers = Value::List(peers.iter().map(peer_entry).collect());
        Mock::given(method("GET"))
            .and(path("/announce"))
            .respond_with(move |_: &Request| {
                let response = Value::dictionary()
                    .with_entry("complete", Value::Integer(1))
                    .with_entry("incomplete", Value::Integer(1))
                    .with_entry("interval", Value::Integer(600))
                    .with_entry("peers", peers.clone());

                let mut responses_bytes = Vec::new();
                response.encode(&mut responses_bytes).unwrap();

                ResponseTemplate::new(200).set_body_bytes(responses_bytes)
            })
            .mount(&mock_tracker)
            .await;

        let url = Url::parse(&format!("{}/announce", mock_tracker.uri())).unwrap();
        (mock_tracker, url)
    }

    fn peer_entry(addr: &SocketAddr) -> Value {
        Value::dictionary()
            .with_entry("ip", Value::string(&addr.ip().to_string()))
            .with_entry("port", Value::Integer(addr.port().into()))
    }

    /// Same pieces as the single-file torrent, split over three files so that
    /// pieces 1 and 4 cross file boundaries.
    fn multi_file_metainfo(announce_url: Url) -> Metainfo {
        let mut metainfo = test_metainfo_with_announce_url(announce_url);
        let entry = |path: &str, size| FileEntry {
            path: path.into(),
            size,
            md5sum: None,
        };
        metainfo.info.file_layout = FileLayout::MultiFile {
            directory_name: "alice".to_string(),
            files: vec![
                entry("part1.txt", 40000),
                entry("chapters/part2.txt", 100000),
                entry("part3.txt", 30597),
            ],
        };
        metainfo
    }

    /// Runs a tracker, a seeder serving `seeder_folder` and a leecher downloading
    /// into `leecher_folder`, until the leecher completes; then shuts both down.
    async fn run_swarm(metainfo: fn(Url) -> Metainfo, seeder_folder: &Path, leecher_folder: &Path) {
        let _ = env_logger::try_init();

        let seeder_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let leecher_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let seeder_addr = seeder_listener.local_addr().unwrap();
        let (_tracker, announce_url) = mock_tracker(&[seeder_addr]).await;

        let cancellation_token = CancellationToken::new();
        let seeder_handle = Client::spawn(
            TcpListenerAdapter(seeder_listener),
            TcpConnector,
            Arc::new(TorrentContext {
                metainfo: metainfo(announce_url.clone()),
                config: test_config(seeder_folder).with_unchoking_interval(Duration::from_secs(2)),
            }),
            true,
            cancellation_token.clone(),
        )
        .expect("seeder should start");

        let mut leecher_handle = Client::spawn(
            TcpListenerAdapter(leecher_listener),
            TcpConnector,
            Arc::new(TorrentContext {
                metainfo: metainfo(announce_url),
                config: test_config(leecher_folder),
            }),
            false,
            cancellation_token.clone(),
        )
        .expect("leecher should start");

        // Wait for leecher to finish downloading
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match leecher_handle.notifications.recv().await {
                    Some(Notification::DownloadComplete) => break,
                    Some(_) => {}
                    None => panic!("leecher stopped before completing"),
                }
            }
        })
        .await
        .expect("leecher did not complete in time");

        // Shutdown the swarm
        cancellation_token.cancel();
        seeder_handle.join().await.unwrap();
        leecher_handle.join().await.unwrap();
    }

    #[tokio::test]
    async fn one_seeder_one_leecher() {
        let leecher_dir = TempDir::new("leecher-single");
        run_swarm(
            test_metainfo_with_announce_url,
            Path::new("assets"),
            leecher_dir.path(),
        )
        .await;

        // Verify the leecher downloaded the file by comparing MD5 checksums
        let name = "alice_in_wonderland.txt";
        let source_md5 = md5sum(&Path::new("assets").join(name)).await;
        let downloaded_md5 = md5sum(&leecher_dir.path().join(name)).await;
        assert_eq!(source_md5, downloaded_md5);
    }

    #[tokio::test]
    async fn multi_file_seeder_leecher() {
        let source = std::fs::read("assets/alice_in_wonderland.txt").unwrap();
        let parts = [
            ("part1.txt", 0..40000),
            ("chapters/part2.txt", 40000..140000),
            ("part3.txt", 140000..170597),
        ];
        let seeder = TempDir::new("seeder-multi");
        let leecher = TempDir::new("leecher-multi");
        for (path, range) in &parts {
            let file = seeder.path().join("alice").join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, &source[range.clone()]).unwrap();
        }

        run_swarm(multi_file_metainfo, seeder.path(), leecher.path()).await;

        for (path, range) in parts {
            let downloaded = std::fs::read(leecher.path().join("alice").join(path)).unwrap();
            assert_eq!(
                md5::compute(&downloaded),
                md5::compute(&source[range]),
                "{path} differs"
            );
        }
    }

    /// Writes `size` seeded random bytes to `path`, one piece at a time, and
    /// returns the hashes of the pieces. The same seed gives the same file.
    fn write_random_file(path: &Path, size: usize, piece_size: usize, seed: u64) -> Vec<Sha1> {
        let mut rng = StdRng::seed_from_u64(seed);
        let mut file = File::create(path).unwrap();
        let mut piece = vec![0; piece_size];
        let hashes = (0..size)
            .step_by(piece_size)
            .map(|offset| {
                let piece = &mut piece[..piece_size.min(size - offset)];
                rng.fill_bytes(piece);
                file.write_all(piece).unwrap();
                Sha1(sha1::Sha1::digest(piece).into())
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
        let mut piece = vec![0; piece_size];
        for (index, hash) in hashes.iter().enumerate() {
            let piece = &mut piece[..piece_size.min(size - index * piece_size)];
            file.read_exact(piece).unwrap();
            let actual = Sha1(sha1::Sha1::digest(piece).into());
            assert_eq!(&actual, hash, "piece {index} differs");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "speed measurement: run in release mode, with --ignored --nocapture"]
    async fn loopback_speed() {
        const SIZE: usize = 2 << 30;
        const PIECE_SIZE: usize = 256 << 10;
        const NAME: &str = "random.bin";
        let _ = env_logger::try_init();

        let seeder_dir = TempDir::new("speed-seeder");
        let leecher_dir = TempDir::new("speed-leecher");
        let pieces = write_random_file(&seeder_dir.path().join(NAME), SIZE, PIECE_SIZE, 0);

        let seeder_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let leecher_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_tracker, announce) = mock_tracker(&[seeder_listener.local_addr().unwrap()]).await;
        let metainfo = Metainfo {
            announce,
            info: Info {
                info_hash: Sha1([1; 20]),
                piece_length: PIECE_SIZE,
                piece_hashes: pieces.clone(),
                file_layout: FileLayout::SingleFile {
                    name: NAME.to_string(),
                    size: SIZE,
                    md5sum: None,
                },
            },
        };
        // Short intervals, so that waiting for a tick doesn't blur the result
        let context = |folder: &Path| {
            let interval = Duration::from_millis(50);
            let mut config = Config::new(folder.into()).with_unchoking_interval(interval);
            config.update_stats_interval = interval;
            Arc::new(TorrentContext {
                metainfo: metainfo.clone(),
                config,
            })
        };

        let cancellation_token = CancellationToken::new();
        let seeder = Client::spawn(
            TcpListenerAdapter(seeder_listener),
            TcpConnector,
            context(seeder_dir.path()),
            true,
            cancellation_token.clone(),
        )
        .expect("seeder should start");
        let mut leecher = Client::spawn(
            TcpListenerAdapter(leecher_listener),
            TcpConnector,
            context(leecher_dir.path()),
            false,
            cancellation_token.clone(),
        )
        .expect("leecher should start");

        let started = Instant::now();
        tokio::time::timeout(Duration::from_secs(600), async {
            loop {
                match leecher.notifications.recv().await {
                    Some(Notification::DownloadComplete) => break,
                    Some(_) => {}
                    None => panic!("leecher stopped before completing"),
                }
            }
        })
        .await
        .expect("leecher did not complete in time");
        let elapsed = started.elapsed();

        cancellation_token.cancel();
        seeder.join().await.unwrap();
        leecher.join().await.unwrap();

        assert_pieces(&leecher_dir.path().join(NAME), SIZE, PIECE_SIZE, &pieces);
        let mib_per_second = (SIZE >> 20) as f64 / elapsed.as_secs_f64();
        println!("loopback_speed: {mib_per_second:.1} MiB/s ({elapsed:.2?})");
    }

    async fn md5sum(path: &Path) -> md5::Digest {
        let mut file = tokio::fs::File::open(path)
            .await
            .expect("Failed to open file");
        let mut md5 = md5::Context::new();
        let mut buf = [0u8; 4096];

        loop {
            let len = file.read(&mut buf).await.expect("Failed to read file");
            if len == 0 {
                break;
            }
            md5.consume(&buf[..len]);
        }

        md5.compute()
    }
}
