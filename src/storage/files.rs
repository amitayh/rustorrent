use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

use crate::metainfo::Info;

/// One file of the torrent, placed in the torrent-wide byte range.
struct StoredFile {
    file: File,
    path: PathBuf,
    /// Offset of the file's first byte in the torrent-wide range
    start: u64,
    size: u64,
}

/// The torrent's files, addressed as one contiguous byte range.
///
/// Reads and writes are positional and take `&self`, so it can be shared
/// between tasks without locks.
pub struct Storage {
    files: Vec<StoredFile>,
    total_size: u64,
}

impl Storage {
    /// Create (or truncate) every file of the torrent under `folder`, for downloading.
    pub fn create(info: &Info, folder: &Path) -> Result<Self> {
        let storage = Self::build(info, folder, |path, size| {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("failed to create directory for {}", path.display())
                })?;
            }
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(true)
                .open(path)
                .with_context(|| format!("failed to create {}", path.display()))?;
            file.set_len(size)
                .with_context(|| format!("failed to allocate {}", path.display()))?;
            Ok(file)
        })?;
        storage.ensure_distinct()?;
        Ok(storage)
    }

    /// Open the existing files of the torrent under `folder`, read-only, for seeding.
    pub fn open(info: &Info, folder: &Path) -> Result<Self> {
        let storage = Self::build(info, folder, |path, size| {
            let file =
                File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
            let metadata = file
                .metadata()
                .with_context(|| format!("failed to stat {}", path.display()))?;
            if !metadata.is_file() {
                return Err(anyhow!("{} is not a file", path.display()));
            }
            if metadata.len() != size {
                return Err(anyhow!(
                    "{} is {} bytes, expected {size}",
                    path.display(),
                    metadata.len()
                ));
            }
            Ok(file)
        })?;
        storage.ensure_distinct()?;
        Ok(storage)
    }

    fn build(
        info: &Info,
        folder: &Path,
        mut open: impl FnMut(&Path, u64) -> Result<File>,
    ) -> Result<Self> {
        let mut files = Vec::new();
        let mut start = 0;
        for entry in info.files() {
            let path = folder.join(&entry.path);
            let size = entry.size as u64;
            let file = open(&path, size)?;
            files.push(StoredFile {
                file,
                path,
                start,
                size,
            });
            start += size;
        }
        Ok(Self {
            files,
            total_size: start,
        })
    }

    /// Fail if two entries of the torrent resolve to the same file on disk.
    fn ensure_distinct(&self) -> Result<()> {
        let mut seen = HashMap::new();
        for stored in &self.files {
            let meta = stored
                .file
                .metadata()
                .with_context(|| format!("failed to stat {}", stored.path.display()))?;
            if let Some(other) = seen.insert((meta.dev(), meta.ino()), &stored.path) {
                return Err(anyhow!(
                    "{} and {} are the same file",
                    other.display(),
                    stored.path.display()
                ));
            }
        }
        Ok(())
    }

    /// Fill `buf` from the torrent-wide range, starting at `offset`.
    pub fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<()> {
        self.for_each_part(offset, buf.len(), |stored, at, range| {
            stored.file.read_exact_at(&mut buf[range], at)
        })
    }

    /// Write `buf` into the torrent-wide range, starting at `offset`.
    pub fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<()> {
        self.for_each_part(offset, buf.len(), |stored, at, range| {
            stored.file.write_all_at(&buf[range], at)
        })
    }

    /// Split the range into the part inside each file it touches. Calls `f`
    /// with the file, the position inside it, and the matching range of the buffer.
    fn for_each_part(
        &self,
        offset: u64,
        len: usize,
        mut f: impl FnMut(&StoredFile, u64, std::ops::Range<usize>) -> io::Result<()>,
    ) -> io::Result<()> {
        let end = offset
            .checked_add(len as u64)
            .filter(|end| *end <= self.total_size)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "range {offset}+{len} is past the end of the torrent ({} bytes)",
                        self.total_size
                    ),
                )
            })?;
        let first = self.files.partition_point(|f| f.start + f.size <= offset);
        let mut pos = offset;
        for stored in &self.files[first..] {
            if pos >= end {
                break;
            }
            let part_end = end.min(stored.start + stored.size);
            if part_end > pos {
                let range = (pos - offset) as usize..(part_end - offset) as usize;
                f(stored, pos - stored.start, range)?;
                pos = part_end;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::TempDir;
    use crate::core::Sha1;
    use crate::metainfo::{FileEntry, FileLayout, Info};
    use std::io::ErrorKind;

    fn info_with(files: &[(&str, usize)]) -> Info {
        Info {
            info_hash: Sha1([0; 20]),
            piece_length: 16,
            piece_hashes: Vec::new(),
            file_layout: FileLayout::MultiFile {
                directory_name: "t".into(),
                files: files
                    .iter()
                    .map(|(path, size)| FileEntry {
                        path: (*path).into(),
                        size: *size,
                        md5sum: None,
                    })
                    .collect(),
            },
        }
    }

    fn read(storage: &Storage, len: usize, offset: u64) -> Vec<u8> {
        let mut buf = vec![0; len];
        storage.read_at(&mut buf, offset).unwrap();
        buf
    }

    #[test]
    fn write_and_read_within_one_file() {
        let tmp = TempDir::new("storage-within");
        let storage = Storage::create(&info_with(&[("a", 10), ("b", 10)]), tmp.path()).unwrap();
        storage.write_at(b"xyz", 2).unwrap();
        assert_eq!(read(&storage, 3, 2), b"xyz");
        let a = std::fs::read(tmp.path().join("t/a")).unwrap();
        assert_eq!(&a[2..5], b"xyz");
    }

    #[test]
    fn write_and_read_across_a_boundary() {
        let tmp = TempDir::new("storage-boundary");
        let storage = Storage::create(&info_with(&[("a", 10), ("b", 10)]), tmp.path()).unwrap();
        storage.write_at(b"abcdef", 7).unwrap();
        let a = std::fs::read(tmp.path().join("t/a")).unwrap();
        let b = std::fs::read(tmp.path().join("t/b")).unwrap();
        assert_eq!(&a[7..10], b"abc");
        assert_eq!(&b[0..3], b"def");
        assert_eq!(read(&storage, 6, 7), b"abcdef");
    }

    #[test]
    fn spans_three_files_skipping_an_empty_one() {
        let tmp = TempDir::new("storage-three");
        let files = [("a", 4), ("empty", 0), ("b", 4), ("c", 4)];
        let storage = Storage::create(&info_with(&files), tmp.path()).unwrap();
        let data: Vec<u8> = (0..10).collect();
        storage.write_at(&data, 1).unwrap();
        let file = |name: &str| std::fs::read(tmp.path().join("t").join(name)).unwrap();
        assert_eq!(&file("a")[1..4], [0, 1, 2]);
        assert_eq!(file("b"), [3, 4, 5, 6]);
        assert_eq!(&file("c")[0..3], [7, 8, 9]);
        assert_eq!(file("empty").len(), 0);
    }

    #[test]
    fn reads_up_to_the_end() {
        let tmp = TempDir::new("storage-end");
        let storage = Storage::create(&info_with(&[("a", 4), ("b", 4)]), tmp.path()).unwrap();
        let mut buf = [0; 4];
        assert!(storage.read_at(&mut buf, 4).is_ok());
    }

    #[test]
    fn io_past_the_end_fails() {
        let tmp = TempDir::new("storage-past");
        let storage = Storage::create(&info_with(&[("a", 4), ("b", 4)]), tmp.path()).unwrap();
        let mut buf = [0; 4];
        for offset in [6, 100] {
            let err = storage.read_at(&mut buf, offset).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
        let err = storage.write_at(&[1; 4], 6).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        for name in ["a", "b"] {
            let bytes = std::fs::read(tmp.path().join("t").join(name)).unwrap();
            assert_eq!(bytes, [0; 4]);
        }
    }

    #[test]
    fn create_makes_missing_folders() {
        let tmp = TempDir::new("storage-folders");
        let folder = tmp.path().join("new");
        Storage::create(&info_with(&[("x/y/z", 3)]), &folder).unwrap();
        let meta = std::fs::metadata(folder.join("t/x/y/z")).unwrap();
        assert_eq!(meta.len(), 3);
    }

    #[test]
    fn create_fails_where_a_file_blocks_a_directory() {
        let tmp = TempDir::new("storage-blocked");
        std::fs::create_dir_all(tmp.path().join("t")).unwrap();
        std::fs::write(tmp.path().join("t/x"), b"file").unwrap();
        let err = Storage::create(&info_with(&[("x/y", 1)]), tmp.path())
            .err()
            .unwrap();
        let expected = tmp.path().join("t/x/y").display().to_string();
        assert!(format!("{err:#}").contains(&expected), "{err:#}");
    }

    #[test]
    fn create_fails_when_a_file_blocks_a_directory_within_the_torrent() {
        let tmp = TempDir::new("storage-nested");
        let err = Storage::create(&info_with(&[("a", 1), ("a/b", 1)]), tmp.path())
            .err()
            .unwrap();
        let expected = tmp.path().join("t/a/b").display().to_string();
        assert!(format!("{err:#}").contains(&expected), "{err:#}");
    }

    #[test]
    fn create_fails_when_two_entries_are_one_file() {
        let tmp = TempDir::new("storage-same");
        std::fs::create_dir_all(tmp.path().join("t")).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("t/a"), tmp.path().join("t/b")).unwrap();
        let err = Storage::create(&info_with(&[("a", 1), ("b", 1)]), tmp.path())
            .err()
            .unwrap();
        let message = format!("{err:#}");
        assert!(message.contains("t/a"), "{message}");
        assert!(message.contains("t/b"), "{message}");
    }

    #[test]
    fn open_fails_naming_a_missing_file() {
        let tmp = TempDir::new("storage-missing");
        Storage::create(&info_with(&[("a", 1)]), tmp.path()).unwrap();
        let err = Storage::open(&info_with(&[("a", 1), ("b", 1)]), tmp.path())
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("t/b"));
    }

    #[test]
    fn open_fails_on_size_mismatch() {
        let tmp = TempDir::new("storage-size");
        Storage::create(&info_with(&[("a", 4)]), tmp.path()).unwrap();
        let err = Storage::open(&info_with(&[("a", 5)]), tmp.path())
            .err()
            .unwrap();
        assert!(format!("{err:#}").contains("t/a"));
    }

    #[test]
    fn open_fails_when_two_entries_are_one_file() {
        let tmp = TempDir::new("storage-open-same");
        Storage::create(&info_with(&[("a", 1)]), tmp.path()).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("t/a"), tmp.path().join("t/b")).unwrap();
        let err = Storage::open(&info_with(&[("a", 1), ("b", 1)]), tmp.path())
            .err()
            .unwrap();
        let message = format!("{err:#}");
        assert!(message.contains("t/a"), "{message}");
        assert!(message.contains("t/b"), "{message}");
    }

    #[test]
    fn open_fails_when_a_directory_is_at_a_file_path() {
        let tmp = TempDir::new("storage-open-dir");
        std::fs::create_dir_all(tmp.path().join("t/a")).unwrap();
        let err = Storage::open(&info_with(&[("a", 7)]), tmp.path())
            .err()
            .unwrap();
        let message = format!("{err:#}");
        assert!(message.contains("t/a"), "{message}");
        assert!(message.contains("is not a file"), "{message}");
    }
}
