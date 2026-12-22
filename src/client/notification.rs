use crate::client::TorrentStats;

#[derive(Debug)]
pub enum Notification {
    DownloadComplete,
    Stats(TorrentStats),
    ShuttingDown,
}
