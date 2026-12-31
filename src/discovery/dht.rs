//! Finds peers through the DHT.

use std::net::SocketAddr;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Result, bail};
use log::{error, info};
use mainline::async_dht::AsyncDht;
use mainline::{DhtBuilder, Id};
use tokio::sync::mpsc;
use tokio::task::spawn_blocking;
use tokio_stream::StreamExt;

use crate::core::Sha1;

/// Our node on the DHT. It starts with the first search, and is kept from one search to
/// the next.
pub struct Node {
    builder: DhtBuilder,
    info_hash: Id,
    /// Where we listen for peers
    port: u16,
    found: mpsc::Sender<SocketAddr>,
    /// `None` before the first search, while a search has it, and after one that failed
    running: Mutex<Option<AsyncDht>>,
}

impl Node {
    /// The peers that the node finds go into `found`.
    pub fn new(
        builder: DhtBuilder,
        info_hash: Sha1,
        port: u16,
        found: mpsc::Sender<SocketAddr>,
    ) -> Self {
        Self {
            builder,
            info_hash: Id::from(info_hash.0),
            port,
            found,
            running: Mutex::new(None),
        }
    }

    /// Announces us and searches once. Fails if it can't reach the DHT. The next search
    /// starts a new node then, because a node resolves the bootstrap hosts only when it
    /// starts. One that started offline would never reach the DHT.
    pub async fn search(&self) -> Result<()> {
        let running = self.running().take();
        let dht = match running {
            Some(dht) => dht,
            None => {
                info!("starting DHT node...");
                let builder = self.builder.clone();
                // Blocks until the node's thread has resolved the bootstrap hosts
                spawn_blocking(move || builder.build()).await??.as_async()
            }
        };
        if !dht.bootstrapped().await {
            bail!("DHT node failed to bootstrap");
        }

        let info_hash = self.info_hash;
        match dht.announce_peer(info_hash, Some(self.port)).await {
            Ok(_) => info!("announced on DHT for info_hash {info_hash:?}"),
            Err(err) => error!("failed to announce on DHT: {err}"),
        }

        let mut results = dht.get_peers(info_hash);
        while let Some(peers) = results.next().await {
            info!("DHT discovered {} peer(s)", peers.len());
            for peer in peers {
                if self.found.send(SocketAddr::from(peer)).await.is_err() {
                    return Ok(());
                }
            }
        }
        info!("DHT search ended");
        *self.running() = Some(dht);
        Ok(())
    }

    fn running(&self) -> MutexGuard<'_, Option<AsyncDht>> {
        self.running.lock().expect("no holder panics")
    }
}

/// The searches run on a network of nodes on loopback, never on the real DHT.
#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddrV4, UdpSocket};
    use std::time::Duration;

    use mainline::{Dht, Testnet};
    use tokio::time::sleep;

    use super::*;
    use crate::fixtures::{node_of, soon, testnet, udp_port_is_free, unused_udp_port};

    const INFO_HASH: Sha1 = Sha1([7; 20]);
    const US: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 6881);
    const OTHER: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 7000);
    const SHORT: Duration = Duration::from_millis(50);

    async fn announce_other(testnet: &Testnet) -> AsyncDht {
        let other = node_of(testnet).build().expect("no node").as_async();
        other
            .announce_peer(Id::from(INFO_HASH.0), Some(OTHER.port()))
            .await
            .expect("announce failed");
        other
    }

    /// A node that announces [`US`], and what it finds
    fn searcher(builder: DhtBuilder) -> (Node, mpsc::Receiver<SocketAddr>) {
        let (found_tx, found) = mpsc::channel(1000);
        (Node::new(builder, INFO_HASH, US.port(), found_tx), found)
    }

    /// Searches once, and returns what that finds. Some of it comes several times.
    async fn search(
        node: &Node,
        found: &mut mpsc::Receiver<SocketAddr>,
    ) -> Result<Vec<SocketAddr>> {
        soon(node.search()).await?;
        Ok(std::iter::from_fn(|| found.try_recv().ok()).collect())
    }

    #[tokio::test]
    async fn finds_a_peer_and_announces_us() {
        let testnet = testnet();
        let other = announce_other(&testnet).await;
        let (node, mut found) = searcher(node_of(&testnet));

        let peers = search(&node, &mut found).await.unwrap();

        assert!(peers.contains(&OTHER.into()), "{peers:?}");
        let mut announced = other.get_peers(Id::from(INFO_HASH.0));
        soon(async {
            while let Some(peers) = announced.next().await {
                if peers.contains(&US) {
                    return;
                }
            }
            panic!("we were not announced");
        })
        .await;
    }

    #[tokio::test]
    async fn a_second_search_uses_the_same_node() {
        let testnet = testnet();
        let port = unused_udp_port();
        let mut builder = node_of(&testnet);
        builder.port(port);
        let (node, mut found) = searcher(builder);
        let peers = search(&node, &mut found).await.unwrap();
        assert!(peers.contains(&US.into()), "{peers:?}");

        // A node that was dropped lets go of its port within 50 ms. With the port taken,
        // a second node can't start.
        sleep(Duration::from_millis(500)).await;
        let taken = UdpSocket::bind((Ipv4Addr::LOCALHOST, port));
        assert!(taken.is_err(), "the node is gone");
        announce_other(&testnet).await;

        let peers = search(&node, &mut found).await.unwrap();
        assert!(peers.contains(&OTHER.into()), "{peers:?}");
    }

    #[tokio::test]
    async fn gets_over_nodes_that_cant_reach_the_dht() {
        let held = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let silent = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let entry = silent.local_addr().unwrap();
        let mut builder = Dht::builder();
        builder
            .bootstrap(&[entry])
            .bind_address(Ipv4Addr::LOCALHOST)
            .port(port)
            .request_timeout(Duration::from_millis(300));
        let (node, mut found) = searcher(builder);

        let error = search(&node, &mut found).await.unwrap_err().to_string();
        assert!(error.contains("in use"), "{error}");

        // What a node is like when it starts offline
        drop(held);
        let error = search(&node, &mut found).await.unwrap_err().to_string();
        assert!(error.contains("failed to bootstrap"), "{error}");
        udp_port_is_free(port).await;

        drop(silent);
        let _entry = Dht::builder()
            .server_mode()
            .no_bootstrap()
            .bind_address(Ipv4Addr::LOCALHOST)
            .port(entry.port())
            .build()
            .expect("no entry point");
        let peers = search(&node, &mut found).await.unwrap();
        assert!(peers.contains(&US.into()), "{peers:?}");
    }

    #[tokio::test]
    async fn a_search_that_nobody_reads_can_be_dropped() {
        let testnet = testnet();
        let port = unused_udp_port();
        let mut builder = node_of(&testnet);
        builder.port(port);
        // There is room for one address, and every node of the testnet sends some
        let (found_tx, found) = mpsc::channel(1);
        let node = Node::new(builder, INFO_HASH, US.port(), found_tx);

        let something_found = async {
            while found.is_empty() {
                sleep(SHORT).await;
            }
        };
        tokio::select! {
            ended = node.search() => panic!("it ended: {ended:?}"),
            () = soon(something_found) => {}
        }

        // The search had the node
        udp_port_is_free(port).await;
    }
}
