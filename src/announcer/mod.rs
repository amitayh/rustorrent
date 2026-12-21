mod request;
mod response;

use std::io::Error;
use std::sync::Arc;

use anyhow::{Result, anyhow};
use log::error;
use log::info;
use tokio::sync::mpsc;
use tokio::sync::watch;
use tokio_stream::StreamExt;
use tokio_util::io::StreamReader;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::announcer::request::{AnnounceRequest, Mode};
use crate::announcer::response::AnnounceResponse;
use crate::bencoding::Value;
use crate::client::TorrentContext;
use crate::core::AsyncDecoder;
use crate::event::Event;

/// Handle to the task that announces to the torrent's tracker: "started"
/// first, then on the interval the tracker asks for, and "stopped" on shutdown.
/// Each announce reports our progress and brings back peers to connect to.
pub struct Announcer {
    tx: watch::Sender<DownloadProgress>,
    join_handle: tokio::task::JoinHandle<anyhow::Result<()>>,
}

impl Announcer {
    pub fn spawn(
        context: Arc<TorrentContext>,
        events_tx: mpsc::Sender<Event>,
        cancellation_token: CancellationToken,
    ) -> Self {
        let (tx, mut rx) =
            watch::channel(DownloadProgress::new(context.metainfo.info.total_size()));
        let join_handle = tokio::spawn(async move {
            let mut event = Some(request::Event::Started);
            let mut tracker_id = None;

            loop {
                let request =
                    create_request(&context, &rx.borrow_and_update(), event, tracker_id.clone());

                info!("refreshing list of peers...");
                let mut response = send_request(request).await?;
                info!("got {} peers from tracker", response.peers.len());
                for peer in response.peers {
                    let event = Event::ConnectionRequested(peer.address);
                    if events_tx.send(event).await.is_err() {
                        // The client is shutting down: still announce "stopped" below
                        break;
                    }
                }

                event = None;
                if let Some(new_id) = response.tracker_id.take() {
                    tracker_id = Some(new_id);
                }

                tokio::select! {
                    _ = tokio::time::sleep(response.interval) => (),
                    _ = cancellation_token.cancelled() => {
                        info!("announcer shutting down...");
                        // Send "stopped" event before shutting down
                        let request = create_request(
                            &context,
                            &rx.borrow_and_update(),
                            Some(request::Event::Stopped),
                            tracker_id.clone(),
                        );
                        if let Err(err) = send_request(request).await {
                            error!("error when shutting down announcer: {}", err);
                        }
                        break;
                    }
                }
            }
            Ok(())
        });
        Self { tx, join_handle }
    }

    pub fn update_progress(&self, downloaded: usize, uploaded: usize) {
        self.tx.send_modify(|progress| {
            progress.downloaded = downloaded;
            progress.uploaded = uploaded;
        });
    }

    pub async fn join(self) -> anyhow::Result<()> {
        self.join_handle.await??;
        Ok(())
    }
}

#[derive(Clone)]
struct DownloadProgress {
    total: usize,
    uploaded: usize,
    downloaded: usize,
}

impl DownloadProgress {
    fn new(total: usize) -> Self {
        Self {
            total,
            downloaded: 0,
            uploaded: 0,
        }
    }

    fn left(&self) -> usize {
        self.total - self.downloaded
    }
}

fn create_request(
    context: &TorrentContext,
    progress: &DownloadProgress,
    event: Option<request::Event>,
    tracker_id: Option<String>,
) -> AnnounceRequest {
    AnnounceRequest {
        announce: context.metainfo.announce.clone(),
        info_hash: context.metainfo.info.info_hash.clone(),
        peer_id: context.config.client_id.clone(),
        port: context.config.port,
        uploaded: progress.uploaded,
        downloaded: progress.downloaded,
        left: progress.left(),
        mode: Mode::Compact,
        event,
        tracker_id,
    }
}

async fn send_request(request: AnnounceRequest) -> Result<AnnounceResponse> {
    let url = Url::from(request);
    info!("sending request to tracker {}", &url);
    let response = reqwest::get(url).await?;
    if !response.status().is_success() {
        return Err(anyhow!("server returned status {}", response.status()));
    }
    let stream = response
        .bytes_stream()
        .map(|bytes| bytes.map_err(Error::other));
    let mut reader = StreamReader::new(stream);
    let value = Value::decode(&mut reader).await?;
    let result = AnnounceResponse::try_from(value)?;
    Ok(result)
}

/*
#[cfg(test)]
mod tests {
    use crate::{
        crypto::Sha1,
        peer::PeerId,
        metainfo::{FileLayout, Info},
    };

    use super::*;

    use size::Size;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path, query_param},
    };

    const PEER_ID: [u8; 20] = [0x2d; 20];
    const PORT: u16 = 6881;
    const CONFIG: Config = Config {
        client_id: PeerId(PEER_ID),
        port: PORT,
    };

    #[tokio::test]
    async fn http_api() {
        let mock_tracker = MockServer::start().await;

        Mock::given(method("GET"))
            .and(path("/announce"))
            //.and(query_param("peer_id", "%C4%7D%18pg%C6%CF%952E%F1%28%B5%FD%E6*%3B%8F%A3%B0"))
            .and(query_param("peer_id", "--------------------"))
            .and(query_param("port", "6881"))
            .and(query_param("left", "1234"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                "d8:completei12e10:incompletei34e8:intervali1800e5:peersld2:ip11:12.34.56.78\
                        7:peer id20:-TR3000-47qm0ov7eav44:porti51413eeee",
                "application/octet-stream",
            ))
            .mount(&mock_tracker)
            .await;

        let announce_url = format!("{}/announce", mock_tracker.uri());
        let info_hash = hex::decode("c47d187067c6cf953245f128b5fde62a3b8fa3b0").unwrap();
        let info_hash = Sha1(info_hash.try_into().unwrap());
        let metainfo = Metainfo {
            announce: Url::parse(&announce_url).unwrap(),
            info: Info {
                info_hash,
                piece_length: Size::from_bytes(1234),
                pieces: Vec::new(),
                file_layout: FileLayout::SingleFile {
                    name: "foo".to_string(),
                    length: Size::from_bytes(1234),
                    md5sum: None,
                },
            },
        };

        let result = request(&metainfo, &CONFIG, None)
            .await
            .expect("failed to contact tracker");

        assert_eq!(result.peers.len(), 1);
    }
}
*/

#[cfg(test)]
mod lifecycle_tests {
    use std::time::Duration;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::client::Config;
    use crate::client::tests::test_metainfo_with_announce_url;
    use crate::core::Encoder;

    #[tokio::test]
    async fn stopped_is_announced_even_when_the_event_loop_is_gone() {
        let server = MockServer::start().await;
        let peer = Value::dictionary()
            .with_entry("ip", Value::string("127.0.0.1"))
            .with_entry("port", Value::Integer(6881));
        let response = Value::dictionary()
            .with_entry("complete", Value::Integer(1))
            .with_entry("incomplete", Value::Integer(1))
            .with_entry("interval", Value::Integer(600))
            .with_entry("peers", Value::List(vec![peer]));
        let mut body = Vec::new();
        response.encode(&mut body).unwrap();
        Mock::given(method("GET"))
            .and(path("/announce"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_bytes(body)
                    .set_delay(Duration::from_millis(200)),
            )
            .mount(&server)
            .await;
        let announce = Url::parse(&format!("{}/announce", server.uri())).unwrap();
        let context = TorrentContext {
            metainfo: test_metainfo_with_announce_url(announce),
            config: Config::new("/tmp".into()),
        };
        let (events_tx, events_rx) = mpsc::channel(1);
        let token = CancellationToken::new();
        let announcer = Announcer::spawn(Arc::new(context), events_tx, token.clone());

        // Ctrl-C while the first announce is in flight: the client stops
        // reading events before the tracker answers
        drop(events_rx);
        token.cancel();
        announcer.join().await.expect("announcer failed");

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.iter().any(|request| request
                .url
                .query()
                .unwrap_or("")
                .contains("event=stopped")),
            "no stopped announce in {:?}",
            requests
                .iter()
                .map(|request| request.url.to_string())
                .collect::<Vec<_>>()
        );
    }
}
