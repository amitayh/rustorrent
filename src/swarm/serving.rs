//! How the swarm reads and sends the blocks that peers ask us for.

use std::collections::VecDeque;

use log::{Level, log};
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::event::{Command, SessionId};
use super::{Refill, Swarm, connected_peer, earliest, rate_limit};
use crate::geometry::ByteRange;

impl Swarm {
    /// Reads what the peers in `ids` asked for, as far as the limits allow. They take
    /// turns: the one whose last read is the longest ago goes first.
    pub(super) fn read_for(
        &mut self,
        now: Instant,
        mut ids: Vec<SessionId>,
        commands: &mut Vec<Command>,
    ) {
        let reads_ahead = self.config.uploading.reads_ahead;
        // Only to save time: most peers wait for nothing
        ids.retain(|id| {
            let peer = connected_peer(&mut self.peers, *id);
            peer.uploads.can_read(reads_ahead)
        });
        ids.sort_by_key(|id| connected_peer(&mut self.peers, *id).last_read);
        let mut turns = VecDeque::from(ids);
        while let Some(id) = turns.pop_front() {
            let peer = connected_peer(&mut self.peers, id);
            if !peer.uploads.can_read(reads_ahead) {
                continue;
            }
            if let Some(time) = rate_limit::room_at(&self.upload_limit, &peer.upload_limit, now) {
                self.room_at = Some(earliest(self.room_at, time));
                continue;
            }
            let Some(range) = peer.uploads.start_read() else {
                continue;
            };
            rate_limit::take(
                &mut self.upload_limit,
                &mut peer.upload_limit,
                now,
                range.length(),
            );
            self.reads += 1;
            peer.last_read = self.reads;
            commands.push(Command::Read { to: id, range });
            turns.push_back(id);
        }
    }

    /// The session has sent so many of its `messages` more.
    pub(super) fn sent(&mut self, now: Instant, id: SessionId, messages: usize) -> Refill {
        let Some(peer) = self.peers.get_mut(&id) else {
            return Refill::Nobody;
        };
        let blocks = peer.outbox.sent(now, messages);
        let bytes = peer.uploads.sent(blocks);
        peer.upload.transferred(bytes);
        self.uploaded += bytes as u64;
        Refill::Reads(id)
    }

    pub(super) fn block_read(
        &mut self,
        to: SessionId,
        range: ByteRange,
        data: Bytes,
        commands: &mut Vec<Command>,
    ) -> Refill {
        // The disk doesn't know when a session ends
        let Some(peer) = self.peers.get_mut(&to) else {
            return Refill::Nobody;
        };
        peer.uploads.was_read(range, data);
        peer.send_blocks(to, commands);
        Refill::Reads(to)
    }

    pub(super) fn read_failed(
        &mut self,
        to: SessionId,
        range: ByteRange,
        reason: &str,
        commands: &mut Vec<Command>,
    ) -> Refill {
        let Some(peer) = self.peers.get_mut(&to) else {
            return Refill::Nobody;
        };
        if peer.uploads.is_reading(range) {
            log!(
                peer.failed_read_level,
                "{to:?} can't upload {range:?}: {reason}"
            );
            // The peer could fill the log by asking again and again
            peer.failed_read_level = Level::Debug;
        }
        peer.uploads.failed(range);
        peer.send_blocks(to, commands);
        Refill::Reads(to)
    }
}
