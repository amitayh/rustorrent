use std::fs::File;
// Positional I/O (pwrite) lets concurrent writes share one handle without a lock. Unix-only.
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use log::{error, warn};
use tokio::sync::Semaphore;
use tokio::sync::mpsc::Sender;
use tokio::task::spawn_blocking;
use tokio_util::task::TaskTracker;

use crate::client::TorrentContext;
use crate::event::Event;
use crate::message::BlockData;
use crate::storage::{AssembledPiece, PieceAssembler};

/// Assembles downloaded blocks into pieces, and writes verified pieces to disk.
///
/// Each finished piece is hashed and written on its own blocking task, so the
/// event loop only copies blocks into place. Pieces may complete in any order.
///
/// Only a few pieces are processed at once, so a slow disk cannot use up the
/// blocking threads that uploads also need. The rest wait in memory, without a
/// limit: the picker keeps requesting blocks no matter how far behind we are.
pub struct PieceWriter {
    assembler: PieceAssembler,
    file: Arc<File>,
    events: Sender<Event>,
    /// One task per piece being hashed and written
    tasks: TaskTracker,
    /// Limits how many pieces are hashed and written at once
    permits: Arc<Semaphore>,
}

impl PieceWriter {
    pub fn new(context: Arc<TorrentContext>, file: Arc<File>, events: Sender<Event>) -> Self {
        let max_concurrent = context.config.max_concurrent_piece_writes;
        Self {
            assembler: PieceAssembler::new(context),
            file,
            events,
            tasks: TaskTracker::new(),
            permits: Arc::new(Semaphore::new(max_concurrent)),
        }
    }

    /// Add a block to its piece. Never waits for hashing or disk I/O.
    pub fn write(&mut self, block_data: BlockData) {
        let Some(piece) = self.assembler.add(block_data) else {
            return;
        };
        let file = Arc::clone(&self.file);
        let events = self.events.clone();
        let permits = Arc::clone(&self.permits);
        self.tasks.spawn(async move {
            let permit = permits.acquire_owned().await.expect("never closed");
            let index = piece.index;
            let event = spawn_blocking(move || verify_and_write(piece, &file))
                .await
                .unwrap_or_else(|err| {
                    error!("write task for piece {} panicked: {:?}", index, err);
                    Event::StorageFailed(index, std::io::Error::other(err))
                });
            drop(permit);
            // Fails only once the event loop has stopped
            let _ = events.send(event).await;
        });
    }

    /// Wait for every finished piece to be hashed and written.
    ///
    /// The events receiver must be dropped or still read from: a task waits for
    /// room in the channel to report its piece.
    pub async fn join(self) {
        self.tasks.close();
        self.tasks.wait().await;
    }
}

fn verify_and_write(piece: AssembledPiece, file: &File) -> Event {
    if !piece.verify() {
        warn!("piece {} sha1 mismatch", piece.index);
        return Event::PieceVerificationFailed(piece.index);
    }
    match file.write_all_at(&piece.data, piece.offset) {
        Ok(()) => Event::PieceCompleted(piece.index),
        Err(err) => {
            error!("failed writing piece {}: {}", piece.index, err);
            Event::StorageFailed(piece.index, err)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::mpsc;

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
        let mut writer = PieceWriter::new(Arc::clone(&context), file, events_tx);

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
        let mut writer = PieceWriter::new(Arc::clone(&context), file, events_tx);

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
    async fn writes_pieces_finished_back_to_back() {
        let context = Arc::new(create_context());
        let info = &context.metainfo.info;
        let block_size = context.config.block_size.bytes() as usize;
        let source = std::fs::read(SOURCE).unwrap();
        let (temp, file) = TempFile::new("writer-many", info.total_size());
        let (events_tx, mut events_rx) = mpsc::channel(8);
        let mut writer = PieceWriter::new(Arc::clone(&context), file, events_tx);

        for piece in 0..info.total_pieces() {
            let start = info.piece_offset(piece);
            let piece_data = &source[start..start + info.piece_size(piece)];
            for (i, data) in piece_data.chunks(block_size).enumerate() {
                writer.write(block(piece, i * block_size, data));
            }
        }

        let mut completed = Vec::new();
        for _ in 0..info.total_pieces() {
            match next_event(&mut events_rx).await {
                Event::PieceCompleted(piece) => completed.push(piece),
                event => panic!("unexpected event: {:?}", event),
            }
        }
        writer.join().await;

        completed.sort();
        assert_eq!(completed, Vec::from_iter(0..info.total_pieces()));
        assert!(temp.contents() == source, "file should match the source");
    }

    #[tokio::test]
    async fn finished_piece_waits_for_a_permit() {
        let mut context = create_context();
        context.config.max_concurrent_piece_writes = 0;
        let context = Arc::new(context);
        let info = &context.metainfo.info;
        let block_size = context.config.block_size.bytes() as usize;
        let source = std::fs::read(SOURCE).unwrap();
        let (temp, file) = TempFile::new("writer-permit", info.total_size());
        let (events_tx, mut events_rx) = mpsc::channel(8);
        let mut writer = PieceWriter::new(Arc::clone(&context), file, events_tx);

        let piece_data = &source[..info.piece_size(0)];
        writer.write(block(0, 0, &piece_data[..block_size]));
        writer.write(block(0, block_size, &piece_data[block_size..]));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(events_rx.try_recv().is_err());
        assert!(temp.contents().iter().all(|&b| b == 0));

        writer.permits.add_permits(1);
        assert!(matches!(
            next_event(&mut events_rx).await,
            Event::PieceCompleted(0)
        ));
        assert_eq!(writer.permits.available_permits(), 1);
    }

    #[tokio::test]
    async fn reports_write_failure() {
        let context = Arc::new(create_context());
        let info = &context.metainfo.info;
        let block_size = context.config.block_size.bytes() as usize;
        let source = std::fs::read(SOURCE).unwrap();
        // Writing fails, because the file is only open for reading
        let file = Arc::new(File::open(SOURCE).unwrap());
        let (events_tx, mut events_rx) = mpsc::channel(8);
        let mut writer = PieceWriter::new(Arc::clone(&context), file, events_tx);

        let piece_data = &source[..info.piece_size(0)];
        writer.write(block(0, 0, &piece_data[..block_size]));
        writer.write(block(0, block_size, &piece_data[block_size..]));

        assert!(matches!(
            next_event(&mut events_rx).await,
            Event::StorageFailed(0, _)
        ));
    }

    #[tokio::test]
    async fn join_returns_when_events_receiver_is_dropped() {
        let context = Arc::new(create_context());
        let info = &context.metainfo.info;
        let block_size = context.config.block_size.bytes() as usize;
        let source = std::fs::read(SOURCE).unwrap();
        let (temp, file) = TempFile::new("writer-shutdown", info.total_size());
        let (events_tx, events_rx) = mpsc::channel(1);
        events_tx.try_send(Event::ShutdownRequested).unwrap(); // fill the channel
        let mut writer = PieceWriter::new(Arc::clone(&context), file, events_tx);

        let piece_data = &source[..info.piece_size(0)];
        writer.write(block(0, 0, &piece_data[..block_size]));
        writer.write(block(0, block_size, &piece_data[block_size..]));

        // Once the piece is on disk, all the task has left is to send its event
        tokio::time::timeout(Duration::from_secs(5), async {
            while !temp.contents().starts_with(piece_data) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("piece should be written");
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(writer.tasks.len(), 1, "task should wait for room");

        drop(events_rx);
        tokio::time::timeout(Duration::from_secs(5), writer.join())
            .await
            .expect("join should return once the receiver is dropped");
    }
}
