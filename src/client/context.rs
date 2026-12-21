use crate::client::Config;
use crate::torrent::Torrent;

/// What every part of the client needs to know about the torrent it is
/// working on: the parsed metainfo and the settings. It is fixed for the
/// whole run and shared through `Arc`.
#[derive(Debug)]
pub struct TorrentContext {
    /// The torrent being downloaded, containing metadata about pieces and files
    pub torrent: Torrent,
    /// Configuration settings for the download like block sizes and timeouts
    pub config: Config,
}
