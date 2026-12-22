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
                let response = send_request(request).await?;
                info!("got {} peers from tracker", response.peers.len());
                for peer in response.peers {
                    let event = Event::ConnectionRequested(peer.address);
                    if events_tx.send(event).await.is_err() {
                        // The client is shutting down: still announce "stopped" below
                        break;
                    }
                }

                event = None;
                tracker_id = response.tracker_id.or(tracker_id);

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
