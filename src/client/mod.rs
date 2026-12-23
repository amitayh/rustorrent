mod config;
mod context;
mod notification;
mod stats;
mod timers;

pub use config::*;
pub use context::*;
pub use notification::*;
pub use stats::*;
use timers::Timers;

use std::fs::{File, OpenOptions};
use std::sync::Arc;

use anyhow::Context;
use bit_set::BitSet;
use log::trace;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio_util::sync::CancellationToken;

use crate::command::CommandExecutor;
use crate::event::{Event, EventHandler};
use crate::peer::transport::{PeerConnector, PeerListener};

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
        let file = open_storage(&context, seeding).with_context(|| {
            format!("failed to open {}", context.config.download_path.display())
        })?;
        let file = Arc::new(file);

        let (tx, rx) = mpsc::channel(context.config.channel_buffer);
        let join_handle = tokio::spawn(async move {
            run(
                listener,
                connector,
                context,
                file,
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
    file: Arc<File>,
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
        file,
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

/// Open the download file once, to be shared by the reader and writer.
///
/// When leeching, the file is created (or truncated) and pre-allocated to the
/// torrent's total size. When seeding, the existing file is opened read-only.
fn open_storage(context: &TorrentContext, seeding: bool) -> anyhow::Result<File> {
    let path = &context.config.download_path;
    if seeding {
        return Ok(File::open(path)?);
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    file.set_len(context.metainfo.info.total_size() as u64)?;
    Ok(file)
}

#[cfg(test)]
pub mod tests {
    use crate::peer::transport::{TcpConnector, TcpListenerAdapter};
    use std::{net::SocketAddr, time::Duration};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    use url::Url;
    use wiremock::{
        Mock, MockServer, Request, ResponseTemplate,
        matchers::{method, path},
    };

    use crate::{
        bencoding::Value,
        core::{Encoder, Md5, Sha1},
        metainfo::{FileLayout, Info, Metainfo},
    };

    use super::*;

    /// An empty directory in the system temp dir, removed on drop.
    pub struct TempDir(std::path::PathBuf);

    impl TempDir {
        pub fn new(name: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("rustorrent-{}-{}", name, std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        pub fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    pub fn test_config(download_path: &str) -> Config {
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
                piece_size: 1024 * 32,
                pieces: vec![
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

    #[tokio::test]
    async fn one_seeder_one_leecher() {
        let _ = env_logger::try_init();

        let seeder_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let leecher_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();

        let seeder_addr = seeder_listener.local_addr().unwrap();
        let (_tracker, announce_url) = mock_tracker(&[seeder_addr]).await;

        let source_path = "assets/alice_in_wonderland.txt";
        let cancellation_token = CancellationToken::new();
        let seeder_handle = Client::spawn(
            TcpListenerAdapter(seeder_listener),
            TcpConnector,
            Arc::new(TorrentContext {
                metainfo: test_metainfo_with_announce_url(announce_url.clone()),
                config: test_config(source_path).with_unchoking_interval(Duration::from_secs(2)),
            }),
            true,
            cancellation_token.clone(),
        )
        .expect("seeder should start");

        let download_path = "/tmp/download.txt";
        let mut leecher_handle = Client::spawn(
            TcpListenerAdapter(leecher_listener),
            TcpConnector,
            Arc::new(TorrentContext {
                metainfo: test_metainfo_with_announce_url(announce_url),
                config: test_config(download_path),
            }),
            false,
            cancellation_token.clone(),
        )
        .expect("leecher should start");

        loop {
            // Wait for leecher to finish downloading
            let notification = leecher_handle.notifications.recv().await;
            if let Some(Notification::DownloadComplete) = notification {
                break;
            }
        }

        // Shutdown the swarm
        cancellation_token.cancel();
        seeder_handle.join().await.unwrap();
        leecher_handle.join().await.unwrap();

        // Verify the leecher downloaded the file by comparing MD5 checksums
        let source_md5 = md5sum(source_path).await;
        let downloaded_md5 = md5sum(download_path).await;
        tokio::fs::remove_file(download_path).await.unwrap();
        assert_eq!(source_md5, downloaded_md5);
    }

    async fn md5sum(path: &str) -> md5::Digest {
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
