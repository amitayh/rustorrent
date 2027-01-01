//! An async BitTorrent client.
//!
//! [`Client`] runs one torrent as its [`Config`] says, and publishes its [`Stats`].

#![forbid(unsafe_code)]

mod bencoding;
mod client;
mod core;
mod discovery;
#[cfg(test)]
mod fixtures;
mod geometry;
mod message;
mod metainfo;
mod piece_data;
mod session;
mod storage;
mod swarm;
mod transport;

pub use client::Client;
pub use client::config::{Config, NetworkConfig};
pub use core::{MaxRate, NonZeroDuration, PeerId, RateCap, Rates, TransferRate};
pub use discovery::config::TrackerConfig;
pub use metainfo::Metainfo;
pub use storage::config::StorageConfig;
pub use swarm::config::{
    AnnounceConfig, ConnectConfig, DownloadConfig, SearchConfig, SwarmConfig, UploadConfig,
};
pub use swarm::order::PieceOrder;
pub use swarm::stats::{Phase, Stats, Traffic};
