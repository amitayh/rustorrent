//! An async BitTorrent client.
//!
//! [`Client`] runs one torrent as its [`Config`] says, and publishes its [`Stats`].

#![forbid(unsafe_code)]

mod bencoding;
mod client;
mod config;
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
pub use config::Config;
pub use core::{PeerId, TransferRate};
pub use metainfo::Metainfo;
pub use session::settings::SessionSettings;
pub use swarm::order::PieceOrder;
pub use swarm::settings::SwarmSettings;
pub use swarm::stats::{Phase, Stats, Traffic};
