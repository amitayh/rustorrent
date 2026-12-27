//! Announces to a tracker over UDP (BEP 15).

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Result, anyhow, bail, ensure};
use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;

use super::request::{AnnounceEvent, AnnounceRequest};
use super::response::{AnnounceResponse, compact_address, one_line};

/// Stands for the connection id in the packet that asks for one
const PROTOCOL_ID: u64 = 0x417_2710_1980;

const CONNECT: u32 = 0;
const ANNOUNCE: u32 = 1;
const ERROR: u32 = 3;

/// The action and the transaction id, which every answer starts with
const HEADER: usize = 8;

/// The interval, and the numbers of leechers and seeders
const ANNOUNCE_FIELDS: usize = 12;

/// The longest payload of a UDP packet
const MAX_PACKET: usize = 65_535;

/// Announces once. Packets can get lost, so each is sent again every `resend` until
/// the answer comes. The caller limits the whole time.
pub async fn announce(request: &AnnounceRequest, resend: Duration) -> Result<AnnounceResponse> {
    let exchange = Exchange {
        socket: connect(request).await?,
        resend,
    };
    let answer = exchange.ask(PROTOCOL_ID, CONNECT, &[]).await?;
    let (id, _) = answer
        .split_first_chunk()
        .ok_or_else(|| anyhow!("the tracker's connection id is too short"))?;
    let connection_id = u64::from_be_bytes(*id);

    let body = announce_body(request);
    let answer = exchange.ask(connection_id, ANNOUNCE, &body).await?;
    // The peers have the kind of address that we reached the tracker with
    parse_answer(&answer, exchange.socket.peer_addr()?)
}

/// A socket that hears only the tracker.
async fn connect(request: &AnnounceRequest) -> Result<UdpSocket> {
    let url = &request.announce;
    let (Some(host), Some(port)) = (url.host_str(), url.port()) else {
        bail!("the URL of a UDP tracker needs a host and a port");
    };
    let mut addrs: Vec<_> = lookup_host(format!("{host}:{port}")).await?.collect();
    // More peers can be reached over IPv4
    addrs.sort_by_key(SocketAddr::is_ipv6);
    let mut result = Err(anyhow!("the tracker's host has no address"));
    for addr in addrs {
        match connect_to(addr).await {
            Ok(socket) => return Ok(socket),
            Err(err) => result = Err(err.into()),
        }
    }
    result
}

async fn connect_to(addr: SocketAddr) -> io::Result<UdpSocket> {
    let any: SocketAddr = match addr {
        SocketAddr::V4(_) => (Ipv4Addr::UNSPECIFIED, 0).into(),
        SocketAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let socket = UdpSocket::bind(any).await?;
    socket.connect(addr).await?;
    Ok(socket)
}

struct Exchange {
    socket: UdpSocket,
    resend: Duration,
}

impl Exchange {
    /// Sends a request until it is answered, and returns what follows the header.
    async fn ask(&self, connection_id: u64, action: u32, body: &[u8]) -> Result<Vec<u8>> {
        let transaction: u32 = rand::random();
        let mut packet = Vec::new();
        packet.extend_from_slice(&connection_id.to_be_bytes());
        packet.extend_from_slice(&action.to_be_bytes());
        packet.extend_from_slice(&transaction.to_be_bytes());
        packet.extend_from_slice(body);
        loop {
            self.socket.send(&packet).await?;
            if let Ok(answer) = timeout(self.resend, self.answer(action, transaction)).await {
                return answer;
            }
        }
    }

    /// Waits for the answer to `transaction`. Other packets are late or forged.
    async fn answer(&self, action: u32, transaction: u32) -> Result<Vec<u8>> {
        let mut packet = vec![0; MAX_PACKET];
        loop {
            let len = self.socket.recv(&mut packet).await?;
            let Some((header, body)) = packet[..len].split_first_chunk::<HEADER>() else {
                continue;
            };
            let [a, b, c, d, id @ ..] = *header;
            if u32::from_be_bytes(id) != transaction {
                continue;
            }
            let answered = u32::from_be_bytes([a, b, c, d]);
            if answered == ERROR {
                bail!("tracker refused the announce: {}", one_line(body));
            }
            ensure!(
                answered == action,
                "the tracker answered {action} with {answered}"
            );
            return Ok(body.to_vec());
        }
    }
}

/// What follows the header of an announce.
fn announce_body(request: &AnnounceRequest) -> Vec<u8> {
    let event: u32 = match request.event {
        None => 0,
        Some(AnnounceEvent::Started) => 2,
        Some(AnnounceEvent::Stopped) => 3,
    };
    let mut body = Vec::new();
    body.extend_from_slice(&request.info_hash.0);
    body.extend_from_slice(&request.peer_id.0);
    body.extend_from_slice(&request.downloaded.to_be_bytes());
    body.extend_from_slice(&request.left.to_be_bytes());
    body.extend_from_slice(&request.uploaded.to_be_bytes());
    body.extend_from_slice(&event.to_be_bytes());
    // Our address: the one that the packet comes from
    body.extend_from_slice(&[0; 4]);
    // The key tells the tracker that we are the same peer when our address changes.
    // The end of the peer id is as random, and stays the same too.
    body.extend_from_slice(&request.peer_id.0[16..]);
    // How many peers we want: as many as the tracker likes
    body.extend_from_slice(&(-1i32).to_be_bytes());
    body.extend_from_slice(&request.port.to_be_bytes());
    body
}

fn parse_answer(answer: &[u8], tracker: SocketAddr) -> Result<AnnounceResponse> {
    let Some((fields, peers)) = answer.split_first_chunk::<ANNOUNCE_FIELDS>() else {
        bail!("the tracker's answer is too short");
    };
    let interval = u32::from_be_bytes([fields[0], fields[1], fields[2], fields[3]]);
    let peers = match tracker {
        SocketAddr::V4(_) => compact_peers(peers, compact_address)?,
        SocketAddr::V6(_) => compact_peers(peers, compact_address_v6)?,
    };
    Ok(AnnounceResponse {
        interval: Duration::from_secs(interval.into()),
        tracker_id: None,
        peers,
        skipped_peers: 0,
    })
}

fn compact_peers<const LEN: usize>(
    peers: &[u8],
    read: impl Fn(&[u8; LEN]) -> SocketAddr,
) -> Result<Vec<SocketAddr>> {
    match peers.as_chunks() {
        (peers, []) => Ok(peers.iter().map(read).collect()),
        _ => bail!("compact peers of {} bytes", peers.len()),
    }
}

/// An IPv6 address and a port, in network byte order.
fn compact_address_v6(bytes: &[u8; 18]) -> SocketAddr {
    let [ip @ .., high, low] = *bytes;
    (Ipv6Addr::from(ip), u16::from_be_bytes([high, low])).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{PeerId, Sha1};

    const CONNECTION: u64 = 0x0102_0304_0506_0708;
    const PATIENCE: Duration = Duration::from_secs(10);
    const NEVER: Duration = Duration::from_secs(60 * 60);
    const PEERS: &[u8] = b"\x01\x02\x03\x04\x04\xD2\x05\x06\x07\x08\x16\x2E";

    struct Tracker(UdpSocket);

    impl Tracker {
        async fn start() -> Self {
            Self(UdpSocket::bind("127.0.0.1:0").await.unwrap())
        }

        fn request(&self, event: Option<AnnounceEvent>) -> AnnounceRequest {
            let url = format!("udp://{}/announce", self.0.local_addr().unwrap());
            AnnounceRequest {
                announce: url.parse().unwrap(),
                info_hash: Sha1([1; 20]),
                peer_id: PeerId(*b"-RS0001-abcdefghijkl"),
                port: 6881,
                uploaded: 10,
                downloaded: 20,
                left: 30,
                event,
                tracker_id: None,
            }
        }

        async fn next(&self) -> (Vec<u8>, SocketAddr) {
            let mut packet = [0; 200];
            let received = timeout(PATIENCE, self.0.recv_from(&mut packet));
            let (len, from) = received.await.expect("no packet").unwrap();
            (packet[..len].to_vec(), from)
        }

        /// Answers a request with its own transaction id.
        async fn answer(&self, to: &(Vec<u8>, SocketAddr), action: u32, body: &[u8]) {
            let packet = [&action.to_be_bytes(), &to.0[12..16], body].concat();
            self.0.send_to(&packet, to.1).await.unwrap();
        }

        /// Gives a connection id, and returns the announce that comes next.
        async fn accept(&self) -> (Vec<u8>, SocketAddr) {
            let connect = self.next().await;
            assert_eq!(connect.0.len(), 16);
            assert_eq!(connect.0[..12], *b"\0\0\x04\x17\x27\x10\x19\x80\0\0\0\0");
            self.answer(&connect, CONNECT, &CONNECTION.to_be_bytes())
                .await;
            self.next().await
        }
    }

    async fn soon(
        request: AnnounceRequest,
        resend: Duration,
        tracker: impl Future<Output = ()>,
    ) -> Result<AnnounceResponse> {
        let both = async { tokio::join!(announce(&request, resend), tracker) };
        timeout(PATIENCE, both).await.expect("it takes too long").0
    }

    #[tokio::test]
    async fn connects_announces_and_reads_the_peers() {
        let tracker = Tracker::start().await;
        let request = tracker.request(Some(AnnounceEvent::Started));

        let response = soon(request, NEVER, async {
            let announce = tracker.accept().await;
            let mut expected = CONNECTION.to_be_bytes().to_vec();
            expected.extend_from_slice(&[0, 0, 0, 1]);
            expected.extend_from_slice(&announce.0[12..16]);
            expected.extend_from_slice(&[1; 20]);
            expected.extend_from_slice(b"-RS0001-abcdefghijkl");
            for bytes in [20u64, 30, 10] {
                expected.extend_from_slice(&bytes.to_be_bytes());
            }
            expected.extend_from_slice(b"\0\0\0\x02\0\0\0\0ijkl\xff\xff\xff\xff\x1a\xe1");
            assert_eq!(announce.0, expected);
            assert_eq!(expected.len(), 98);

            let body = [b"\0\0\x02\x58\0\0\0\x05\0\0\0\x06", PEERS].concat();
            tracker.answer(&announce, ANNOUNCE, &body).await;
        })
        .await
        .unwrap();

        let expected = AnnounceResponse {
            interval: Duration::from_secs(600),
            tracker_id: None,
            peers: vec![
                "1.2.3.4:1234".parse().unwrap(),
                "5.6.7.8:5678".parse().unwrap(),
            ],
            skipped_peers: 0,
        };
        assert_eq!(response, expected);
    }

    #[tokio::test]
    async fn sends_again_what_got_lost() {
        let tracker = Tracker::start().await;
        let request = tracker.request(None);

        let response = soon(request, Duration::from_millis(100), async {
            let lost = tracker.next().await;
            let connect = tracker.next().await;
            assert_eq!(connect, lost);
            let id = CONNECTION.to_be_bytes();
            tracker.answer(&connect, CONNECT, &id).await;
            // The connect may have come once more before the answer did
            let mut announce = tracker.next().await;
            while announce.0.len() == 16 {
                announce = tracker.next().await;
            }
            let again = tracker.next().await;
            assert_eq!(again, announce);
            tracker.answer(&again, ANNOUNCE, &[0; 12]).await;
        })
        .await;

        assert_eq!(response.unwrap().peers, vec![]);
    }

    #[tokio::test]
    async fn ignores_short_packets_and_other_transactions() {
        let tracker = Tracker::start().await;
        let request = tracker.request(None);

        let response = soon(request, NEVER, async {
            let announce = tracker.accept().await;
            tracker.0.send_to(b"short", announce.1).await.unwrap();
            let mut other = announce.clone();
            other.0[12] ^= 1;
            tracker.answer(&other, ERROR, b"not for us").await;
            tracker.answer(&announce, ANNOUNCE, &[0; 12]).await;
        })
        .await;

        response.unwrap();
    }

    #[tokio::test]
    async fn the_reason_for_a_refusal_is_in_the_error() {
        let tracker = Tracker::start().await;
        let request = tracker.request(None);

        let response = soon(request, NEVER, async {
            let announce = tracker.accept().await;
            tracker.answer(&announce, ERROR, b"unknown\ntorrent").await;
        })
        .await;

        let error = response.unwrap_err().to_string();
        assert!(error.contains("unknown torrent"), "{error}");
    }

    #[test]
    fn malformed_answers_are_refused() {
        let tracker = "127.0.0.1:1".parse().unwrap();
        for len in [0, 11, 13, 17] {
            assert!(parse_answer(&vec![0; len], tracker).is_err(), "{len} bytes");
        }
    }

    #[test]
    fn a_tracker_on_ipv6_has_peers_on_ipv6() {
        let mut answer = vec![0; ANNOUNCE_FIELDS];
        answer.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        answer.extend_from_slice(&[0x1a, 0xe1]);

        let response = parse_answer(&answer, "[::1]:1".parse().unwrap()).unwrap();

        assert_eq!(response.peers, vec!["[::1]:6881".parse().unwrap()]);
    }
}
