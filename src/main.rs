use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use bencoding::Value;
use client::{Client, Config, Notification, TorrentContext};
use log::{info, warn};
use tokio::{fs::File, net::TcpListener};
use tokio_util::sync::CancellationToken;

use crate::peer::transport::{TcpConnector, TcpListenerAdapter};

use crate::core::AsyncDecoder;
use crate::metainfo::Metainfo;

mod announcer;
mod bencoding;
mod client;
mod command;
mod core;
mod dht;
mod event;
mod message;
mod metainfo;
mod peer;
mod picker;
mod storage;

async fn load_metainfo(path: &str) -> anyhow::Result<Metainfo> {
    let mut file = File::open(path).await?;
    let value = Value::decode(&mut file).await?;
    Metainfo::try_from(value)
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    env_logger::init();

    let path = std::env::args().nth(1).expect("file must be provided");

    // Parse .torrent file
    let metainfo = load_metainfo(&path).await?;
    let context = Arc::new(TorrentContext {
        metainfo,
        config: Config::new("/tmp/foo".into()),
    });

    // Run server
    let address = SocketAddr::new("::".parse()?, context.config.port);
    info!("starting server...");
    let listener = TcpListener::bind(&address).await?;
    info!("listening on {}", &address);
    let cancellation_token = CancellationToken::new();
    let mut client = Client::spawn(
        TcpListenerAdapter(listener),
        TcpConnector,
        context,
        false,
        cancellation_token.clone(),
    )
    .await;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received ctrl-c signal, initiating shutdown...");
                cancellation_token.cancel();
                break;
            }
            notification = client.notifications.recv() => match notification {
                Some(Notification::DownloadComplete) => {
                    println!("TorrentContext complete, seeding (ctrl-c to stop)");
                },
                Some(Notification::Stats(stats)) => {
                    println!(
                        "Downloaded {}/{} pieces ({:.2}%) | Down: {} | Up: {} | Peers: {}",
                        stats.completed_pieces,
                        stats.total_pieces,
                        stats.completed_percentage(),
                        stats.download_rate,
                        stats.upload_rate,
                        stats.connected_peers
                    );
                }
                // The client stopped by itself, e.g. after a storage failure
                Some(Notification::ShuttingDown) | None => {
                    info!("client is shutting down");
                    break;
                }
            }
        }
    }

    let result = tokio::time::timeout(Duration::from_secs(10), client.join()).await;
    if result.is_err() {
        warn!("shutdown timed out after 10 seconds");
    }

    Ok(())
}
