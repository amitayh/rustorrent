use std::sync::Arc;

use crate::message::{BlockData, WireRange};
use crate::storage::TorrentFiles;

/// Reads blocks from the torrent's storage to upload them to peers.
#[derive(Clone)]
pub struct FileReader {
    storage: Arc<TorrentFiles>,
    piece_size: usize,
}

impl FileReader {
    pub fn new(storage: Arc<TorrentFiles>, piece_size: usize) -> Self {
        Self {
            storage,
            piece_size,
        }
    }

    pub async fn read(&self, block: WireRange) -> anyhow::Result<BlockData> {
        let global_offset = ((block.piece * self.piece_size) + block.offset) as u64;
        let storage = Arc::clone(&self.storage);
        let data = tokio::task::spawn_blocking(move || {
            let mut data = vec![0; block.length];
            storage.read_at(&mut data, global_offset).map(|_| data)
        })
        .await??;
        Ok(BlockData {
            piece: block.piece,
            offset: block.offset,
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::TempDir;
    use crate::core::Sha1;
    use crate::metainfo::{FileEntry, FileLayout, Info};

    #[tokio::test]
    async fn reads_block_at_piece_offset() {
        let dir = TempDir::new("reader");
        let contents: Vec<u8> = (0..64u8).collect();
        std::fs::create_dir_all(dir.path().join("t")).unwrap();
        std::fs::write(dir.path().join("t/a"), &contents).unwrap();
        let info = Info {
            info_hash: Sha1([0; 20]),
            piece_length: 16,
            piece_hashes: Vec::new(),
            file_layout: FileLayout::MultiFile {
                directory_name: "t".into(),
                files: vec![FileEntry {
                    path: "a".into(),
                    size: 64,
                    md5sum: None,
                }],
            },
        };
        let storage = Arc::new(TorrentFiles::open(&info, dir.path()).unwrap());
        let reader = FileReader::new(storage, 16);

        let result = reader.read(WireRange::new(2, 4, 8)).await;

        assert_eq!(
            result.unwrap(),
            BlockData {
                piece: 2,
                offset: 4,
                data: contents[36..44].to_vec(),
            }
        );
    }
}
