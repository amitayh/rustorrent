//! The upload side of a peer.

use std::num::NonZeroUsize;

use log::{Level, log};

use super::config::SwarmConfig;
use super::event::SessionId;
use super::peer::Interest;
use super::rate_limit::RateLimit;
use super::stats::RateMeter;
use super::uploads::Uploads;
use crate::geometry::ByteRange;

/// What a peer takes from us.
pub struct Customer {
    /// What it last told us
    pub interest: Interest,
    /// What we last told it
    service: Service,
    pub uploads: Uploads,
    /// Of the block data we sent it
    pub upload_rate: RateMeter,
    /// The limit on what we read for it
    pub upload_limit: RateLimit,
    /// Which of all the reads was the last one for it. 0 if there was none.
    pub last_read: u64,
    /// For the log. The peer could fill it by asking for a block again and again.
    failed_read_level: Level,
}

/// What we give a peer, whether or not it is interested.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// Nothing: we ignore its upload requests
    WeChoke,
    /// The blocks it asks for
    WeServe,
}

impl Customer {
    pub fn new(config: &SwarmConfig) -> Self {
        Self {
            interest: Interest::NotInterested,
            service: Service::WeChoke,
            uploads: Uploads::new(),
            upload_rate: RateMeter::new(config.rate_window),
            upload_limit: RateLimit::new(config.uploading.rates.per_peer),
            last_read: 0,
            failed_read_level: Level::Warn,
        }
    }

    pub fn service(&self) -> Service {
        self.service
    }

    pub fn serve(&mut self) {
        self.service = Service::WeServe;
    }

    /// Drops what it asked for.
    pub fn choke(&mut self) {
        self.service = Service::WeChoke;
        self.uploads.clear();
    }

    /// It asks for a block of a piece that we have. Ignored while we choke it.
    pub fn ask(&mut self, range: ByteRange, max_requests: NonZeroUsize) {
        match self.service {
            Service::WeServe => self.uploads.add(range, max_requests),
            Service::WeChoke => {}
        }
    }

    /// The session has sent this many blocks more. Returns how many bytes those have.
    pub fn sent(&mut self, blocks: usize) -> usize {
        let bytes = self.uploads.sent(blocks);
        self.upload_rate.transferred(bytes);
        bytes
    }

    /// `id` is for the log.
    pub fn read_failed(&mut self, id: SessionId, range: ByteRange, reason: &str) {
        if self.uploads.is_reading(range) {
            log!(
                self.failed_read_level,
                "{id:?} can't upload {range:?}: {reason}"
            );
            self.failed_read_level = Level::Debug;
        }
        self.uploads.failed(range);
    }
}
