//! An async BitTorrent client.
//!
//! The core is private; an application drives it through [`Client`] and the
//! [`Notification`]s it sends.

#![forbid(unsafe_code)]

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

pub use client::{Client, Config, Notification, TorrentContext, TorrentStats};
pub use core::TransferRate;
pub use metainfo::Metainfo;
pub use peer::transport::{TcpConnector, TcpListenerAdapter};
