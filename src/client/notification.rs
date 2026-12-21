use crate::peer::stats::TorrentStats;

#[derive(Debug)]
pub enum Notification {
    DownloadComplete,
    Stats(TorrentStats),
    ShuttingDown,
}
