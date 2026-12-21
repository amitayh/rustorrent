mod end_game;
mod rarest_first;

use std::net::SocketAddr;

use crate::message::Block;
use crate::picker::pieces::Pieces;

pub use end_game::EndGame;
pub use rarest_first::RarestFirst;

/// Chooses which blocks to request from a peer.
///
/// A strategy only chooses. The picker records what it chose as requests, so
/// the bookkeeping of what is in flight stays in one place.
pub trait PickStrategy {
    /// Append to `picked` up to `n` blocks to request from `addr`.
    fn pick(&self, pieces: &mut Pieces, addr: &SocketAddr, n: usize, picked: &mut Vec<Block>);
}

/// The strategy the picker runs. An enum rather than a boxed trait object:
/// the set of strategies is closed, and switching costs no allocation.
#[derive(Debug)]
pub enum Strategy {
    RarestFirst(RarestFirst),
    EndGame(EndGame),
}

impl PickStrategy for Strategy {
    fn pick(&self, pieces: &mut Pieces, addr: &SocketAddr, n: usize, picked: &mut Vec<Block>) {
        match self {
            Strategy::RarestFirst(strategy) => strategy.pick(pieces, addr, n, picked),
            Strategy::EndGame(strategy) => strategy.pick(pieces, addr, n, picked),
        }
    }
}
