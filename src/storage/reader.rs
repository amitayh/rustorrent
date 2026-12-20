use std::fs::File;
// Positional I/O (pread) lets concurrent reads share one handle without a lock. Unix-only.
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use tokio::sync::mpsc::Sender;

use crate::message::{Block, BlockData, Message};

/// Reads blocks from the shared download file to upload them to peers.
pub struct FileReader {
    file: Arc<File>,
    piece_size: usize,
}

impl FileReader {
    pub fn new(file: Arc<File>, piece_size: usize) -> Self {
        Self { file, piece_size }
    }

    pub async fn read(&self, block: Block, tx: Sender<Message>) -> anyhow::Result<()> {
        let global_offset = ((block.piece * self.piece_size) + block.offset) as u64;
        let file = Arc::clone(&self.file);
        let data = tokio::task::spawn_blocking(move || {
            let mut data = vec![0; block.length];
            file.read_exact_at(&mut data, global_offset).map(|_| data)
        })
        .await??;
        let message = Message::Piece(BlockData {
            piece: block.piece,
            offset: block.offset,
            data,
        });
        tx.send(message).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use tokio::sync::mpsc;

    use super::*;

    #[tokio::test]
    async fn reads_block_at_piece_offset() {
        let path = std::env::temp_dir().join(format!("rustorrent-reader-{}", std::process::id()));
        let contents: Vec<u8> = (0..64u8).collect();
        std::fs::File::create(&path)
            .unwrap()
            .write_all(&contents)
            .unwrap();
        let file = Arc::new(File::open(&path).unwrap());
        let reader = FileReader::new(file, 16);
        let (tx, mut rx) = mpsc::channel(1);

        let result = reader.read(Block::new(2, 4, 8), tx).await;
        let _ = std::fs::remove_file(&path);

        result.unwrap();
        assert_eq!(
            rx.recv().await,
            Some(Message::Piece(BlockData {
                piece: 2,
                offset: 4,
                data: contents[36..44].to_vec(),
            }))
        );
    }
}
