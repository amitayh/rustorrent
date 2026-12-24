use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::Arc;

use rand::SeedableRng;
use rand::rngs::StdRng;
use tokio::time::Instant;
use tokio_util::bytes::Bytes;

use super::Swarm;
use super::event::{Command, Event, FromPeer, SessionId, SessionIds, ToPeer};
use super::settings::SwarmSettings;
use crate::geometry::tests::{geometry, pieces_at};
use crate::geometry::{BLOCK_SIZE, BlockId, Geometry, PieceIndex, PieceSet};
use crate::piece_data::PieceData;

/// A piece and one of its blocks, both from 0
type At = (usize, usize);

/// The address of every peer, in tests where it doesn't matter
const ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1)), 6881);
const OTHER_ADDR: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 2)), 6881);

/// Plays the rest of the client to a [`Swarm`]: tells it what happens, and
/// returns every command it answers with.
struct Client {
    geometry: Arc<Geometry>,
    swarm: Swarm,
    ids: SessionIds,
    now: Instant,
}

impl Client {
    /// For a torrent of `pieces` pieces with `blocks` blocks each
    fn new((pieces, blocks): (usize, usize), have: &[usize], settings: SwarmSettings) -> Self {
        let piece_length = blocks * BLOCK_SIZE as usize;
        let geometry = Arc::new(geometry(piece_length, pieces, &[pieces * piece_length]));
        let now = Instant::now();
        Self {
            swarm: Swarm::new(
                Arc::clone(&geometry),
                settings,
                pieces_at(&geometry, have),
                StdRng::seed_from_u64(0),
                now,
            ),
            geometry,
            ids: SessionIds::default(),
            now,
        }
    }

    /// Has no pieces yet, and asks a peer for as many blocks as it can
    fn with_default_settings(torrent: (usize, usize)) -> Self {
        Self::new(torrent, &[], SwarmSettings::default())
    }

    /// Has no pieces yet, and asks a peer for at most `requests` blocks at a time
    fn with_requests_per_peer(requests: usize, torrent: (usize, usize)) -> Self {
        let settings = SwarmSettings {
            requests_per_peer: NonZeroUsize::new(requests).unwrap(),
            ..SwarmSettings::default()
        };
        Self::new(torrent, &[], settings)
    }

    fn handle(&mut self, event: Event) -> Vec<Command> {
        self.swarm.handle(self.now, event)
    }

    fn receive(&mut self, from: SessionId, message: FromPeer) -> Vec<Command> {
        self.handle(Event::Received(from, message))
    }

    /// A peer that has `pieces` connects. Like every peer, it chokes us at first.
    fn connect(&mut self, pieces: &[usize]) -> SessionId {
        let id = self.ids.next_id();
        self.handle(Event::Connected(id, ADDR));
        self.bitfield(id, pieces);
        id
    }

    fn disconnect(&mut self, id: SessionId) -> Vec<Command> {
        self.handle(Event::Disconnected(id))
    }

    fn unchoke(&mut self, from: SessionId) -> Vec<Command> {
        self.receive(from, FromPeer::Unchoke)
    }

    fn choke(&mut self, from: SessionId) -> Vec<Command> {
        self.receive(from, FromPeer::Choke)
    }

    fn have(&mut self, from: SessionId, piece: usize) -> Vec<Command> {
        self.receive(from, FromPeer::Have(self.piece(piece)))
    }

    fn bitfield(&mut self, from: SessionId, pieces: &[usize]) -> Vec<Command> {
        self.receive(from, FromPeer::Bitfield(self.pieces(pieces)))
    }

    fn deliver(&mut self, from: SessionId, at: At) -> Vec<Command> {
        let (block, data) = (self.block(at), data(at));
        self.receive(from, FromPeer::Block { block, data })
    }

    fn stored(&mut self, piece: usize) -> Vec<Command> {
        self.handle(Event::PieceStored(self.piece(piece)))
    }

    fn corrupt(&mut self, piece: usize) -> Vec<Command> {
        self.handle(Event::PieceCorrupt(self.piece(piece)))
    }

    fn piece(&self, index: usize) -> PieceIndex {
        self.geometry.piece(index).unwrap()
    }

    fn pieces(&self, indices: &[usize]) -> PieceSet {
        pieces_at(&self.geometry, indices)
    }

    fn block(&self, (piece, index): At) -> BlockId {
        let mut blocks = self.geometry.blocks(self.piece(piece));
        blocks.nth(index).unwrap()
    }

    fn request(&self, to: SessionId, at: At) -> Command {
        Command::Send(to, ToPeer::Request(self.block(at)))
    }

    fn cancel(&self, to: SessionId, at: At) -> Command {
        Command::Send(to, ToPeer::Cancel(self.block(at)))
    }

    fn announce(&self, to: SessionId, piece: usize) -> Command {
        Command::Send(to, ToPeer::Have(self.piece(piece)))
    }

    /// Stores the data of all blocks of `piece`, in order
    fn store(&self, piece: usize) -> Command {
        let total_blocks = self.geometry.blocks(self.piece(piece)).count();
        let blocks: Vec<_> = (0..total_blocks)
            .map(|index| data((piece, index)))
            .collect();
        Command::Store {
            piece: self.piece(piece),
            data: PieceData::from(blocks),
        }
    }
}

fn interested(to: SessionId) -> Command {
    Command::Send(to, ToPeer::Interested)
}

fn not_interested(to: SessionId) -> Command {
    Command::Send(to, ToPeer::NotInterested)
}

/// Different bytes for each block
fn data((piece, index): At) -> Bytes {
    format!("block {index} of piece {piece}").into()
}

// Connecting

#[test]
fn address_is_dialed_once_while_dialing_or_connected() {
    let mut client = Client::with_default_settings((1, 1));
    let a = client.ids.next_id();
    let dial = [Command::Dial(ADDR)];
    assert_eq!(client.handle(Event::PeerFound(ADDR)), dial);
    assert_eq!(client.handle(Event::PeerFound(ADDR)), []);
    assert_eq!(
        client.handle(Event::PeerFound(OTHER_ADDR)),
        [Command::Dial(OTHER_ADDR)]
    );

    assert_eq!(client.handle(Event::Connected(a, ADDR)), []);
    assert_eq!(client.handle(Event::PeerFound(ADDR)), []);

    assert_eq!(client.disconnect(a), []);
    assert_eq!(client.handle(Event::PeerFound(ADDR)), dial);
}

#[test]
fn address_is_dialed_again_when_found_after_it_failed() {
    let mut client = Client::with_default_settings((1, 1));
    client.handle(Event::PeerFound(ADDR));

    assert_eq!(client.handle(Event::DialFailed(ADDR)), []);
    assert_eq!(client.handle(Event::PeerFound(ADDR)), [Command::Dial(ADDR)]);
}

#[test]
fn address_of_a_peer_that_dialed_us_is_not_dialed_while_any_session_has_it() {
    let mut client = Client::with_default_settings((1, 1));
    let [a, b] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.handle(Event::PeerFound(ADDR)), []);

    client.disconnect(a);
    assert_eq!(client.handle(Event::PeerFound(ADDR)), []);

    client.disconnect(b);
    assert_eq!(client.handle(Event::PeerFound(ADDR)), [Command::Dial(ADDR)]);
}

#[test]
fn our_bitfield_is_the_first_message() {
    let mut client = Client::new((3, 1), &[0, 2], SwarmSettings::default());
    let a = client.ids.next_id();
    assert_eq!(
        client.handle(Event::Connected(a, ADDR)),
        [Command::Send(a, ToPeer::Bitfield(client.pieces(&[0, 2])))]
    );
}

#[test]
fn no_bitfield_is_sent_when_we_have_nothing() {
    let mut client = Client::with_default_settings((3, 1));
    let a = client.ids.next_id();
    assert_eq!(client.handle(Event::Connected(a, ADDR)), []);
}

// Interest

#[test]
fn interest_is_sent_once() {
    let mut client = Client::with_default_settings((3, 1));
    let [a, b] = [client.connect(&[]), client.connect(&[])];
    assert_eq!(client.have(a, 1), [interested(a)]);
    assert_eq!(client.have(a, 0), []);
    assert_eq!(client.bitfield(a, &[0, 1, 2]), []);

    assert_eq!(client.bitfield(b, &[0, 1]), [interested(b)]);
    assert_eq!(client.have(b, 2), []);
}

#[test]
fn we_are_not_interested_in_pieces_we_have() {
    let mut client = Client::new((3, 1), &[0, 1], SwarmSettings::default());
    let a = client.connect(&[]);
    assert_eq!(client.have(a, 0), []);
    assert_eq!(client.bitfield(a, &[0, 1]), []);
    assert_eq!(client.have(a, 2), [interested(a)]);
}

#[test]
fn interest_is_withdrawn_when_a_peer_has_nothing_left_for_us() {
    let mut client = Client::with_default_settings((3, 1));
    let [a, b] = [client.connect(&[0]), client.connect(&[0, 1])];
    client.unchoke(a);
    // We still need the piece until it is verified
    assert_eq!(client.deliver(a, (0, 0)), [client.store(0)]);
    assert_eq!(
        client.stored(0),
        [
            client.announce(a, 0),
            not_interested(a),
            client.announce(b, 0),
        ]
    );

    // It serves us still, so its next piece is requested at once
    assert_eq!(
        client.have(a, 2),
        [interested(a), client.request(a, (2, 0))]
    );
}

// Requests

#[test]
fn unchoke_fills_the_pipeline_and_a_delivery_frees_one_slot() {
    let mut client = Client::with_default_settings((1, 100));
    let a = client.connect(&[0]);

    let first_64: Vec<_> = (0..64).map(|index| client.request(a, (0, index))).collect();
    assert_eq!(client.unchoke(a), first_64);
    assert_eq!(client.deliver(a, (0, 5)), [client.request(a, (0, 64))]);
    assert_eq!(client.deliver(a, (0, 0)), [client.request(a, (0, 65))]);
}

#[test]
fn two_peers_share_a_piece() {
    // Nobody has piece 1, so there is no end game
    let mut client = Client::with_requests_per_peer(1, (2, 4));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.unchoke(b), [client.request(b, (0, 1))]);
    assert_eq!(client.deliver(a, (0, 0)), [client.request(a, (0, 2))]);
    assert_eq!(client.deliver(b, (0, 1)), [client.request(b, (0, 3))]);
    assert_eq!(client.deliver(a, (0, 2)), []);
    assert_eq!(client.deliver(b, (0, 3)), [client.store(0)]);
}

#[test]
fn new_pieces_of_a_peer_that_serves_us_are_requested_at_once() {
    let mut client = Client::with_requests_per_peer(2, (4, 1));
    let a = client.connect(&[]);
    assert_eq!(client.unchoke(a), []);
    assert_eq!(
        client.have(a, 3),
        [interested(a), client.request(a, (3, 0))]
    );
    assert_eq!(client.bitfield(a, &[0, 1]), [client.request(a, (0, 0))]);
}

#[test]
fn choke_empties_the_pipeline() {
    let mut client = Client::with_requests_per_peer(2, (1, 3));
    let a = client.connect(&[0]);
    let both = [client.request(a, (0, 0)), client.request(a, (0, 1))];
    assert_eq!(client.unchoke(a), both);

    assert_eq!(client.choke(a), []);
    assert_eq!(client.choke(a), []);
    assert_eq!(client.unchoke(a), both);
}

#[test]
fn block_we_did_not_ask_for_changes_nothing() {
    let mut client = Client::with_requests_per_peer(1, (1, 3));
    let a = client.connect(&[0]);
    assert_eq!(client.deliver(a, (0, 0)), []);

    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.deliver(a, (0, 1)), []);
    assert_eq!(client.deliver(a, (0, 0)), [client.request(a, (0, 1))]);
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.deliver(a, (0, 1)), [client.request(a, (0, 2))]);
}

// Repeats

#[test]
fn second_unchoke_sends_nothing() {
    let mut client = Client::with_requests_per_peer(1, (1, 3));
    let a = client.connect(&[0]);
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.unchoke(a), []);
    // The first request still takes up the only slot
    assert_eq!(client.deliver(a, (0, 0)), [client.request(a, (0, 1))]);
}

#[test]
fn piece_in_a_have_and_in_a_bitfield_counts_once() {
    let mut client = Client::with_requests_per_peer(1, (2, 1));
    let a = client.connect(&[]);
    client.connect(&[0]);
    client.have(a, 1);
    client.have(a, 1);
    client.bitfield(a, &[0, 1]);

    // Two peers have piece 0. If piece 1 counted more than once, 0 would win.
    assert_eq!(client.unchoke(a), [client.request(a, (1, 0))]);
}

#[test]
fn pieces_of_a_peer_that_left_do_not_count() {
    let mut client = Client::with_requests_per_peer(1, (2, 1));
    let [a, b] = [client.connect(&[]), client.connect(&[0, 1])];
    client.have(a, 0);
    client.bitfield(a, &[0]);
    client.disconnect(a);

    // One peer has each, so the first goes first
    assert_eq!(client.unchoke(b), [client.request(b, (0, 0))]);
}

// Pieces

#[test]
fn complete_piece_is_stored_and_then_announced_to_everyone() {
    let mut client = Client::with_default_settings((2, 2));
    let [a, b, c] = [
        client.connect(&[0]),
        client.connect(&[]),
        client.connect(&[0]),
    ];
    client.unchoke(a);
    assert_eq!(client.deliver(a, (0, 1)), []);
    assert_eq!(client.deliver(a, (0, 0)), [client.store(0)]);
    assert_eq!(
        client.stored(0),
        [
            client.announce(a, 0),
            not_interested(a),
            client.announce(b, 0),
            client.announce(c, 0),
            not_interested(c),
        ]
    );

    let d = client.ids.next_id();
    assert_eq!(
        client.handle(Event::Connected(d, ADDR)),
        [Command::Send(d, ToPeer::Bitfield(client.pieces(&[0])))]
    );
}

#[test]
fn corrupt_piece_is_requested_again_at_once() {
    let mut client = Client::with_requests_per_peer(1, (2, 2));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    client.unchoke(a);
    client.unchoke(b);
    client.deliver(a, (0, 0));
    assert_eq!(client.deliver(b, (0, 1)), [client.store(0)]);

    // Also from a peer that did not send any of it
    let c = client.connect(&[0]);
    assert_eq!(client.unchoke(c), []);
    client.choke(b);
    assert_eq!(
        client.corrupt(0),
        [client.request(a, (0, 0)), client.request(c, (0, 1))]
    );
}

#[test]
fn pieces_waiting_for_the_disk_hold_back_new_ones() {
    let piece_length = 2 * BLOCK_SIZE as usize;
    // Room for less than one piece still lets one wait
    for (max_storing_bytes, max_storing) in [(1, 1), (piece_length, 1), (3 * piece_length - 1, 2)] {
        let settings = SwarmSettings {
            max_storing_bytes,
            ..SwarmSettings::default()
        };
        let mut client = Client::new((4, 2), &[], settings);
        // A peer for each of the first pieces, and nobody has the last
        let peers = [0, 1, 2].map(|piece| client.connect(&[piece]));
        for (piece, peer) in peers.into_iter().enumerate().take(max_storing) {
            client.unchoke(peer);
            client.deliver(peer, (piece, 0));
            assert_eq!(client.deliver(peer, (piece, 1)), [client.store(piece)]);
        }
        let next = peers[max_storing];
        assert_eq!(client.unchoke(next), [], "{max_storing_bytes} bytes");

        // Any piece on disk makes room, also for peers that did not send it
        assert_eq!(
            client.stored(0),
            [
                client.announce(peers[0], 0),
                not_interested(peers[0]),
                client.announce(peers[1], 0),
                client.announce(peers[2], 0),
                client.request(next, (max_storing, 0)),
                client.request(next, (max_storing, 1)),
            ]
        );
    }
}

// Peers that stop serving us

#[test]
fn idle_peer_gets_the_blocks_of_a_peer_that_stops_serving_us() {
    let endings: [fn(SessionId) -> Event; 2] = [
        |id| Event::Received(id, FromPeer::Choke),
        Event::Disconnected,
    ];
    for ending in endings {
        // Nobody has piece 1, so there is no end game
        let mut client = Client::with_default_settings((2, 3));
        let [a, b] = [client.connect(&[0]), client.connect(&[0])];
        client.unchoke(a);
        assert_eq!(client.unchoke(b), []);
        client.deliver(a, (0, 1));

        assert_eq!(
            client.handle(ending(a)),
            [client.request(b, (0, 0)), client.request(b, (0, 2))]
        );

        // The block it had already sent is too late
        assert_eq!(client.deliver(a, (0, 0)), []);
        assert_eq!(client.deliver(b, (0, 0)), []);
        assert_eq!(client.deliver(b, (0, 2)), [client.store(0)]);
    }
}

// End game

#[test]
fn copies_start_once_the_last_block_is_requested() {
    let mut client = Client::with_default_settings((2, 2));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    assert_eq!(
        client.unchoke(a),
        [client.request(a, (0, 0)), client.request(a, (0, 1))]
    );
    // Nobody has piece 1, so some blocks can't be requested yet
    assert_eq!(client.unchoke(b), []);

    // The idle peer gets copies too, though nothing happened to it. No block is
    // left for the new peer to copy: two peers are asked for each.
    let c = client.connect(&[0, 1]);
    assert_eq!(
        client.unchoke(c),
        [
            client.request(c, (1, 0)),
            client.request(c, (1, 1)),
            client.request(b, (0, 0)),
            client.request(b, (0, 1)),
        ]
    );
}

#[test]
fn no_copies_while_some_piece_has_no_peer() {
    let mut client = Client::with_default_settings((2, 2));
    let [a, b] = [client.connect(&[0]), client.connect(&[0])];
    client.unchoke(a);
    assert_eq!(client.unchoke(b), []);
    assert_eq!(client.deliver(a, (0, 0)), []);
    assert_eq!(client.deliver(a, (0, 1)), [client.store(0)]);
}

#[test]
fn losing_copy_is_cancelled_and_its_slot_is_used_again() {
    let mut client = Client::with_requests_per_peer(1, (1, 4));
    let [a, b, c, d] = [(); 4].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.unchoke(b), [client.request(b, (0, 1))]);
    assert_eq!(client.unchoke(c), [client.request(c, (0, 2))]);
    assert_eq!(client.unchoke(d), [client.request(d, (0, 3))]);

    assert_eq!(client.deliver(b, (0, 1)), [client.request(b, (0, 0))]);
    assert_eq!(
        client.deliver(b, (0, 0)),
        [
            client.cancel(a, (0, 0)),
            client.request(b, (0, 2)),
            client.request(a, (0, 3)),
        ]
    );
    // Sent before our cancel arrived
    assert_eq!(client.deliver(a, (0, 0)), []);

    assert_eq!(client.deliver(c, (0, 2)), [client.cancel(b, (0, 2))]);
    assert_eq!(
        client.deliver(d, (0, 3)),
        [client.cancel(a, (0, 3)), client.store(0)]
    );

    // Every slot is free again
    assert_eq!(
        client.corrupt(0),
        [
            client.request(a, (0, 0)),
            client.request(b, (0, 1)),
            client.request(c, (0, 2)),
            client.request(d, (0, 3)),
        ]
    );
}

#[test]
fn peer_that_leaves_in_end_game_makes_room_for_another_copy() {
    let mut client = Client::with_default_settings((1, 1));
    let [a, b, c] = [(); 3].map(|()| client.connect(&[0]));
    assert_eq!(client.unchoke(a), [client.request(a, (0, 0))]);
    assert_eq!(client.unchoke(b), [client.request(b, (0, 0))]);
    assert_eq!(client.unchoke(c), []);

    assert_eq!(client.disconnect(a), [client.request(c, (0, 0))]);
    assert_eq!(client.choke(b), []);
    assert_eq!(client.deliver(c, (0, 0)), [client.store(0)]);
}

// Late events

#[test]
fn late_events_of_an_ended_session_return_no_commands() {
    let mut client = Client::with_requests_per_peer(1, (2, 2));
    let a = client.connect(&[0, 1]);
    client.unchoke(a);
    client.disconnect(a);

    let block = FromPeer::Block {
        block: client.block((0, 0)),
        data: data((0, 0)),
    };
    for message in [
        FromPeer::Unchoke,
        FromPeer::Choke,
        FromPeer::Interested,
        FromPeer::NotInterested,
        FromPeer::Have(client.piece(0)),
        FromPeer::Bitfield(client.pieces(&[0])),
        block,
    ] {
        assert_eq!(client.receive(a, message), []);
    }
    assert_eq!(client.handle(Event::Uploaded { to: a, bytes: 1 }), []);
    assert_eq!(client.disconnect(a), []);

    // Nor do they count. Otherwise piece 1 would be the rarest.
    let b = client.connect(&[0, 1]);
    assert_eq!(client.unchoke(b), [client.request(b, (0, 0))]);
}
