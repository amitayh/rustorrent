#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, IsTerminal};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use log::{info, warn};
use rustorrent::{
    Client, Config, Metainfo, Notification, TcpConnector, TcpListenerAdapter, TorrentContext,
};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::ui::{Screen, UiState};

mod ui;

/// Where logs go while the progress table is on the terminal.
const LOG_FILE: &str = "rustorrent.log";

/// Logs go to stderr, unless they would break the progress table.
fn init_logging() -> io::Result<()> {
    let mut builder = env_logger::Builder::from_default_env();
    if io::stdout().is_terminal() {
        let file = File::create(LOG_FILE)?;
        builder.target(env_logger::Target::Pipe(Box::new(file)));
    }
    builder.init();
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    init_logging()?;

    let path = std::env::args().nth(1).expect("file must be provided");
    let folder = std::env::args().nth(2).unwrap_or_else(|| ".".to_string());

    // Parse .torrent file
    let metainfo = Metainfo::from_file(&path).await?;
    let context = Arc::new(TorrentContext {
        metainfo,
        config: Config::new(folder.into()),
    });

    // Run server
    let address = SocketAddr::new("::".parse()?, context.config.port);
    info!("starting server...");
    let listener = TcpListener::bind(&address).await?;
    info!("listening on {}", &address);
    let mut ui = UiState::new(&context.metainfo);
    let mut screen = Screen::stdout()?;
    screen.draw(&ui)?;

    let cancellation_token = CancellationToken::new();
    let mut client = Client::spawn(
        TcpListenerAdapter(listener),
        TcpConnector,
        context,
        false,
        cancellation_token.clone(),
    )?;

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received ctrl-c signal, initiating shutdown...");
                cancellation_token.cancel();
                break;
            }
            notification = client.notifications.recv() => match notification {
                // Shown by the status column once every piece is complete
                Some(Notification::DownloadComplete) => {
                    info!("download complete, seeding");
                }
                Some(Notification::Stats(stats)) => {
                    ui.update(stats);
                    screen.draw(&ui)?;
                }
                // The client stopped by itself, e.g. after a storage failure
                Some(Notification::ShuttingDown) | None => {
                    info!("client is shutting down");
                    break;
                }
            }
        }
    }

    ui.shut_down();
    screen.draw(&ui)?;

    let result = tokio::time::timeout(Duration::from_secs(10), client.join()).await;
    if result.is_err() {
        warn!("shutdown timed out after 10 seconds");
    }

    Ok(())
}
