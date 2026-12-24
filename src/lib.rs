//! An async BitTorrent client.
//!
//! The core is private; an application drives it through [`Client`] and the
//! [`Notification`]s it sends.

#![forbid(unsafe_code)]

mod announcer;
mod bencoding;
mod client;
mod command;
#[allow(dead_code)]
mod config;
mod core;
mod dht;
#[allow(dead_code)]
mod discovery;
mod event;
#[allow(dead_code)]
mod geometry;
mod message;
mod metainfo;
mod peer;
mod picker;
#[allow(dead_code)]
mod piece_data;
#[allow(dead_code)]
mod session;
mod storage;
#[allow(dead_code)]
mod swarm;
#[allow(dead_code)]
mod transport;

pub use client::{Client, Config, Notification, TorrentContext, TorrentStats};
pub use core::TransferRate;
pub use metainfo::Metainfo;
pub use peer::transport::{TcpConnector, TcpListenerAdapter};
