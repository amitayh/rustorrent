//! Finds peers through the DHT.

use std::io;
use std::net::SocketAddr;

use anyhow::{Result, bail};
use log::{error, info};
use mainline::Dht;
use mainline::Id;
use mainline::async_dht::AsyncDht;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_util::sync::CancellationToken;

use crate::core::Sha1;

/// Looks up the torrent once: announces that we listen on `port`, sends the
/// peers it finds into `found`, and returns. `stop` ends it at any point.
pub async fn search(
    info_hash: Sha1,
    port: u16,
    found: mpsc::Sender<SocketAddr>,
    stop: CancellationToken,
) {
    search_from(Dht::client, info_hash, port, found, stop).await
}

/// [`search`] through the node that `start` creates.
async fn search_from(
    start: impl FnOnce() -> io::Result<Dht> + Send + 'static,
    info_hash: Sha1,
    port: u16,
    found: mpsc::Sender<SocketAddr>,
    stop: CancellationToken,
) {
    let lookup = async {
        info!("starting DHT node...");
        // Blocks until the node's thread has resolved the bootstrap hosts
        let dht = tokio::task::spawn_blocking(start).await??.as_async();
        look_up(dht, Id::from(info_hash.0), port, found).await
    };
    tokio::select! {
        biased;
        () = stop.cancelled() => info!("DHT search stopped"),
        result = lookup => {
            if let Err(err) = result {
                error!("DHT search failed: {err:#}");
            }
        }
    }
}

async fn look_up(
    dht: AsyncDht,
    info_hash: Id,
    port: u16,
    found: mpsc::Sender<SocketAddr>,
) -> Result<()> {
    if !dht.bootstrapped().await {
        bail!("DHT node failed to bootstrap");
    }

    match dht.announce_peer(info_hash, Some(port)).await {
        Ok(_) => info!("announced on DHT for info_hash {info_hash:?}"),
        Err(err) => error!("failed to announce on DHT: {err}"),
    }

    let mut results = dht.get_peers(info_hash);
    while let Some(peers) = results.next().await {
        info!("DHT discovered {} peer(s)", peers.len());
        for peer in peers {
            if found.send(SocketAddr::from(peer)).await.is_err() {
                return Ok(());
            }
        }
    }
    info!("DHT search ended");
    Ok(())
}

/// The searches run on a network of nodes on loopback, never on the real DHT.
#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::net::Ipv4Addr;
    use std::time::Duration;

    use mainline::Testnet;
    use tokio::time::{sleep, timeout};

    use super::*;

    const INFO_HASH: Sha1 = Sha1([7; 20]);

    fn testnet() -> Testnet {
        Testnet::builder(10).build().expect("no testnet")
    }

    fn node_of(testnet: &Testnet) -> impl FnOnce() -> io::Result<Dht> + Send + 'static {
        let bootstrap = testnet.bootstrap.clone();
        move || {
            Dht::builder()
                .bootstrap(&bootstrap)
                .bind_address(Ipv4Addr::LOCALHOST)
                .build()
        }
    }

    #[tokio::test]
    async fn finds_a_peer_announces_us_and_ends() {
        let testnet = testnet();
        let other = testnet.nodes[0].clone().as_async();
        let id = Id::from(INFO_HASH.0);
        other
            .announce_peer(id, Some(7000))
            .await
            .expect("announce failed");

        let (found_tx, mut found) = mpsc::channel(8);
        let search = tokio::spawn(search_from(
            node_of(&testnet),
            INFO_HASH,
            6881,
            found_tx,
            CancellationToken::new(),
        ));
        // The channel closes when the search ends by itself
        let peers = timeout(Duration::from_secs(20), async {
            let mut peers = HashSet::new();
            while let Some(peer) = found.recv().await {
                peers.insert(peer);
            }
            peers
        })
        .await
        .expect("the search did not end");
        search.await.expect("the search panicked");

        assert!(
            peers.contains(&"127.0.0.1:7000".parse().unwrap()),
            "{peers:?}"
        );
        let mut announced = other.get_peers(id);
        let us = "127.0.0.1:6881".parse().unwrap();
        timeout(Duration::from_secs(20), async {
            while let Some(peers) = announced.next().await {
                if peers.contains(&us) {
                    return;
                }
            }
            panic!("we were not announced");
        })
        .await
        .expect("no answer from the testnet");
    }

    #[tokio::test]
    async fn stopping_interrupts_the_search() {
        let testnet = testnet();
        // Room for nothing, and nobody reads: it can't end by itself once it
        // has found itself
        let (found, _unread) = mpsc::channel(1);
        found
            .try_send("127.0.0.1:1".parse().unwrap())
            .expect("no room");
        let stop = CancellationToken::new();
        let search = tokio::spawn(search_from(
            node_of(&testnet),
            INFO_HASH,
            6881,
            found,
            stop.clone(),
        ));
        sleep(Duration::from_millis(200)).await;
        assert!(!search.is_finished());

        stop.cancel();

        timeout(Duration::from_secs(10), search)
            .await
            .expect("the search did not stop")
            .expect("the search panicked");
    }
}
