use std::path::PathBuf;

use anyhow::{Error, Result, anyhow};

use crate::metainfo::FileLayout;
use crate::{bencoding::Value, core::Sha1};

const SHA1_LEN: usize = 20;

/// One file of the torrent: its path relative to the download folder, and its size.
#[derive(Debug, PartialEq, Clone)]
pub struct TorrentFile {
    pub path: PathBuf,
    pub size: usize,
}

#[derive(Debug, PartialEq, Clone)]
pub struct Info {
    pub info_hash: Sha1,
    /// The size of every piece but the last, which may be smaller
    pub piece_length: usize,
    pub piece_hashes: Vec<Sha1>,
    pub file_layout: FileLayout,
}

impl Info {
    pub fn total_pieces(&self) -> usize {
        self.piece_hashes.len()
    }

    pub fn piece_size(&self, piece: usize) -> usize {
        let piece_start = self.piece_offset(piece);
        let piece_end = (piece_start + self.piece_length).min(self.total_size());
        piece_end - piece_start
    }

    pub fn piece_offset(&self, piece: usize) -> usize {
        self.piece_length * piece
    }

    /// The torrent's name: the file name, or the directory name for many files.
    pub fn name(&self) -> &str {
        match &self.file_layout {
            FileLayout::SingleFile { name, .. } => name,
            FileLayout::MultiFile { directory_name, .. } => directory_name,
        }
    }

    /// The torrent's files in torrent order, with paths relative to the download folder.
    pub fn files(&self) -> Vec<TorrentFile> {
        match &self.file_layout {
            FileLayout::SingleFile { name, size, .. } => vec![TorrentFile {
                path: PathBuf::from(name),
                size: *size,
            }],
            FileLayout::MultiFile {
                directory_name,
                files,
            } => files
                .iter()
                .map(|file| TorrentFile {
                    path: PathBuf::from(directory_name).join(&file.path),
                    size: file.size,
                })
                .collect(),
        }
    }

    pub fn total_size(&self) -> usize {
        match &self.file_layout {
            FileLayout::SingleFile { size, .. } => *size,
            FileLayout::MultiFile { files, .. } => files.iter().map(|file| file.size).sum(),
        }
    }
}

impl TryFrom<Value> for Info {
    type Error = Error;

    fn try_from(mut value: Value) -> Result<Self> {
        let info_hash = Sha1::from(&value);
        let piece_length = value.remove_entry("piece length")?.try_into()?;
        let pieces: Vec<_> = value.remove_entry("pieces")?.try_into()?;
        let piece_hashes = build_piece_hashes(&pieces)?;
        let file_layout = value.try_into()?;
        Ok(Info {
            info_hash,
            piece_length,
            piece_hashes,
            file_layout,
        })
    }
}

fn build_piece_hashes(pieces: &[u8]) -> Result<Vec<Sha1>> {
    if pieces.len() % SHA1_LEN != 0 {
        return Err(anyhow!(
            "invalid length {}. must be a multiple of SHA1_LEN",
            pieces.len()
        ));
    }
    let mut all = Vec::with_capacity(pieces.len() / SHA1_LEN);
    for i in (0..pieces.len()).step_by(SHA1_LEN) {
        let mut bytes = [0; SHA1_LEN];
        bytes.copy_from_slice(&pieces[i..(i + SHA1_LEN)]);
        all.push(Sha1(bytes));
    }
    Ok(all)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::FileEntry;

    #[test]
    fn files_of_single_file_torrent() {
        let info = crate::client::tests::test_metainfo().info;
        assert_eq!(
            info.files(),
            vec![TorrentFile {
                path: "alice_in_wonderland.txt".into(),
                size: 170597
            }]
        );
    }

    #[test]
    fn files_of_multi_file_torrent() {
        let entry = |path: &str, size| FileEntry {
            path: path.into(),
            size,
            md5sum: None,
        };
        let info = Info {
            info_hash: Sha1([0; 20]),
            piece_length: 16,
            piece_hashes: Vec::new(),
            file_layout: FileLayout::MultiFile {
                directory_name: "root".into(),
                files: vec![entry("dir/file1", 12), entry("dir/file2", 34)],
            },
        };
        assert_eq!(
            info.files(),
            vec![
                TorrentFile {
                    path: "root/dir/file1".into(),
                    size: 12
                },
                TorrentFile {
                    path: "root/dir/file2".into(),
                    size: 34
                },
            ]
        );
    }
}
