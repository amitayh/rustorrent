use anyhow::{Result, anyhow};
use tokio::io::{AsyncRead, AsyncWrite};

use crate::core::{AsyncDecoder, AsyncEncoder};
use crate::message::Handshake;

/// A connection on which both sides sent their handshake, for the same torrent. The
/// peer is not ourselves. Only [`initiate`] and [`respond`] make these.
pub struct Handshaken<S> {
    stream: S,
}

impl<S> Handshaken<S> {
    /// The connection, right after the peer's handshake: whatever the peer sent
    /// next is still to be read.
    pub fn into_stream(self) -> S {
        self.stream
    }
}

/// Shakes hands with a peer that we connected to: we go first.
pub async fn initiate<S>(mut stream: S, ours: &Handshake) -> Result<Handshaken<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    ours.encode(&mut stream).await?;
    let theirs = Handshake::decode(&mut stream).await?;
    check(ours, &theirs)?;
    Ok(Handshaken { stream })
}

/// Shakes hands with a peer that connected to us: it goes first, and gets no
/// answer if we refuse it.
pub async fn respond<S>(mut stream: S, ours: &Handshake) -> Result<Handshaken<S>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let theirs = Handshake::decode(&mut stream).await?;
    check(ours, &theirs)?;
    ours.encode(&mut stream).await?;
    Ok(Handshaken { stream })
}

/// Fails if we refuse the peer that sent `theirs`.
fn check(ours: &Handshake, theirs: &Handshake) -> Result<()> {
    if ours.info_hash != theirs.info_hash {
        return Err(anyhow!(
            "the peer has another torrent: {:?}",
            theirs.info_hash
        ));
    }
    // Whoever tells us about peers may know our own address too
    if ours.peer_id == theirs.peer_id {
        return Err(anyhow!("we connected to ourselves"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

    use super::*;
    use crate::core::{PeerId, Sha1};

    fn handshake(torrent: u8, peer: u8) -> Handshake {
        Handshake::new(Sha1([torrent; 20]), PeerId([peer; 20]))
    }

    /// The bytes of `handshake`, as they are on the wire
    async fn encoded(handshake: &Handshake) -> Vec<u8> {
        let mut bytes = Vec::new();
        handshake.encode(&mut bytes).await.unwrap();
        bytes
    }

    /// A connection on which the peer has sent `bytes` already
    async fn peer_sent(bytes: &[u8]) -> (DuplexStream, DuplexStream) {
        let (ours, mut theirs) = duplex(1024);
        theirs.write_all(bytes).await.unwrap();
        (ours, theirs)
    }

    /// Everything we sent to the peer. Our end is closed by now.
    async fn sent(mut theirs: DuplexStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        theirs.read_to_end(&mut bytes).await.unwrap();
        bytes
    }

    /// Whichever side goes first, we refuse a peer that sends `bytes`. If the peer goes
    /// first, it gets no answer.
    async fn assert_refused(bytes: &[u8]) {
        let ours = handshake(1, 1);

        let (stream, _theirs) = peer_sent(bytes).await;
        assert!(initiate(stream, &ours).await.is_err());

        let (stream, theirs) = peer_sent(bytes).await;
        assert!(respond(stream, &ours).await.is_err());
        assert_eq!(sent(theirs).await, b"");
    }

    #[tokio::test]
    async fn both_sides_agree_on_the_same_torrent() {
        let (ours, theirs) = duplex(1024);
        let (us, them) = (handshake(1, 1), handshake(1, 2));

        let (ours, theirs) = tokio::join!(initiate(ours, &us), respond(theirs, &them));

        assert!(ours.is_ok());
        assert!(theirs.is_ok());
    }

    #[tokio::test]
    async fn a_peer_with_another_torrent_is_refused() {
        assert_refused(&encoded(&handshake(2, 2)).await).await;
    }

    #[tokio::test]
    async fn a_connection_to_ourselves_is_refused() {
        assert_refused(&encoded(&handshake(1, 1)).await).await;
    }

    #[tokio::test]
    async fn a_peer_with_another_protocol_is_refused() {
        let mut bytes = encoded(&handshake(1, 2)).await;
        bytes[1] = b'b';
        assert_refused(&bytes).await;
    }

    #[tokio::test]
    async fn what_comes_after_the_handshake_is_still_to_be_read() {
        let ours = handshake(1, 1);
        let mut bytes = encoded(&handshake(1, 2)).await;
        bytes.extend_from_slice(b"first message");

        let (stream, _theirs) = peer_sent(&bytes).await;
        let initiated = initiate(stream, &ours).await;
        let (stream, _theirs) = peer_sent(&bytes).await;
        let responded = respond(stream, &ours).await;

        for handshaken in [initiated, responded] {
            let mut rest = [0; 13];
            let mut stream = handshaken.unwrap().into_stream();
            stream.read_exact(&mut rest).await.unwrap();
            assert_eq!(&rest, b"first message");
        }
    }
}
