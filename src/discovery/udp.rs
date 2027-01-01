//! Announces over UDP (BEP 15). All numbers are big-endian.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio::net::{UdpSocket, lookup_host};
use tokio::time::timeout;
use tokio_util::bytes::{Buf, BufMut, Bytes};

use super::config::TrackerConfig;
use super::request::AnnounceRequest;
use super::response::{AnnounceResponse, compact_addresses, one_line};
use crate::core::NonZeroDuration;
use crate::swarm::event::AnnounceEvent;

/// Goes in the place of the connection id until we have one
const PROTOCOL_ID: u64 = 0x417_2710_1980;

const ACTION_CONNECT: u32 = 0;
const ACTION_ANNOUNCE: u32 = 1;
const ACTION_ERROR: u32 = 3;

/// How much of an answer to an announce comes before the peers: the interval, and the
/// numbers of leechers and seeders
const ANNOUNCE_NUMBERS: usize = 12;

/// No UDP packet is longer.
const MAX_PACKET: usize = u16::MAX as usize;

/// Announces to a tracker, and returns what it says. `host` is as in a URL: an IPv6
/// address has brackets. The caller limits the time.
pub async fn announce(
    host: &str,
    port: u16,
    request: &AnnounceRequest,
    config: &TrackerConfig,
) -> Result<AnnounceResponse> {
    let addrs = lookup_host(format!("{host}:{port}")).await?.collect();
    let (socket, connection_id) = connect_to_first(addrs, config.first_resend).await?;

    let announce = announce_request(connection_id, rand::random(), request);
    let answer = ask(&socket, &announce, ANNOUNCE_NUMBERS, config.first_resend).await?;
    read_announce(answer, socket.peer_addr()?)
}

/// What a packet from the tracker's address means for the request that we sent.
#[derive(Debug, PartialEq)]
enum Answer {
    /// It can't be the answer: anyone can send us one
    Unrelated,
    /// What comes after the header
    Accepted(Bytes),
    /// The tracker's message, as one line
    Refused(String),
}

fn connect_request(transaction_id: u32) -> Vec<u8> {
    header(PROTOCOL_ID, ACTION_CONNECT, transaction_id)
}

fn announce_request(connection_id: u64, transaction_id: u32, request: &AnnounceRequest) -> Vec<u8> {
    let mut announce = header(connection_id, ACTION_ANNOUNCE, transaction_id);
    announce.put_slice(&request.info_hash.0);
    announce.put_slice(&request.peer_id.0);
    announce.put_u64(request.downloaded);
    announce.put_u64(request.left);
    announce.put_u64(request.uploaded);
    announce.put_u32(match request.event {
        None => 0,
        Some(AnnounceEvent::Started) => 2,
        Some(AnnounceEvent::Stopped) => 3,
    });
    // Our IP address is the one that the packet comes from
    announce.put_u32(0);
    // The key, which tells the tracker that it is still us when our address changes
    announce.put_slice(&request.peer_id.0[16..]);
    // The tracker decides how many peers we get
    announce.put_i32(-1);
    announce.put_u16(request.port);
    announce
}

/// What every request starts with. The last 4 bytes are its transaction id, and an answer
/// starts with the last 8.
fn header(connection_id: u64, action: u32, transaction_id: u32) -> Vec<u8> {
    let mut header = Vec::new();
    header.put_u64(connection_id);
    header.put_u32(action);
    header.put_u32(transaction_id);
    header
}

/// `min_len` is how much has to come after the header.
fn judge(request: &[u8], packet: &[u8], min_len: usize) -> Answer {
    let expected = &request[8..16];
    let refused = [&ACTION_ERROR.to_be_bytes(), &request[12..16]].concat();
    if let Some(message) = packet.strip_prefix(&refused[..]) {
        return Answer::Refused(one_line(message));
    }
    match packet.strip_prefix(expected) {
        Some(answer) if answer.len() >= min_len => Answer::Accepted(Bytes::copy_from_slice(answer)),
        _ => Answer::Unrelated,
    }
}

/// Reads the answer to an announce. The peers have the kind of address that the tracker has.
/// `answer` has at least [`ANNOUNCE_NUMBERS`] bytes, or this panics.
fn read_announce(mut answer: Bytes, tracker: SocketAddr) -> Result<AnnounceResponse> {
    let interval = answer.get_u32();
    let _leechers = answer.get_u32();
    let _seeders = answer.get_u32();
    // Only the whole entries, because a packet may be longer than we expect
    let peers = match tracker {
        SocketAddr::V4(_) => compact_addresses::<4>(&answer[..answer.len() / 6 * 6])?,
        SocketAddr::V6(_) => compact_addresses::<16>(&answer[..answer.len() / 18 * 18])?,
    };
    Ok(AnnounceResponse {
        interval: Duration::from_secs(interval.into()),
        token: None,
        peers,
        skipped_peers: 0,
    })
}

/// Connects to the first address where that doesn't fail.
///
/// IPv4 goes first: a tracker tells us only about peers with the kind of address that we
/// use, and most have IPv4.
async fn connect_to_first(
    mut addrs: Vec<SocketAddr>,
    first_resend: NonZeroDuration,
) -> Result<(UdpSocket, u64)> {
    addrs.sort_by_key(SocketAddr::is_ipv6);
    let mut failure = anyhow!("the host has no address");
    for addr in addrs {
        match connect(addr, first_resend).await {
            Ok(connected) => return Ok(connected),
            Err(err) => failure = err,
        }
    }
    Err(failure)
}

/// Returns a socket that receives only what comes from `addr`, and the connection id.
async fn connect(addr: SocketAddr, first_resend: NonZeroDuration) -> Result<(UdpSocket, u64)> {
    let socket = match addr {
        SocketAddr::V4(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?,
        SocketAddr::V6(_) => UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0)).await?,
    };
    socket.connect(addr).await?;
    let request = connect_request(rand::random());
    let connection_id = ask(&socket, &request, 8, first_resend).await?.get_u64();
    Ok((socket, connection_id))
}

/// Sends `request`, again and again while there is no answer. Returns what comes after the
/// header, at least `min_len` bytes.
async fn ask(
    socket: &UdpSocket,
    request: &[u8],
    min_len: usize,
    first_resend: NonZeroDuration,
) -> Result<Bytes> {
    let mut packet = vec![0; MAX_PACKET];
    let mut resend = first_resend.get();
    loop {
        socket.send(request).await?;
        let answer = receive(socket, request, min_len, &mut packet);
        if let Ok(answer) = timeout(resend, answer).await {
            return answer;
        }
        resend = resend.saturating_mul(2);
    }
}

/// Waits for the answer to `request`, and ignores unrelated packets.
async fn receive(
    socket: &UdpSocket,
    request: &[u8],
    min_len: usize,
    packet: &mut [u8],
) -> Result<Bytes> {
    loop {
        let len = socket.recv(packet).await?;
        match judge(request, &packet[..len], min_len) {
            Answer::Unrelated => {}
            Answer::Accepted(answer) => return Ok(answer),
            Answer::Refused(message) => bail!("tracker refused the announce: {message}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
    use std::time::Duration;

    use tokio::time::Instant;

    use super::*;
    use crate::core::{PeerId, Sha1};
    use crate::fixtures::{UdpRequest, UdpTracker, non_zero_duration, soon};

    const IPV4: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
    const IPV6: IpAddr = IpAddr::V6(Ipv6Addr::LOCALHOST);
    const CONNECTION_ID: &[u8; 8] = b"\x01\x02\x03\x04\x05\x06\x07\x08";
    const TRANSACTION_ID: &[u8; 4] = b"\x0A\x0B\x0C\x0D";
    /// An interval of 600 s, 3 leechers and 4 seeders
    const NUMBERS: &[u8; 12] = b"\0\0\x02\x58\0\0\0\x03\0\0\0\x04";
    /// `1.2.3.4:1234` and `5.6.7.8:5678`
    const PEERS: &[u8; 12] = b"\x01\x02\x03\x04\x04\xD2\x05\x06\x07\x08\x16\x2E";
    /// `IPV6_ADDRESSES`
    const IPV6_PEERS: &[u8; 36] = b"\x20\x01\x0D\xB8\0\0\0\0\0\0\0\0\0\0\0\x01\x04\xD2\
        \x20\x01\x0D\xB8\0\0\0\0\0\0\0\0\0\0\0\x02\x16\x2E";
    const IPV6_ADDRESSES: [&str; 2] = ["[2001:db8::1]:1234", "[2001:db8::2]:5678"];

    fn request() -> AnnounceRequest {
        AnnounceRequest {
            info_hash: Sha1(*b"iiiiiiiiiiiiiiiiiiii"),
            peer_id: PeerId(*b"-RT0001-abcdefghWXYZ"),
            port: 6881,
            uploaded: 10,
            downloaded: 20,
            left: 0x01_0000_0000,
            event: Some(AnnounceEvent::Started),
            token: None,
        }
    }

    #[test]
    fn the_requests_are_what_bep_15_says() {
        let transaction_id = u32::from_be_bytes(*TRANSACTION_ID);

        let connect = connect_request(transaction_id);
        let announce = announce_request(
            u64::from_be_bytes(*CONNECTION_ID),
            transaction_id,
            &request(),
        );

        let expected = [
            b"\0\0\x04\x17\x27\x10\x19\x80\0\0\0\0".as_slice(),
            TRANSACTION_ID,
        ];
        assert_eq!(connect, expected.concat());
        let expected = [
            CONNECTION_ID.as_slice(),
            b"\0\0\0\x01",
            TRANSACTION_ID,
            b"iiiiiiiiiiiiiiiiiiii-RT0001-abcdefghWXYZ",
            // Downloaded, left and uploaded
            b"\0\0\0\0\0\0\0\x14\0\0\0\x01\0\0\0\0\0\0\0\0\0\0\0\x0A",
            // Event, IP address, key, number of peers and port
            b"\0\0\0\x02\0\0\0\0WXYZ\xFF\xFF\xFF\xFF\x1A\xE1",
        ];
        assert_eq!(announce, expected.concat());
    }

    #[test]
    fn packets_that_cant_be_the_answer_are_unrelated() {
        let transaction_id = u32::from_be_bytes(*TRANSACTION_ID);
        let connect = connect_request(transaction_id);
        let id = TRANSACTION_ID.as_slice();
        let other_id = [id[0], id[1], id[2], !id[3]];
        for packet in [
            b"".as_slice(),
            b"\0\0\0\0",
            b"\0\0\0\x03",
            &[b"\0\0\0\0", id].concat(),
            &[b"\0\0\0\0", id, b"7 bytes"].concat(),
            &[b"\0\0\0\0", &other_id[..], b"wrong id"].concat(),
            &[b"\0\0\0\x01", id, b"announce"].concat(),
            &[b"\0\0\0\x02", id, b"a scrape"].concat(),
            &[b"\0\0\0\x03", &other_id[..], b"an error"].concat(),
        ] {
            assert_eq!(judge(&connect, packet, 8), Answer::Unrelated, "{packet:?}");
        }

        let announce = announce_request(7, !transaction_id, &request());
        // An answer to the first request that was late
        let late = [&connect[8..], b"too late, and more"].concat();
        let short = [&announce[8..16], &NUMBERS[..11]].concat();
        for packet in [late, short] {
            assert_eq!(
                judge(&announce, &packet, 12),
                Answer::Unrelated,
                "{packet:?}"
            );
        }
    }

    #[test]
    fn a_refusal_is_one_short_line() {
        let connect = connect_request(u32::from_be_bytes(*TRANSACTION_ID));
        let refusal = |message: &[u8]| [b"\0\0\0\x03", TRANSACTION_ID.as_slice(), message].concat();
        let long = format!("unknown\r\nhash{}", "\n".repeat(1000));

        let answer = judge(&connect, &refusal(long.as_bytes()), 8);

        let Answer::Refused(message) = answer else {
            panic!("{answer:?}");
        };
        assert!(message.starts_with("unknown  hash"), "{message}");
        assert_eq!(message.lines().count(), 1);
        assert!(message.chars().count() < 300, "{message}");
        // It may be shorter than what we wait for
        assert_eq!(
            judge(&connect, &refusal(b""), 8),
            Answer::Refused(String::new())
        );
    }

    #[test]
    fn an_answer_may_be_longer_than_expected() {
        let connect = connect_request(u32::from_be_bytes(*TRANSACTION_ID));
        let longer = [CONNECTION_ID.as_slice(), b"more"].concat();
        let packet = [&connect[8..], &longer].concat();
        assert_eq!(judge(&connect, &packet, 8), Answer::Accepted(longer.into()));

        let longer = Bytes::from([NUMBERS.as_slice(), PEERS, b"more"].concat());
        let response = read_announce(longer, (IPV4, 80).into()).unwrap();
        assert_eq!(response.peers.len(), 2);
    }

    #[test]
    fn the_peers_have_addresses_of_the_kind_that_the_tracker_has() {
        let ipv4 = (IPV4, PEERS.as_slice(), ["1.2.3.4:1234", "5.6.7.8:5678"]);
        let ipv6 = (IPV6, IPV6_PEERS.as_slice(), IPV6_ADDRESSES);
        for (ip, list, peers) in [ipv4, ipv6] {
            let answer = Bytes::from([NUMBERS.as_slice(), list].concat());

            let response = read_announce(answer, (ip, 80).into());

            assert_eq!(response.unwrap(), expected_response(peers));
        }
        let no_peers = read_announce(Bytes::from_static(NUMBERS), (IPV4, 80).into());
        assert!(no_peers.unwrap().peers.is_empty());
    }

    /// What we make of `NUMBERS` and a list of these peers
    fn expected_response(peers: [&str; 2]) -> AnnounceResponse {
        AnnounceResponse {
            interval: Duration::from_secs(600),
            token: None,
            peers: peers.map(|peer| peer.parse().unwrap()).to_vec(),
            skipped_peers: 0,
        }
    }

    /// Even a slow machine sends nothing twice.
    fn config() -> TrackerConfig {
        TrackerConfig {
            first_resend: NonZeroDuration::MAX,
            ..TrackerConfig::default()
        }
    }

    /// Announces to `tracker`, which does what `play` says.
    async fn exchange<R>(
        tracker: &UdpTracker,
        config: TrackerConfig,
        play: impl Future<Output = R>,
    ) -> (Result<AnnounceResponse>, R) {
        let (host, port) = match tracker.addr() {
            SocketAddr::V4(addr) => (addr.ip().to_string(), addr.port()),
            SocketAddr::V6(addr) => (format!("[{}]", addr.ip()), addr.port()),
        };
        let request = request();
        let announcing = announce(&host, port, &request, &config);
        soon(async { tokio::join!(announcing, play) }).await
    }

    #[tokio::test]
    async fn announces_in_two_requests() {
        let tracker = UdpTracker::start(IPV6).await;

        let (response, (connect, announce)) = exchange(&tracker, config(), async {
            let connect = tracker.receive().await;
            let longer = [CONNECTION_ID.as_slice(), b"more"].concat();
            tracker.answer(&connect, &longer).await;
            let announce = tracker.receive().await;
            let answer = [NUMBERS.as_slice(), IPV6_PEERS].concat();
            tracker.answer(&announce, &answer).await;
            (connect.packet, announce.packet)
        })
        .await;

        assert_eq!(response.unwrap(), expected_response(IPV6_ADDRESSES));
        let transaction_id = |packet: &[u8]| u32::from_be_bytes(packet[12..16].try_into().unwrap());
        let (connect_id, announce_id) = (transaction_id(&connect), transaction_id(&announce));
        assert_ne!(announce_id, connect_id);
        assert_eq!(connect, connect_request(connect_id));
        let connection_id = u64::from_be_bytes(*CONNECTION_ID);
        let expected = announce_request(connection_id, announce_id, &request());
        assert_eq!(announce, expected);
    }

    #[tokio::test]
    async fn a_request_that_is_lost_is_sent_again_after_growing_waits() {
        let tracker = UdpTracker::start(IPV4).await;
        let first_resend = non_zero_duration(Duration::from_millis(20));
        let config = TrackerConfig {
            first_resend,
            ..config()
        };
        let started = Instant::now();

        let (response, ()) = exchange(&tracker, config, async {
            let connect = tracker.receive().await;
            for wait in [1, 1 + 2, 1 + 2 + 4, 1 + 2 + 4 + 8] {
                assert_eq!(tracker.receive().await.packet, connect.packet);
                assert!(started.elapsed() >= first_resend.get() * wait);
            }
            tracker.answer(&connect, CONNECTION_ID).await;

            let mut lost = tracker.receive().await;
            // Sent before the answer arrived
            while lost.packet == connect.packet {
                lost = tracker.receive().await;
            }
            let announce = tracker.receive().await;
            assert_eq!(announce.packet, lost.packet);
            tracker.answer(&announce, NUMBERS).await;
        })
        .await;

        response.unwrap();
    }

    #[tokio::test]
    async fn packets_that_cant_be_the_answer_dont_end_the_wait() {
        let tracker = UdpTracker::start(IPV4).await;
        let stranger = UdpTracker::start(IPV4).await;

        let (response, announce) = exchange(&tracker, config(), async {
            let connect = tracker.receive().await;
            tracker.answer(&connect, b"7 bytes").await;
            stranger.answer(&connect, b"stranger").await;
            tracker.answer(&connect, CONNECTION_ID).await;

            let announce = tracker.receive().await;
            tracker.answer(&announce, &NUMBERS[..11]).await;
            tracker
                .answer(&announce, &[NUMBERS.as_slice(), PEERS].concat())
                .await;
            announce.packet
        })
        .await;

        assert_eq!(announce[..8], *CONNECTION_ID);
        assert_eq!(response.unwrap().peers.len(), 2);
    }

    #[tokio::test]
    async fn an_error_answer_fails_the_announce_with_its_message() {
        let tracker = UdpTracker::start(IPV4).await;
        let refuse = async |request: &UdpRequest| {
            let id = &request.packet[12..16];
            let packet = [b"\0\0\0\x03", id, b"unknown hash"].concat();
            tracker.send(&packet, request.from).await;
        };

        let (to_connect, ()) = exchange(&tracker, config(), async {
            refuse(&tracker.receive().await).await;
        })
        .await;
        let (to_announce, ()) = exchange(&tracker, config(), async {
            let connect = tracker.receive().await;
            tracker.answer(&connect, CONNECTION_ID).await;
            refuse(&tracker.receive().await).await;
        })
        .await;

        for result in [to_connect, to_announce] {
            let error = format!("{:#}", result.expect_err("accepted a refusal"));
            assert!(error.contains("unknown hash"), "{error}");
        }
    }

    /// Which of `addrs` we connect to. `tracker` answers.
    async fn connected(addrs: [SocketAddr; 2], tracker: &UdpTracker) -> SocketAddr {
        let answering = async {
            loop {
                let connect = tracker.receive().await;
                tracker.answer(&connect, CONNECTION_ID).await;
            }
        };
        // Linux tells us of a refusal only when we send again
        let connecting =
            connect_to_first(addrs.to_vec(), non_zero_duration(Duration::from_millis(20)));
        let connected = tokio::select! {
            connected = soon(connecting) => connected,
            () = answering => unreachable!("it goes on for ever"),
        };
        connected.unwrap().0.peer_addr().unwrap()
    }

    #[tokio::test]
    async fn an_ipv4_address_goes_before_an_ipv6_address() {
        let (ipv6, ipv4) = (UdpTracker::start(IPV6).await, UdpTracker::start(IPV4).await);
        for addrs in [[ipv6.addr(), ipv4.addr()], [ipv4.addr(), ipv6.addr()]] {
            assert_eq!(connected(addrs, &ipv4).await, ipv4.addr());
        }
    }

    #[tokio::test]
    async fn an_address_that_fails_is_skipped() {
        let tracker = UdpTracker::start(IPV6).await;
        // The OS refuses to broadcast for a socket that didn't ask for it
        let broadcast = SocketAddr::from((Ipv4Addr::BROADCAST, tracker.addr().port()));
        // Refuses packets, because this socket takes them only from the tracker
        let deaf = UdpSocket::bind((IPV4, 0)).await.unwrap();
        deaf.connect(UdpTracker::start(IPV4).await.addr())
            .await
            .unwrap();
        for bad in [broadcast, deaf.local_addr().unwrap()] {
            let addrs = [bad, tracker.addr()];
            assert_eq!(connected(addrs, &tracker).await, tracker.addr());
        }
    }
}
