use std::time::Duration;

use size::Size;

use crate::core::{RollingRate, TransferRate};
use crate::geometry::{Geometry, PieceSet};

/// Rates are averages over this long, so that they follow a peer's speed but not
/// every pause.
const RATE_WINDOW: Duration = Duration::from_secs(10);

/// How far along the torrent is, and how fast it goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stats {
    pub total_pieces: usize,
    /// Verified and on disk
    pub completed_pieces: usize,
    /// The sessions, so without the dials
    pub connected_peers: usize,
    /// The bytes of all pieces that are not completed
    pub left: u64,
    /// The block data that we asked for and got, even if the piece was corrupt
    pub download: Traffic,
    /// The block data that we sent
    pub upload: Traffic,
}

/// Block data that goes one way between us and all peers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Traffic {
    /// Since the client started, also with peers that have left
    pub bytes: u64,
    /// An average over the last seconds, for the peers that are connected now
    pub rate: TransferRate,
}

/// Whether there is anything left to download. We upload in both.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Some piece is not completed
    Leeching,
    /// We have every piece
    Seeding,
}

impl Phase {
    pub(crate) fn new(completed_pieces: usize, total_pieces: usize) -> Self {
        if completed_pieces == total_pieces {
            Self::Seeding
        } else {
            Self::Leeching
        }
    }
}

impl Traffic {
    /// No bytes, and a rate of zero
    pub const EMPTY: Self = Self {
        bytes: 0,
        rate: TransferRate::EMPTY,
    };
}

impl Stats {
    /// How things are when we have the pieces in `have`, and no peers yet.
    pub(crate) fn new(geometry: &Geometry, have: &PieceSet) -> Self {
        let left = geometry
            .pieces()
            .filter(|piece| !have.contains(*piece))
            .map(|piece| geometry.piece_size(piece) as u64)
            .sum();
        Self {
            total_pieces: geometry.total_pieces(),
            completed_pieces: have.len(),
            connected_peers: 0,
            left,
            download: Traffic::EMPTY,
            upload: Traffic::EMPTY,
        }
    }

    pub fn phase(&self) -> Phase {
        Phase::new(self.completed_pieces, self.total_pieces)
    }

    pub fn completed_percentage(&self) -> f64 {
        100.0 * self.completed_pieces as f64 / self.total_pieces as f64
    }
}

/// Measures how fast block data goes one way between us and a peer.
#[derive(Debug)]
pub struct RateMeter {
    rate: RollingRate,
    /// Transferred since the last sample
    bytes: usize,
}

impl RateMeter {
    pub fn new() -> Self {
        Self {
            rate: RollingRate::new(RATE_WINDOW),
            bytes: 0,
        }
    }

    pub fn transferred(&mut self, bytes: usize) {
        self.bytes += bytes;
    }

    /// Brings `rate` up to date, `elapsed` after the last time.
    pub fn sample(&mut self, elapsed: Duration) {
        let size = Size::from_bytes(self.bytes);
        self.rate.record(TransferRate(size, elapsed));
        self.bytes = 0;
    }

    /// The rate as of the last sample.
    pub fn rate(&self) -> TransferRate {
        self.rate.rate()
    }

    /// The rate of all `meters` together.
    pub fn total<'a>(meters: impl Iterator<Item = &'a Self>) -> TransferRate {
        TransferRate::from_bps(meters.map(|meter| meter.rate().bps()).sum())
    }
}
