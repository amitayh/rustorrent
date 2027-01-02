use std::collections::VecDeque;

use rand::rngs::StdRng;
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::Refill;
use super::choker::Choker;
use super::config::UploadConfig;
use super::customer::Service;
use super::event::{Command, SessionId};
use super::peer::{Interest, Link};
use super::peers::Peers;
use super::rate_limit::SharedLimit;
use super::stats::Phase;
use crate::geometry::ByteRange;

/// Whom we serve, and the blocks that we read and send for them.
pub struct Uploading {
    config: UploadConfig,
    choker: Choker,
    /// The limit on what we read for all peers together. Nothing is given back to it, or
    /// a peer could make the disk read any amount, by asking for blocks and cancelling.
    limit: SharedLimit,
    /// How many blocks were read for peers
    reads: u64,
    /// The bytes of block data to all peers, also those that left
    uploaded: u64,
}

impl Uploading {
    pub fn new(config: UploadConfig, rng: StdRng, now: Instant) -> Self {
        Self {
            choker: Choker::new(&config, rng, now),
            limit: SharedLimit::new(config.rates.total),
            reads: 0,
            uploaded: 0,
            config,
        }
    }

    pub fn uploaded(&self) -> u64 {
        self.uploaded
    }

    /// As in [`SharedLimit`]
    pub fn room_at(&self) -> Option<Instant> {
        self.limit.room_at()
    }

    /// As in [`SharedLimit`]
    pub fn has_reopened(&mut self, now: Instant) -> bool {
        self.limit.has_reopened(now)
    }

    /// Chooses anew whom to serve, if a round is due.
    pub fn rechoke(
        &mut self,
        now: Instant,
        phase: Phase,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) {
        if !self.choker.is_due(now) {
            return;
        }
        let interested = peers
            .iter()
            .filter(|(_, peer)| peer.link == Link::Open)
            .filter(|(_, peer)| peer.customer.interest == Interest::Interested)
            .map(|(id, peer)| {
                let meter = match phase {
                    Phase::Leeching => &peer.download_rate,
                    // Nobody gives us anything now, so serve those that take the most
                    Phase::Seeding => &peer.customer.upload_rate,
                };
                (id, meter.rate())
            })
            .collect();
        let served = self.choker.rechoke(now, interested);
        for (id, peer) in peers.iter_mut() {
            let service = if served.contains(&id) {
                Service::WeServe
            } else {
                Service::WeChoke
            };
            peer.set_service(id, service, commands);
        }
    }

    /// Reads what the peers in `ids` asked for, as far as the limits allow. They take
    /// turns: the one whose last read is the longest ago goes first.
    pub fn read_for(
        &mut self,
        now: Instant,
        mut ids: Vec<SessionId>,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) {
        let reads_ahead = self.config.reads_ahead;
        // Only to save time: most peers wait for nothing
        ids.retain(|id| {
            let customer = &peers.expect(*id).customer;
            customer.uploads.can_read(reads_ahead)
        });
        ids.sort_by_key(|id| peers.expect(*id).customer.last_read);
        let mut turns = VecDeque::from(ids);
        while let Some(id) = turns.pop_front() {
            let customer = &mut peers.expect(id).customer;
            if !customer.uploads.can_read(reads_ahead) {
                continue;
            }
            if !self.limit.has_room(&customer.upload_limit, now) {
                continue;
            }
            let Some(range) = customer.uploads.start_read() else {
                continue;
            };
            self.limit
                .take(&mut customer.upload_limit, now, range.length());
            self.reads += 1;
            customer.last_read = self.reads;
            commands.push(Command::Read { to: id, range });
            turns.push_back(id);
        }
    }

    /// `id` asks for a block of a piece that we have.
    pub fn requested(&mut self, id: SessionId, range: ByteRange, peers: &mut Peers) {
        let customer = &mut peers.expect(id).customer;
        customer.ask(range, self.config.max_requests);
    }

    /// `id` doesn't want a block any more.
    pub fn cancelled(
        &mut self,
        id: SessionId,
        range: ByteRange,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) {
        let peer = peers.expect(id);
        peer.customer.uploads.cancel(range);
        peer.send_blocks(id, commands);
    }

    pub fn block_read(
        &mut self,
        to: SessionId,
        range: ByteRange,
        data: Bytes,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) -> Refill {
        // The disk doesn't know when a session ends
        let Some(peer) = peers.get_mut(to) else {
            return Refill::Nobody;
        };
        peer.customer.uploads.was_read(range, data);
        peer.send_blocks(to, commands);
        Refill::Reads(to)
    }

    pub fn read_failed(
        &mut self,
        to: SessionId,
        range: ByteRange,
        reason: &str,
        peers: &mut Peers,
        commands: &mut Vec<Command>,
    ) -> Refill {
        let Some(peer) = peers.get_mut(to) else {
            return Refill::Nobody;
        };
        peer.customer.read_failed(to, range, reason);
        peer.send_blocks(to, commands);
        Refill::Reads(to)
    }

    /// The session has sent so many of its `messages` more.
    pub fn sent(
        &mut self,
        now: Instant,
        id: SessionId,
        messages: usize,
        peers: &mut Peers,
    ) -> Refill {
        let Some(peer) = peers.get_mut(id) else {
            return Refill::Nobody;
        };
        let blocks = peer.outbox.sent(now, messages);
        self.uploaded += peer.customer.sent(blocks) as u64;
        Refill::Reads(id)
    }
}
