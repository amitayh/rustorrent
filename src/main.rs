//! Runs the torrent of a `.torrent` file, and shows its progress.

#![forbid(unsafe_code)]

use std::fs::File;
use std::io::{self, IsTerminal};
use std::pin::pin;
use std::time::Duration;

use anyhow::Result;
use log::{error, info};
use rustorrent::{Client, Config, Metainfo};
use tokio::runtime::Runtime;
use tokio::signal::ctrl_c;
use tokio::time::timeout;

use crate::ui::{Screen, UiState};

mod ui;

/// Where logs go while the progress table is on the terminal.
const LOG_FILE: &str = "rustorrent.log";

/// The most time from Ctrl-C to the end of the process.
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(10);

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

fn main() -> Result<()> {
    init_logging()?;
    let runtime = Runtime::new()?;
    let result = runtime.block_on(run());
    // Dropping the runtime would wait for blocking work that has started, however
    // long it takes. What there still can be has no use any more: checking the files,
    // reading a block, looking up a host, or a write that is over the limit or was
    // running when another one failed.
    runtime.shutdown_background();
    result
}

/// Returns after Ctrl-C, or when the client fails.
async fn run() -> Result<()> {
    let path = std::env::args().nth(1).expect("file must be provided");
    let folder = std::env::args().nth(2).unwrap_or_else(|| ".".to_string());

    let metainfo = Metainfo::from_file(&path).await?;
    let mut ui = UiState::new(&metainfo);
    let mut screen = Screen::stdout()?;
    screen.draw(&ui)?;

    // One for the whole run, so that it is heard whatever we are doing
    let mut interrupted = pin!(ctrl_c());
    info!("starting the client...");
    let client = tokio::select! {
        client = Client::start(metainfo, Config::new(folder.into())) => client?,
        _ = &mut interrupted => {
            info!("received ctrl-c signal while the files were being checked");
            ui.stop();
            screen.draw(&ui)?;
            return Ok(());
        }
    };

    let mut stats = client.stats();
    loop {
        ui.update(stats.borrow_and_update().clone());
        screen.draw(&ui)?;
        tokio::select! {
            changed = stats.changed() => {
                if changed.is_err() {
                    info!("the client stopped by itself");
                    break;
                }
            }
            _ = &mut interrupted => {
                info!("received ctrl-c signal, initiating shutdown...");
                break;
            }
        }
    }
    ui.stop();
    screen.draw(&ui)?;

    match timeout(SHUTDOWN_LIMIT, client.stop()).await {
        Ok(result) => result,
        Err(_) => {
            error!("shutdown timed out after {SHUTDOWN_LIMIT:?}");
            Ok(())
        }
    }
}
