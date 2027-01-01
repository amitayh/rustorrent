//! The connections to peers: whom to dial and whom to let in.

use std::collections::BTreeMap;
use std::net::SocketAddr;

use tokio::time::Instant;

use super::addresses::Addresses;
use super::config::ConnectConfig;
use super::event::{Command, SessionId, SessionIds};

/// Every connection, from the dial or the accept to its end, and where more peers may be.
/// Makes every [`SessionId`].
pub struct Connections {
    config: ConnectConfig,
    ids: SessionIds,
    /// The most connections at once. 0 from [`Self::close`] on.
    max_connections: usize,
    open: BTreeMap<SessionId, Connection>,
    /// Where peers were found. One that dialed us may have an address that is not here.
    addresses: Addresses,
}

struct Connection {
    addr: SocketAddr,
    stage: Stage,
}

enum Stage {
    /// We dialed the peer, and it is not ready yet
    Dialing,
    /// The peer dialed us, and is not ready yet
    Accepting,
    /// It has a session
    Ready,
}

impl Connections {
    pub fn new(config: ConnectConfig) -> Self {
        let addresses = Addresses::new(
            config.first_redial,
            config.max_failed_dials,
            config.max_addresses,
        );
        Self {
            ids: SessionIds::default(),
            max_connections: config.max_connections.get(),
            open: BTreeMap::new(),
            addresses,
            config,
        }
    }

    /// Peers may be at `addrs`. Dials if any of them is new.
    pub fn found(&mut self, now: Instant, addrs: &[SocketAddr], commands: &mut Vec<Command>) {
        let mut is_news = false;
        for &addr in addrs {
            // Only to save time: a tracker can name far more peers than we remember
            if self.addresses.is_full() {
                break;
            }
            is_news |= !self.is_connected(addr) && self.addresses.insert(now, addr);
        }
        if is_news {
            self.dial(now, commands);
        }
    }

    /// A peer dialed us from `addr`.
    pub fn incoming(&mut self, now: Instant, addr: SocketAddr, commands: &mut Vec<Command>) {
        // An address that got due since the last tick goes first
        self.dial(now, commands);
        let answer = if self.free_places() == 0 {
            Command::Refuse(addr)
        } else {
            Command::Accept {
                id: self.begin(addr, Stage::Accepting),
                addr,
                timeout: self.config.connect_timeout,
            }
        };
        commands.push(answer);
    }

    /// Dials the addresses that are due, as far as there is room for more peers.
    pub fn dial(&mut self, now: Instant, commands: &mut Vec<Command>) {
        let connections = self.open.values();
        let peers = connections.filter(|connection| match connection.stage {
            Stage::Dialing | Stage::Ready => true,
            Stage::Accepting => false,
        });
        let max_dials = self.config.max_peers.get().saturating_sub(peers.count());
        let max_dials = max_dials.min(self.free_places());
        // Only to save time: `Addresses::dial` goes over all of them
        if max_dials == 0 {
            return;
        }
        for addr in self.addresses.dial(now, max_dials) {
            commands.push(Command::Dial {
                id: self.begin(addr, Stage::Dialing),
                addr,
                timeout: self.config.connect_timeout,
            });
        }
    }

    /// Whether it has begun, and is neither ready nor over
    pub fn is_connecting(&self, id: SessionId) -> bool {
        self.open
            .get(&id)
            .is_some_and(|connection| match connection.stage {
                Stage::Dialing | Stage::Accepting => true,
                Stage::Ready => false,
            })
    }

    /// It has a session now.
    pub fn connected(&mut self, now: Instant, id: SessionId) {
        let Some(connection) = self.open.get_mut(&id) else {
            return;
        };
        connection.stage = Stage::Ready;
        self.addresses.connected(now, connection.addr);
    }

    /// It failed, or its session ended. Somebody else may get its place.
    pub fn ended(&mut self, now: Instant, id: SessionId, commands: &mut Vec<Command>) {
        let Some(Connection { addr, stage }) = self.open.remove(&id) else {
            return;
        };
        match stage {
            Stage::Dialing | Stage::Ready => self.lost(now, addr),
            // We may still reach the peer when we dial it
            Stage::Accepting => {}
        }
        self.dial(now, commands);
    }

    /// Nobody dials the peer of `id` again, unless its address is found again.
    pub fn forget(&mut self, id: SessionId) {
        if let Some(connection) = self.open.get(&id) {
            self.addresses.forget(connection.addr);
        }
    }

    /// Hangs up on all that are not ready. They stay until they have ended, and no more
    /// begin from here on.
    pub fn close(&mut self, commands: &mut Vec<Command>) {
        self.max_connections = 0;
        for (id, connection) in &self.open {
            match connection.stage {
                Stage::Dialing | Stage::Accepting => commands.push(Command::HangUp(*id)),
                Stage::Ready => {}
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.open.is_empty()
    }

    fn begin(&mut self, addr: SocketAddr, stage: Stage) -> SessionId {
        let id = self.ids.next_id();
        self.open.insert(id, Connection { addr, stage });
        id
    }

    /// A dial to `addr` failed, or a session with it ended.
    fn lost(&mut self, now: Instant, addr: SocketAddr) {
        // There can be another session, if the peer dialed us too
        if !self.is_connected(addr) {
            self.addresses.lost(now, addr);
        }
    }

    fn is_connected(&self, addr: SocketAddr) -> bool {
        self.open.values().any(|connection| match connection.stage {
            Stage::Ready => connection.addr == addr,
            Stage::Dialing | Stage::Accepting => false,
        })
    }

    /// How many more connections may start now.
    fn free_places(&self) -> usize {
        self.max_connections.saturating_sub(self.open.len())
    }
}

#[cfg(test)]
mod tests {
    use std::net::Ipv4Addr;
    use std::num::NonZeroUsize;
    use std::time::Duration;

    use super::*;

    fn addr(host: u8) -> SocketAddr {
        (Ipv4Addr::new(10, 0, 0, host), 6881).into()
    }

    /// Of the only command, which begins a connection
    fn begun(commands: &[Command]) -> SessionId {
        match commands {
            [Command::Dial { id, .. } | Command::Accept { id, .. }] => *id,
            other => panic!("expected one new connection, got {other:?}"),
        }
    }

    fn found(connections: &mut Connections, now: Instant, addr: SocketAddr) -> Vec<Command> {
        let mut commands = Vec::new();
        connections.found(now, &[addr], &mut commands);
        commands
    }

    fn incoming(connections: &mut Connections, now: Instant, addr: SocketAddr) -> Vec<Command> {
        let mut commands = Vec::new();
        connections.incoming(now, addr, &mut commands);
        commands
    }

    fn dial(connections: &mut Connections, now: Instant) -> Vec<Command> {
        let mut commands = Vec::new();
        connections.dial(now, &mut commands);
        commands
    }

    fn ended(connections: &mut Connections, now: Instant, id: SessionId) -> Vec<Command> {
        let mut commands = Vec::new();
        connections.ended(now, id, &mut commands);
        commands
    }

    fn dial_of(id: SessionId, addr: SocketAddr) -> Command {
        Command::Dial {
            id,
            addr,
            timeout: ConnectConfig::default().connect_timeout,
        }
    }

    #[test]
    fn no_two_connections_have_the_same_id() {
        let now = Instant::now();
        let mut connections = Connections::new(ConnectConfig::default());
        let a = begun(&found(&mut connections, now, addr(1)));
        let b = begun(&incoming(&mut connections, now, addr(2)));
        ended(&mut connections, now, a);
        ended(&mut connections, now, b);
        let c = begun(&found(&mut connections, now, addr(3)));
        assert!(a != b && b != c && a != c);
    }

    #[test]
    fn remembers_each_one_until_its_end() {
        let now = Instant::now();
        let mut connections = Connections::new(ConnectConfig::default());
        let dialed = begun(&found(&mut connections, now, addr(1)));
        let accepted = begun(&incoming(&mut connections, now, addr(2)));
        for id in [dialed, accepted] {
            assert!(connections.is_connecting(id));
            assert!(!connections.is_empty());
            ended(&mut connections, now, id);
            assert!(!connections.is_connecting(id));
            assert_eq!(ended(&mut connections, now, id), []);
        }
        assert!(connections.is_empty());
    }

    #[test]
    fn only_dials_and_ready_peers_count_for_max_peers() {
        let now = Instant::now();
        let config = ConnectConfig {
            max_peers: NonZeroUsize::MIN,
            ..ConnectConfig::default()
        };

        let mut connections = Connections::new(config.clone());
        incoming(&mut connections, now, addr(1));
        let dialed = begun(&found(&mut connections, now, addr(2)));
        assert_eq!(found(&mut connections, now, addr(3)), []);
        assert!(connections.is_connecting(dialed));

        let mut connections = Connections::new(config);
        let accepted = begun(&incoming(&mut connections, now, addr(1)));
        connections.connected(now, accepted);
        assert!(!connections.is_connecting(accepted));
        assert_eq!(found(&mut connections, now, addr(2)), []);
    }

    #[test]
    fn an_address_is_lost_only_with_its_last_session() {
        let now = Instant::now();
        let first_redial = ConnectConfig::default().first_redial.get();
        let mut connections = Connections::new(ConnectConfig::default());
        let a = begun(&found(&mut connections, now, addr(1)));
        let b = begun(&incoming(&mut connections, now, addr(1)));
        connections.connected(now, b);
        assert_eq!(ended(&mut connections, now, a), []);
        assert_eq!(dial(&mut connections, now + first_redial), []);
        assert_eq!(dial(&mut connections, now + 100 * first_redial), []);

        let end = now + 101 * first_redial;
        assert_eq!(ended(&mut connections, end, b), []);
        let almost = end + first_redial - Duration::from_millis(1);
        assert_eq!(dial(&mut connections, almost), []);
        let commands = dial(&mut connections, end + first_redial);
        assert_eq!(commands, [dial_of(begun(&commands), addr(1))]);
    }

    #[test]
    fn nothing_starts_once_closed() {
        let now = Instant::now();
        let mut connections = Connections::new(ConnectConfig::default());
        let dialing = begun(&found(&mut connections, now, addr(1)));
        let ready = begun(&incoming(&mut connections, now, addr(2)));
        connections.connected(now, ready);

        let mut commands = Vec::new();
        connections.close(&mut commands);
        assert_eq!(commands, [Command::HangUp(dialing)]);
        assert_eq!(
            incoming(&mut connections, now, addr(3)),
            [Command::Refuse(addr(3))]
        );
        assert_eq!(found(&mut connections, now, addr(4)), []);
        assert_eq!(dial(&mut connections, now), []);

        for id in [dialing, ready] {
            assert!(!connections.is_empty());
            assert_eq!(ended(&mut connections, now, id), []);
        }
        assert!(connections.is_empty());
    }
}
