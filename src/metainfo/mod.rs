use anyhow::{Error, Result};
use log::warn;
use url::Url;

mod file_entry;
mod info;
mod trackers;

pub use file_entry::*;
pub use info::*;

use crate::bencoding::Value;
use crate::core::AsyncDecoder;

/// A parsed `.torrent` file (BEP 3 calls it the metainfo file).
#[derive(Debug, Clone, PartialEq)]
pub struct Metainfo {
    /// In tiers (BEP 12): the trackers of one stand in for each other. A torrent
    /// without any has only the DHT to find peers.
    pub trackers: Vec<Vec<Url>>,
    pub info: Info,
}

impl TryFrom<Value> for Metainfo {
    type Error = Error;

    fn try_from(mut value: Value) -> Result<Self> {
        let trackers = trackers::parse(&mut value)?;
        if trackers.is_empty() {
            warn!("the torrent has no tracker that we can use");
        }
        let info = value.remove_entry("info")?.try_into()?;
        Ok(Metainfo { trackers, info })
    }
}

impl Metainfo {
    /// Reads and parses a `.torrent` file.
    pub async fn from_file(path: impl AsRef<std::path::Path>) -> Result<Self> {
        let mut file = tokio::fs::File::open(path).await?;
        let value = Value::decode(&mut file).await?;
        Metainfo::try_from(value)
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Write, os::unix::ffi::OsStrExt, path::Path};

    use anyhow::Result;
    use sha1::Digest;
    use size::KiB;
    use tokio::io::AsyncReadExt;

    use crate::{
        bencoding::Value,
        core::{Encoder, Md5, Sha1},
        fixtures::TempDir,
    };

    use super::*;

    #[test]
    fn valid_torrent_metainfo() {
        let piece1 = [1; 20];
        let piece2 = [2; 20];
        let mut pieces = Vec::with_capacity(40);
        pieces.extend_from_slice(&piece1);
        pieces.extend_from_slice(&piece2);

        let value = Value::dictionary()
            .with_entry(
                "announce",
                Value::string("udp://tracker.opentrackr.org:1337/announce"),
            )
            .with_entry(
                "info",
                Value::dictionary()
                    .with_entry("piece length", Value::Integer(1234))
                    .with_entry("pieces", Value::String(pieces))
                    .with_entry("name", Value::string("image.iso"))
                    .with_entry("length", Value::Integer(5678))
                    .with_entry("md5sum", Value::string("5d41402abc4b2a76b9719d911017c592")),
            );

        let metainfo = Metainfo::try_from(value).expect("invalid metainfo");

        assert_eq!(
            metainfo.trackers,
            [["udp://tracker.opentrackr.org:1337/announce"
                .parse()
                .unwrap()]]
        );
        assert_eq!(metainfo.info.piece_length, 1234);
        assert_eq!(metainfo.info.piece_hashes, vec![Sha1(piece1), Sha1(piece2)]);
        assert_eq!(metainfo.info.name(), "image.iso");
        assert_eq!(
            metainfo.info.files,
            vec![FileEntry {
                path: "image.iso".into(),
                size: 5678,
                md5sum: Some(Md5::from_hex("5d41402abc4b2a76b9719d911017c592").unwrap()),
            }]
        );
    }

    #[test]
    fn multi_file_torrent_metainfo() {
        let value = Value::dictionary()
            .with_entry(
                "announce",
                Value::string("udp://tracker.opentrackr.org:1337/announce"),
            )
            .with_entry(
                "info",
                Value::dictionary()
                    .with_entry("piece length", Value::Integer(46))
                    .with_entry("pieces", Value::string(""))
                    .with_entry("name", Value::string("root"))
                    .with_entry(
                        "files",
                        Value::list()
                            .with_value(
                                Value::dictionary()
                                    .with_entry("length", Value::Integer(12))
                                    .with_entry(
                                        "path",
                                        Value::list()
                                            .with_value(Value::string("dir"))
                                            .with_value(Value::string("file1")),
                                    )
                                    .with_entry(
                                        "md5sum",
                                        Value::string("b4c7f37a5f303a1a3a4c7206f46504db"),
                                    ),
                            )
                            .with_value(
                                Value::dictionary()
                                    .with_entry("length", Value::Integer(34))
                                    .with_entry(
                                        "path",
                                        Value::list()
                                            .with_value(Value::string("dir"))
                                            .with_value(Value::string("file2")),
                                    )
                                    .with_entry(
                                        "md5sum",
                                        Value::string("f25a2fc72690b780b2a14e140ef6a9e0"),
                                    ),
                            ),
                    ),
            );

        let metainfo = Metainfo::try_from(value).expect("invalid metainfo");

        assert_eq!(metainfo.info.name(), "root");
        assert_eq!(
            metainfo.info.files,
            vec![
                FileEntry {
                    path: "root/dir/file1".into(),
                    size: 12,
                    md5sum: Some(Md5::from_hex("b4c7f37a5f303a1a3a4c7206f46504db").unwrap()),
                },
                FileEntry {
                    path: "root/dir/file2".into(),
                    size: 34,
                    md5sum: Some(Md5::from_hex("f25a2fc72690b780b2a14e140ef6a9e0").unwrap()),
                },
            ]
        );
    }

    #[tokio::test]
    async fn sizes_that_overflow_are_refused() {
        let folder = TempDir::new("metainfo");
        let path = folder.path().join("large.torrent");
        let read = async |sizes: &[i64]| {
            let mut files = Value::list();
            for (index, size) in sizes.iter().enumerate() {
                let name = Value::string(&index.to_string());
                let file = Value::dictionary()
                    .with_entry("length", Value::Integer(*size))
                    .with_entry("path", Value::list().with_value(name));
                files = files.with_value(file);
            }
            let info = Value::dictionary()
                .with_entry("piece length", Value::Integer(1))
                .with_entry("pieces", Value::string(""))
                .with_entry("name", Value::string("root"))
                .with_entry("files", files);
            let torrent = Value::dictionary()
                .with_entry("announce", Value::string("http://127.0.0.1:1/announce"))
                .with_entry("info", info);
            let mut bytes = Vec::new();
            torrent.encode(&mut bytes).unwrap();
            std::fs::write(&path, bytes).unwrap();
            Metainfo::from_file(&path).await
        };

        let largest = read(&[i64::MAX, i64::MAX, 1]).await.unwrap();
        assert_eq!(largest.info.total_size(), usize::MAX);
        let err = read(&[i64::MAX, i64::MAX, 2]).await.unwrap_err();
        assert!(err.to_string().contains("total size"), "{err}");
    }

    #[tokio::test]
    async fn load_torrent_info_from_file() {
        let info = load("assets/alice_in_wonderland.txt").await.unwrap();

        assert_eq!(
            info,
            Info {
                info_hash: Sha1::from_hex("612e6bd378170e5e94936647f22ead901a84c730").unwrap(),
                piece_length: 1024 * 32,
                piece_hashes: vec![
                    Sha1::from_hex("35d2d43083c603e8afdf9762a6bb29ad6e12d216").unwrap(),
                    Sha1::from_hex("e0abb4bae6a0bd01fa554138a83450371d552917").unwrap(),
                    Sha1::from_hex("6bf99993625de463dd7c2c584c7c590767762058").unwrap(),
                    Sha1::from_hex("0656e1ab2f59bf11f0c11fcbd3c0cab87326ab53").unwrap(),
                    Sha1::from_hex("5be107ddea900b7710f619beafe81a14164d3dee").unwrap(),
                    Sha1::from_hex("08a840f1713e297bf07c077fd76e5476ed9b9edd").unwrap()
                ],
                files: vec![FileEntry {
                    path: "alice_in_wonderland.txt".into(),
                    size: 170597,
                    md5sum: Some(Md5::from_hex("1399df3245f0d70f4b25d4ae748f008e").unwrap())
                }],
            }
        );
    }

    pub async fn load(path: impl AsRef<Path>) -> Result<Info> {
        let mut file = tokio::fs::File::open(&path).await?;
        let file_size = file.metadata().await?.len();
        // TODO: make piece length dynamic by file size
        let piece_length = (32 * KiB) as usize;
        let num_pieces = ((file_size as f64) / (piece_length as f64)).ceil() as usize;
        let mut pieces: Vec<u8> = Vec::with_capacity(num_pieces * 20);

        let mut file_hasher = md5::Context::new();
        for piece in 0..num_pieces {
            let mut offset = piece * piece_length;
            let piece_end = (offset + piece_length).min(file_size as usize);
            let mut piece_hasher = sha1::Sha1::new();
            let mut buf = [0; 4096];
            while offset < piece_end {
                let len = file.read(&mut buf).await?;
                piece_hasher.update(&buf[0..len]);
                file_hasher.write_all(&buf[0..len])?;
                offset += len;
            }
            let sha1 = piece_hasher.finalize();
            pieces.extend_from_slice(&sha1);
        }

        let md5::Digest(digest) = file_hasher.compute();
        let md5sum = hex::encode(digest);

        let file_name = path
            .as_ref()
            .file_name()
            .map(|name| name.as_bytes().to_vec())
            .unwrap_or_default();

        let value = Value::dictionary()
            .with_entry("piece length", Value::Integer(piece_length as i64))
            .with_entry("pieces", Value::String(pieces))
            .with_entry("name", Value::String(file_name))
            .with_entry("length", Value::Integer(file_size as i64))
            .with_entry("md5sum", Value::String(md5sum.into_bytes()));

        Info::try_from(value)
    }
}
