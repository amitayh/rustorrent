use std::net::SocketAddr;

use crate::message::Block;
use crate::picker::pieces::Pieces;
use crate::picker::strategy::PickStrategy;

/// Hands out blocks no peer is asked for yet: first from pieces already being
/// downloaded, to finish them and keep few pieces open, then from the rarest
/// piece the peer has, so rare pieces spread through the swarm.
#[derive(Debug, Default)]
pub struct RarestFirst;

impl PickStrategy for RarestFirst {
    fn pick(&self, pieces: &mut Pieces, addr: &SocketAddr, n: usize, picked: &mut Vec<Block>) {
        let mut left = n - pieces.take_pending(addr, n, picked);
        while left > 0 {
            let Some(piece) = pieces.activate_rarest(addr) else {
                break;
            };
            left -= piece.take_pending(left, picked);
        }
    }
}
