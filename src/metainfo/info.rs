use std::borrow::Cow;

use anyhow::{Error, Result, anyhow, ensure};

use crate::metainfo::{FileEntry, parse_files};
use crate::{bencoding::Value, core::Sha1};

const SHA1_LEN: usize = 20;

#[derive(Debug, PartialEq, Clone)]
pub struct Info {
    pub info_hash: Sha1,
    /// The size of every piece but the last, which may be smaller
    pub piece_length: usize,
    pub piece_hashes: Vec<Sha1>,
    /// In torrent order. Parsing checked that there is at least one.
    pub files: Vec<FileEntry>,
    pub visibility: Visibility,
}

/// Where we may look for peers, and tell others about us (BEP 27).
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Visibility {
    /// Anywhere
    Public,
    /// Only at the torrent's own trackers, and at one of them at a time
    Private,
}

impl Info {
    pub fn total_pieces(&self) -> usize {
        self.piece_hashes.len()
    }

    /// The torrent's name: the file name, or the directory name for many files. It is the
    /// first component of every path, and empty if there are no files.
    pub fn name(&self) -> Cow<'_, str> {
        self.files
            .first()
            .and_then(|file| file.path.iter().next())
            .map(|name| name.to_string_lossy())
            .unwrap_or_default()
    }

    /// The size of all the files together. Parsing checked that this can't overflow.
    pub fn total_size(&self) -> usize {
        self.files.iter().map(|file| file.size).sum()
    }
}

impl TryFrom<Value> for Info {
    type Error = Error;

    fn try_from(mut value: Value) -> Result<Self> {
        let info_hash = Sha1::from(&value);
        let piece_length = value.remove_entry("piece length")?.try_into()?;
        let pieces: Vec<_> = value.remove_entry("pieces")?.try_into()?;
        let piece_hashes = build_piece_hashes(&pieces)?;
        let visibility = match value.try_remove_entry("private")? {
            Some(Value::Integer(1)) => Visibility::Private,
            Some(_) | None => Visibility::Public,
        };
        let files = parse_files(value)?;
        files
            .iter()
            .try_fold(0usize, |sum, file| sum.checked_add(file.size))
            .ok_or_else(|| anyhow!("the total size of the files is too large"))?;
        Ok(Info {
            info_hash,
            piece_length,
            piece_hashes,
            files,
            visibility,
        })
    }
}

fn build_piece_hashes(pieces: &[u8]) -> Result<Vec<Sha1>> {
    let (hashes, rest) = pieces.as_chunks::<SHA1_LEN>();
    ensure!(
        rest.is_empty(),
        "invalid length {}. must be a multiple of SHA1_LEN",
        pieces.len()
    );
    Ok(hashes.iter().copied().map(Sha1).collect())
}

#[cfg(test)]
mod tests {
    use sha1::Digest;

    use super::*;
    use crate::fixtures::test_metainfo;

    fn dictionary() -> Value {
        Value::dictionary()
            .with_entry("length", Value::Integer(1))
            .with_entry("name", Value::string("a"))
            .with_entry("piece length", Value::Integer(1))
            .with_entry("pieces", Value::string(""))
    }

    #[test]
    fn only_the_integer_1_makes_a_torrent_private() {
        let visibility = |dictionary| Info::try_from(dictionary).unwrap().visibility;
        let with = |private| dictionary().with_entry("private", private);

        assert_eq!(visibility(with(Value::Integer(1))), Visibility::Private);
        assert_eq!(visibility(dictionary()), Visibility::Public);
        for strange in [
            Value::Integer(0),
            Value::Integer(2),
            Value::Integer(-1),
            Value::string("1"),
            Value::list().with_value(Value::Integer(1)),
        ] {
            let private = with(strange.clone());
            assert_eq!(visibility(private), Visibility::Public, "{strange:?}");
        }
    }

    #[test]
    fn the_info_hash_covers_the_private_key() {
        let private = dictionary().with_entry("private", Value::Integer(1));

        let info = Info::try_from(private).unwrap();

        let encoded = b"d6:lengthi1e4:name1:a12:piece lengthi1e6:pieces0:7:privatei1ee";
        assert_eq!(info.info_hash, Sha1(sha1::Sha1::digest(encoded).into()));
    }

    #[test]
    fn a_list_of_piece_hashes_with_a_part_of_one_is_refused() {
        let bytes: Vec<u8> = (0..40).collect();
        let parse = |length| {
            let pieces = Value::String(bytes[..length].to_vec());
            Info::try_from(dictionary().with_entry("pieces", pieces))
        };
        let hashes = |length| parse(length).unwrap().piece_hashes;

        assert_eq!(hashes(0), []);
        assert_eq!(hashes(20).len(), 1);
        let first = Sha1(std::array::from_fn(|i| bytes[i]));
        let second = Sha1(std::array::from_fn(|i| bytes[20 + i]));
        assert_eq!(hashes(40), [first, second]);
        for length in [19, 21, 39] {
            let error = parse(length).expect_err("accepted a part of a hash");
            let error = format!("{error:#}");
            assert!(
                error.contains(&format!("invalid length {length}")),
                "{error}"
            );
        }
    }

    #[test]
    fn without_files_the_name_is_empty() {
        let info = Info {
            files: Vec::new(),
            ..test_metainfo().info
        };
        assert_eq!(info.name(), "");
    }
}
