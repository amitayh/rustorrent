//! Where peers come from. Each source is a task of its own that sends the
//! addresses it finds into one channel.

pub mod config;
pub mod dht;
mod http;
mod request;
mod response;
pub mod tiers;
pub mod tracker;
mod udp;
