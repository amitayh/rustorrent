use std::fs::File;
// Positional I/O (pwrite) lets us write without seeking a shared handle. Unix-only.
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use log::{error, warn};
use tokio::sync::mpsc::{self, Sender, UnboundedReceiver, UnboundedSender};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::client::TorrentContext;
use crate::event::Event;
use crate::message::BlockData;
use crate::storage::{Assembly, PieceAssembler};

/// Handle to the storage task, which owns the `PieceAssembler` and writes verified
/// pieces to disk.
///
/// Blocks are queued through an unbounded channel so the event loop never
/// waits on disk I/O. The queue is effectively bounded by the picker, which
/// only receives blocks it explicitly requested.
pub struct PieceWriter {
    tx: UnboundedSender<BlockData>,
    join_handle: JoinHandle<()>,
}

impl PieceWriter {
    pub fn spawn(
        context: Arc<TorrentContext>,
        file: Arc<File>,
        events: Sender<Event>,
        cancellation_token: CancellationToken,
    ) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let assembler = PieceAssembler::new(&context);
        let join_handle = tokio::spawn(run(assembler, file, rx, events, cancellation_token));
        Self { tx, join_handle }
    }

    /// Queue a block for assembly. Never blocks.
    pub fn write(&self, block_data: BlockData) {
        if self.tx.send(block_data).is_err() {
            warn!("storage task is gone, dropping block");
        }
    }

    pub async fn join(self) {
        drop(self.tx);
        if let Err(err) = self.join_handle.await {
            warn!("storage task failed: {:?}", err);
        }
    }
}

async fn run(
    mut assembler: PieceAssembler,
    file: Arc<File>,
    mut rx: UnboundedReceiver<BlockData>,
    events: Sender<Event>,
    cancellation_token: CancellationToken,
) {
    loop {
        let block_data = tokio::select! {
            _ = cancellation_token.cancelled() => break,
            block_data = rx.recv() => match block_data {
                Some(block_data) => block_data,
                None => break,
            },
        };

        let piece = block_data.piece;
        let event = match assembler.add(block_data) {
            Assembly::Incomplete => continue,
            Assembly::HashMismatch => {
                warn!("piece {} sha1 mismatch", piece);
                Event::PieceVerificationFailed(piece)
            }
            Assembly::Complete { offset, data } => {
                let file = Arc::clone(&file);
                let result =
                    tokio::task::spawn_blocking(move || file.write_all_at(&data, offset)).await;
                match result {
                    Ok(Ok(())) => Event::PieceCompleted(piece),
                    Ok(Err(err)) => {
                        error!("failed writing piece {}: {}", piece, err);
                        Event::StorageFailed(piece, err)
                    }
                    Err(err) => {
                        error!("write task for piece {} panicked: {:?}", piece, err);
                        Event::StorageFailed(piece, std::io::Error::other(err))
                    }
                }
            }
        };

        // Don't block shutdown if the event loop has stopped reading events.
        let sent = tokio::select! {
            _ = cancellation_token.cancelled() => false,
            result = events.send(event) => result.is_ok(),
        };
        if !sent {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::client::tests::create_context;

    const SOURCE: &str = "assets/alice_in_wonderland.txt";

    /// Create a zeroed file the size of the test torrent, removed on drop.
    struct TempFile(std::path::PathBuf);

    impl TempFile {
        fn new(name: &str, size: usize) -> (Self, Arc<File>) {
            let path =
                std::env::temp_dir().join(format!("rustorrent-{}-{}", name, std::process::id()));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            file.set_len(size as u64).unwrap();
            (Self(path), Arc::new(file))
        }

        fn contents(&self) -> Vec<u8> {
            std::fs::read(&self.0).unwrap()
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn block(piece: usize, offset: usize, data: &[u8]) -> BlockData {
        BlockData {
            piece,
            offset,
            data: data.to_vec(),
        }
    }

    async fn next_event(rx: &mut mpsc::Receiver<Event>) -> Event {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timed out waiting for event")
            .expect("events channel closed")
    }

    #[tokio::test]
    async fn writes_verified_piece_received_out_of_order() {
        let context = Arc::new(create_context());
        let info = &context.metainfo.info;
        let block_size = context.config.block_size.bytes() as usize;
        let source = std::fs::read(SOURCE).unwrap();
        let (temp, file) = TempFile::new("writer-ok", info.total_size());
        let (events_tx, mut events_rx) = mpsc::channel(8);
        let token = CancellationToken::new();
        let writer = PieceWriter::spawn(Arc::clone(&context), file, events_tx, token);

        let piece = 1;
        let start = info.piece_offset(piece);
        let piece_data = &source[start..start + info.piece_size(piece)];
        writer.write(block(piece, block_size, &piece_data[block_size..]));
        writer.write(block(piece, 0, &piece_data[..block_size]));

        assert!(matches!(
            next_event(&mut events_rx).await,
            Event::PieceCompleted(1)
        ));
        writer.join().await;

        let contents = temp.contents();
        assert_eq!(&contents[start..start + piece_data.len()], piece_data);
        assert!(contents[..start].iter().all(|&b| b == 0));
    }

    #[tokio::test]
    async fn reports_invalid_piece_without_writing() {
        let context = Arc::new(create_context());
        let info = &context.metainfo.info;
        let block_size = context.config.block_size.bytes() as usize;
        let (temp, file) = TempFile::new("writer-invalid", info.total_size());
        let (events_tx, mut events_rx) = mpsc::channel(8);
        let token = CancellationToken::new();
        let writer = PieceWriter::spawn(Arc::clone(&context), file, events_tx, token);

        let garbage = vec![0xab; block_size];
        writer.write(block(0, 0, &garbage));
        writer.write(block(0, block_size, &garbage));

        assert!(matches!(
            next_event(&mut events_rx).await,
            Event::PieceVerificationFailed(0)
        ));
        writer.join().await;

        assert!(temp.contents().iter().all(|&b| b == 0));
    }

    #[tokio::test]
    async fn join_returns_after_cancel_when_events_channel_is_full() {
        let context = Arc::new(create_context());
        let info = &context.metainfo.info;
        let block_size = context.config.block_size.bytes() as usize;
        let (_temp, file) = TempFile::new("writer-cancel", info.total_size());
        let (events_tx, _events_rx) = mpsc::channel(1);
        events_tx.try_send(Event::ShutdownRequested).unwrap(); // fill the channel
        let token = CancellationToken::new();
        let writer = PieceWriter::spawn(Arc::clone(&context), file, events_tx, token.clone());

        // An invalid piece makes the task try to send an event into the full channel
        let garbage = vec![0xab; block_size];
        writer.write(block(0, 0, &garbage));
        writer.write(block(0, block_size, &garbage));
        tokio::time::sleep(Duration::from_millis(50)).await;

        token.cancel();
        tokio::time::timeout(Duration::from_secs(5), writer.join())
            .await
            .expect("join should return after cancellation");
    }
}
