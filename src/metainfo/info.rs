use anyhow::{Error, Result, anyhow};

use crate::metainfo::FileLayout;
use crate::{bencoding::Value, core::Sha1};

const SHA1_LEN: usize = 20;

#[derive(Debug, PartialEq, Clone)]
pub struct Info {
    pub info_hash: Sha1,
    pub piece_size: usize,
    pub pieces: Vec<Sha1>,
    pub file_layout: FileLayout,
}

impl Info {
    pub fn total_pieces(&self) -> usize {
        self.pieces.len()
    }

    pub fn piece_size(&self, piece: usize) -> usize {
        let piece_start = self.piece_offset(piece);
        let piece_end = (piece_start + self.piece_size).min(self.total_size());
        piece_end - piece_start
    }

    pub fn piece_offset(&self, piece: usize) -> usize {
        self.piece_size * piece
    }

    /// The torrent's name: the file name, or the directory name for many files.
    pub fn name(&self) -> &str {
        match &self.file_layout {
            FileLayout::SingleFile { name, .. } => name,
            FileLayout::MultiFile { directory_name, .. } => directory_name,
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
        let pieces = build_pieces(&pieces)?;
        let file_layout = value.try_into()?;
        Ok(Info {
            info_hash,
            piece_size: piece_length,
            pieces,
            file_layout,
        })
    }
}

fn build_pieces(pieces: &[u8]) -> Result<Vec<Sha1>> {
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
