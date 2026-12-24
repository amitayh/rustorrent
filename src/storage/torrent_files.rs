use std::collections::HashMap;
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::ops::RangeInclusive;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use log::{info, warn};

use crate::metainfo::Info;

/// One file of the torrent, placed in the torrent-wide byte range.
struct StoredFile {
    file: File,
    path: PathBuf,
    /// Offset of the file's first byte in the torrent-wide range
    start: u64,
    size: u64,
}

impl StoredFile {
    /// Extends the file to its full size, if it is too short. Adds it to
    /// `extended` with the length it had.
    fn extend<'a>(&'a self, extended: &mut Vec<(&'a Self, u64)>) -> Result<()> {
        // Read right before `set_len`, so that a file that another program made
        // longer is not cut
        let length = length_within(&self.path, &self.file, self.size)?;
        if length == self.size {
            return Ok(());
        }
        if let Err(err) = self.file.set_len(self.size) {
            // It can be extended partway, and nothing says how far. So any
            // length up to the full size counts as ours. If another program
            // added something in this very moment, that is lost. But leaving
            // the zeros could leave the disk full.
            self.undo_extend(length, length..=self.size);
            return Err(err).with_context(|| {
                format!(
                    "failed to extend {} to {} bytes",
                    self.path.display(),
                    self.size
                )
            });
        }
        extended.push((self, length));
        Ok(())
    }

    /// Gives the file back the `length` it had, unless its length now is not
    /// one of `ours`: then another program wrote to it.
    fn undo_extend(&self, length: u64, ours: RangeInclusive<u64>) {
        let path = self.path.display();
        let result = self.file.metadata().and_then(|metadata| {
            let now = metadata.len();
            if ours.contains(&now) {
                self.file.set_len(length)
            } else {
                Err(io::Error::other(format!("it now has {now} bytes")))
            }
        });
        if let Err(err) = result {
            warn!("failed to set {path} back to {length} bytes: {err}");
        }
    }
}

/// What [`TorrentFiles::open_or_create`] found in the folder.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Contents {
    /// Every file was created just now, so there is nothing in them
    New,
    /// At least one file was there already, whole or not
    Existing,
}

/// The torrent's files, addressed as one contiguous byte range.
///
/// Reads and writes are positional and take `&self`, so it can be shared
/// between tasks without locks.
pub struct TorrentFiles {
    files: Vec<StoredFile>,
    total_size: u64,
}

impl TorrentFiles {
    /// Opens the torrent's files under `folder`. Missing files are created and
    /// short ones extended with zeros, so that every file has its full size. A
    /// file we may not write is opened read-only.
    ///
    /// Never truncates: a file longer than the torrent says is an error. After
    /// an error, every file that was there before still has the same contents.
    #[allow(dead_code)]
    pub fn open_or_create(info: &Info, folder: &Path) -> Result<(Self, Contents)> {
        // Check all the files that are there before changing anything
        let mut found = Vec::new();
        for entry in info.files() {
            let path = folder.join(&entry.path);
            let size = entry.size as u64;
            let file = open_existing(&path, size)?;
            found.push((path, size, file));
        }
        let existing: Vec<_> = found
            .iter()
            .filter_map(|(path, _, file)| Some((path.as_path(), file.as_ref()?)))
            .collect();
        let contents = if existing.is_empty() {
            Contents::New
        } else {
            Contents::Existing
        };
        ensure_distinct(existing)?;

        let mut files = Vec::new();
        let mut start = 0;
        for (path, size, file) in found {
            let file = match file {
                Some(file) => file,
                None => create_empty(&path)?,
            };
            files.push(StoredFile {
                file,
                path,
                start,
                size,
            });
            start += size;
        }
        let files = Self {
            files,
            total_size: start,
        };
        files.extend_to_full_size()?;
        Ok((files, contents))
    }

    /// Extends every file that is too short, and checks again that they are all
    /// different files. After an error, they have the length they had before.
    fn extend_to_full_size(&self) -> Result<()> {
        let mut extended = Vec::new();
        self.try_extend(&mut extended).inspect_err(|_| {
            // Backwards, because a file can be in here twice: if another program
            // cuts it after we extended it, we extend it again. It then has to
            // end up as that program left it.
            for (stored, length) in extended.iter().rev() {
                stored.undo_extend(*length, stored.size..=stored.size);
            }
        })
    }

    fn try_extend<'a>(&'a self, extended: &mut Vec<(&'a StoredFile, u64)>) -> Result<()> {
        for stored in &self.files {
            length_within(&stored.path, &stored.file, stored.size)?;
        }
        // The empty ones first, which all the new ones are: only then can they
        // be told apart. New files can still be one file, like `README` and
        // `readme` on macOS. The second is then not empty any more.
        for stored in &self.files {
            if stat(&stored.path, &stored.file)?.len() == 0 {
                stored.extend(extended)?;
            }
        }
        self.ensure_distinct()?;
        for stored in &self.files {
            stored.extend(extended)?;
        }
        Ok(())
    }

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
        let files = self.files.iter();
        ensure_distinct(files.map(|stored| (stored.path.as_path(), &stored.file)))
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
                f(stored, pos - stored.start, range).map_err(|err| {
                    io::Error::new(err.kind(), format!("{}: {err}", stored.path.display()))
                })?;
                pos = part_end;
            }
        }
        Ok(())
    }
}

/// Opens the file at `path` if there is one, and checks that it can be the
/// torrent's file of `size` bytes. Doesn't change it.
fn open_existing(path: &Path, size: u64) -> Result<Option<File>> {
    // Before opening it, because opening a named pipe can wait forever
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to stat {}", path.display()));
        }
    };
    if !metadata.is_file() {
        return Err(anyhow!("{} is not a file", path.display()));
    }
    let (file, read_only) = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => (file, None),
        // The last one is a program that is running, on Linux
        Err(err)
            if matches!(
                err.kind(),
                ErrorKind::PermissionDenied
                    | ErrorKind::ReadOnlyFilesystem
                    | ErrorKind::ExecutableFileBusy
            ) =>
        {
            let file =
                File::open(path).with_context(|| format!("failed to open {}", path.display()))?;
            (file, Some(err))
        }
        Err(err) => {
            return Err(err).with_context(|| format!("failed to open {}", path.display()));
        }
    };
    let length = length_within(path, &file, size)?;
    if let Some(err) = read_only {
        if length < size {
            return Err(err).with_context(|| {
                format!(
                    "{} is {length} bytes, and can't be extended to {size}",
                    path.display()
                )
            });
        }
        info!("opened {} read-only: {err}", path.display());
    }
    Ok(Some(file))
}

/// The length of the file now. Fails if it is longer than `size`, which is what
/// it has in the torrent.
fn length_within(path: &Path, file: &File, size: u64) -> Result<u64> {
    let length = stat(path, file)?.len();
    if length > size {
        return Err(anyhow!(
            "{} is {length} bytes, more than the {size} it has in the torrent",
            path.display()
        ));
    }
    Ok(length)
}

/// Creates the file at `path`, and the folders it is in. There was no file
/// when we looked, but if there is one by now, it doesn't change.
fn create_empty(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory for {}", path.display()))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    if stat(path, &file)?.len() > 0 {
        return Err(anyhow!(
            "{} appeared while the torrent was being opened",
            path.display()
        ));
    }
    Ok(file)
}

/// Fail if two of `files` are the same file on disk. Doesn't compare empty files:
/// some FAT drivers give them all the same id, and they have nothing to lose.
fn ensure_distinct<'a>(files: impl IntoIterator<Item = (&'a Path, &'a File)>) -> Result<()> {
    let mut seen = HashMap::new();
    for (path, file) in files {
        let metadata = stat(path, file)?;
        if metadata.len() == 0 {
            continue;
        }
        if let Some(other) = seen.insert((metadata.dev(), metadata.ino()), path) {
            return Err(anyhow!(
                "{} and {} are the same file",
                other.display(),
                path.display()
            ));
        }
    }
    Ok(())
}

fn stat(path: &Path, file: &File) -> Result<Metadata> {
    file.metadata()
        .with_context(|| format!("failed to stat {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::tests::TempDir;
    use crate::core::Sha1;
    use crate::metainfo::{FileEntry, FileLayout, Info};
    use std::fs::Permissions;
    use std::os::unix::fs::PermissionsExt;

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

    /// The folder of a torrent made with [`info_with`].
    struct Folder(TempDir);

    impl Folder {
        fn new(name: &str) -> Self {
            let folder = Self(TempDir::new(name));
            std::fs::create_dir(folder.path("")).unwrap();
            folder
        }

        /// A folder that already has these files
        fn with(name: &str, files: &[(&str, &[u8])]) -> Self {
            let folder = Self::new(name);
            for (path, contents) in files {
                std::fs::write(folder.path(path), contents).unwrap();
            }
            folder
        }

        fn path(&self, name: &str) -> PathBuf {
            self.0.path().join("t").join(name)
        }

        fn contents(&self, name: &str) -> Vec<u8> {
            std::fs::read(self.path(name)).unwrap()
        }

        /// The names of the files and folders in it, sorted
        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = std::fs::read_dir(self.path(""))
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }

        fn make_read_only(&self, name: &str) {
            std::fs::set_permissions(self.path(name), Permissions::from_mode(0o444)).unwrap();
        }

        fn open_or_create(&self, files: &[(&str, usize)]) -> Result<(TorrentFiles, Contents)> {
            TorrentFiles::open_or_create(&info_with(files), self.0.path())
        }

        /// The message of the error that opening `files` fails with
        fn error(&self, files: &[(&str, usize)]) -> String {
            format!("{:#}", self.open_or_create(files).err().unwrap())
        }

        fn assert_names(&self, message: &str, names: &[&str]) {
            for name in names {
                let path = self.path(name).display().to_string();
                assert!(message.contains(&path), "no {path} in: {message}");
            }
        }
    }

    fn read(files: &TorrentFiles, len: usize, offset: u64) -> Vec<u8> {
        let mut buf = vec![0; len];
        files.read_at(&mut buf, offset).unwrap();
        buf
    }

    #[test]
    fn write_and_read_within_one_file() {
        let folder = Folder::new("files-within");
        let (files, _) = folder.open_or_create(&[("a", 10), ("b", 10)]).unwrap();
        files.write_at(b"xyz", 2).unwrap();
        assert_eq!(read(&files, 3, 2), b"xyz");
        assert_eq!(&folder.contents("a")[2..5], b"xyz");
    }

    #[test]
    fn write_and_read_across_a_boundary() {
        let folder = Folder::new("files-boundary");
        let (files, _) = folder.open_or_create(&[("a", 10), ("b", 10)]).unwrap();
        files.write_at(b"abcdef", 7).unwrap();
        assert_eq!(&folder.contents("a")[7..10], b"abc");
        assert_eq!(&folder.contents("b")[0..3], b"def");
        assert_eq!(read(&files, 6, 7), b"abcdef");
    }

    #[test]
    fn spans_three_files_skipping_an_empty_one() {
        let folder = Folder::new("files-three");
        let entries = [("a", 4), ("empty", 0), ("b", 4), ("c", 4)];
        let (files, _) = folder.open_or_create(&entries).unwrap();
        let data: Vec<u8> = (0..10).collect();
        files.write_at(&data, 1).unwrap();
        assert_eq!(&folder.contents("a")[1..4], [0, 1, 2]);
        assert_eq!(folder.contents("b"), [3, 4, 5, 6]);
        assert_eq!(&folder.contents("c")[0..3], [7, 8, 9]);
        assert_eq!(folder.contents("empty").len(), 0);
    }

    #[test]
    fn reads_up_to_the_end() {
        let folder = Folder::new("files-end");
        let (files, _) = folder.open_or_create(&[("a", 4), ("b", 4)]).unwrap();
        let mut buf = [0; 4];
        assert!(files.read_at(&mut buf, 4).is_ok());
    }

    #[test]
    fn io_past_the_end_fails() {
        let folder = Folder::new("files-past");
        let (files, _) = folder.open_or_create(&[("a", 4), ("b", 4)]).unwrap();
        let mut buf = [0; 4];
        for offset in [6, 100] {
            let err = files.read_at(&mut buf, offset).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidInput);
        }
        let err = files.write_at(&[1; 4], 6).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        for name in ["a", "b"] {
            assert_eq!(folder.contents(name), [0; 4]);
        }
    }

    #[test]
    fn makes_missing_folders_and_files() {
        let tmp = TempDir::new("files-missing");
        let folder = tmp.path().join("new");
        let info = info_with(&[("x/y/z", 3), ("a", 0)]);
        let (_, contents) = TorrentFiles::open_or_create(&info, &folder).unwrap();
        assert_eq!(contents, Contents::New);
        assert_eq!(std::fs::read(folder.join("t/x/y/z")).unwrap(), [0; 3]);
        assert_eq!(std::fs::read(folder.join("t/a")).unwrap(), b"");
    }

    #[test]
    fn one_file_that_was_there_makes_the_contents_existing() {
        for (name, there) in [("first", "a"), ("last", "c"), ("empty", "none")] {
            let folder = Folder::with(&format!("files-one-{name}"), &[(there, b"")]);
            let entries = [("a", 2), ("none", 0), ("c", 2)];
            let (_, contents) = folder.open_or_create(&entries).unwrap();
            assert_eq!(contents, Contents::Existing, "{name}");
        }
    }

    #[test]
    fn keeps_what_is_in_the_files_and_extends_short_ones() {
        let folder = Folder::with("files-extend", &[("whole", b"abcd"), ("short", b"xy")]);
        let entries = [("whole", 4), ("short", 5), ("missing", 2)];
        let (files, contents) = folder.open_or_create(&entries).unwrap();
        assert_eq!(contents, Contents::Existing);
        assert_eq!(folder.contents("whole"), b"abcd");
        assert_eq!(folder.contents("short"), b"xy\0\0\0");
        assert_eq!(folder.contents("missing"), [0; 2]);

        files.write_at(b"zz", 6).unwrap();
        assert_eq!(folder.contents("short"), b"xyzz\0");
    }

    /// Each of these is found only after `short`, which comes first in the
    /// torrent and would be extended
    #[test]
    fn a_bad_file_leaves_the_others_as_they_were() {
        let short: (&str, &[u8]) = ("short", b"xy");

        let folder = Folder::with("files-long", &[short, ("long", b"abcde")]);
        let message = folder.error(&[("short", 5), ("missing", 1), ("long", 4)]);
        folder.assert_names(&message, &["long"]);
        assert_eq!(folder.contents("long"), b"abcde");
        assert_eq!(folder.contents("short"), b"xy");
        assert_eq!(folder.names(), ["long", "short"]);

        let folder = Folder::with("files-dir", &[short]);
        std::fs::create_dir(folder.path("dir")).unwrap();
        let message = folder.error(&[("short", 5), ("missing", 1), ("dir", 7)]);
        folder.assert_names(&message, &["dir"]);
        assert!(message.contains("is not a file"), "{message}");
        assert_eq!(folder.contents("short"), b"xy");
        assert_eq!(folder.names(), ["dir", "short"]);

        let folder = Folder::with("files-blocked", &[short, ("x", b"file")]);
        let message = folder.error(&[("short", 5), ("missing", 1), ("x/y", 1)]);
        folder.assert_names(&message, &["x/y"]);
        assert_eq!(folder.contents("x"), b"file");
        assert_eq!(folder.contents("short"), b"xy");
        assert_eq!(folder.names(), ["short", "x"]);

        let folder = Folder::with("files-same", &[short, ("a", b"1")]);
        std::fs::hard_link(folder.path("a"), folder.path("b")).unwrap();
        let message = folder.error(&[("short", 5), ("missing", 1), ("a", 3), ("b", 3)]);
        folder.assert_names(&message, &["a", "b"]);
        assert!(message.contains("are the same file"), "{message}");
        assert_eq!(folder.contents("a"), b"1");
        assert_eq!(folder.contents("short"), b"xy");
        assert_eq!(folder.names(), ["a", "b", "short"]);

        let folder = Folder::with("files-short-read-only", &[short, ("fixed", b"1")]);
        folder.make_read_only("fixed");
        let message = folder.error(&[("short", 5), ("missing", 1), ("fixed", 3)]);
        folder.assert_names(&message, &["fixed"]);
        assert_eq!(folder.contents("fixed"), b"1");
        assert_eq!(folder.contents("short"), b"xy");
        assert_eq!(folder.names(), ["fixed", "short"]);
    }

    #[test]
    fn failing_to_create_a_file_leaves_the_others_as_they_were() {
        let folder = Folder::with("files-nested", &[("short", b"xy")]);
        // Each path is free, but `a` can't be both a file and a folder
        let message = folder.error(&[("short", 5), ("a", 1), ("a/b", 1)]);
        folder.assert_names(&message, &["a/b"]);
        assert_eq!(folder.contents("short"), b"xy");
    }

    #[test]
    fn failing_to_extend_a_file_leaves_the_others_as_they_were() {
        // Longer than a file can be on any file system
        const TOO_LONG: usize = 1 << 63;
        let folder = Folder::with("files-too-long", &[("a", b"xy"), ("b", b"z")]);
        let message = folder.error(&[("a", 5), ("new", 5), ("b", TOO_LONG), ("c", 5)]);
        folder.assert_names(&message, &["b"]);
        assert_eq!(folder.contents("a"), b"xy");
        assert_eq!(folder.contents("b"), b"z");
        // Created just now, but takes no space
        assert_eq!(folder.contents("new"), b"");

        let folder = Folder::with("files-new-too-long", &[("a", b"xy")]);
        let message = folder.error(&[("a", 5), ("new", TOO_LONG)]);
        folder.assert_names(&message, &["new"]);
        assert_eq!(folder.contents("a"), b"xy");
    }

    #[test]
    fn two_new_entries_that_are_one_file_are_refused() {
        for (index, (a, b)) in [(4, 4), (4, 3), (3, 4), (4, 0), (0, 4)]
            .into_iter()
            .enumerate()
        {
            let folder = Folder::with(&format!("files-new-same-{index}"), &[("short", b"xy")]);
            // Free until `a` is created, like `README` and `readme` on macOS
            std::os::unix::fs::symlink(folder.path("a"), folder.path("b")).unwrap();
            let message = folder.error(&[("short", 5), ("a", a), ("b", b)]);
            folder.assert_names(&message, &["a", "b"]);
            assert!(message.contains("are the same file"), "{message}");
            assert_eq!(folder.contents("short"), b"xy");
        }
    }

    /// Empty files are not compared before they have their size, but after it
    #[test]
    fn two_empty_files_that_are_one_file_are_refused() {
        let folder = Folder::with("files-empty-same", &[("a", b"")]);
        std::fs::hard_link(folder.path("a"), folder.path("b")).unwrap();
        let message = folder.error(&[("a", 3), ("b", 3)]);
        folder.assert_names(&message, &["a", "b"]);
        assert!(message.contains("are the same file"), "{message}");
        assert_eq!(folder.contents("a"), b"");
    }

    #[test]
    fn a_file_that_appears_meanwhile_is_left_as_it_was() {
        let folder = Folder::with("files-appears", &[("other", b"abc")]);
        // Leads nowhere until `gap` is created
        std::os::unix::fs::symlink(folder.path("gap/../other"), folder.path("b")).unwrap();
        let message = folder.error(&[("gap/a", 1), ("b", 5)]);
        folder.assert_names(&message, &["b"]);
        assert_eq!(folder.contents("other"), b"abc");
    }

    #[test]
    fn a_read_only_file_can_be_read_but_not_written() {
        let folder = Folder::with("files-read-only", &[("a", b"abc")]);
        folder.make_read_only("a");
        let (files, contents) = folder.open_or_create(&[("a", 3), ("b", 3)]).unwrap();
        assert_eq!(contents, Contents::Existing);
        assert_eq!(read(&files, 3, 0), b"abc");
        files.write_at(b"def", 3).unwrap();

        let message = files.write_at(b"x", 0).unwrap_err().to_string();
        folder.assert_names(&message, &["a"]);
        assert_eq!(folder.contents("a"), b"abc");
        assert_eq!(folder.contents("b"), b"def");
    }

    #[test]
    fn open_fails_naming_a_missing_file() {
        let folder = Folder::with("files-open-missing", &[("a", b"1")]);
        let err = TorrentFiles::open(&info_with(&[("a", 1), ("b", 1)]), folder.0.path());
        folder.assert_names(&format!("{:#}", err.err().unwrap()), &["b"]);
    }

    #[test]
    fn open_fails_on_size_mismatch() {
        let folder = Folder::with("files-open-size", &[("a", b"1234")]);
        let err = TorrentFiles::open(&info_with(&[("a", 5)]), folder.0.path());
        folder.assert_names(&format!("{:#}", err.err().unwrap()), &["a"]);
    }
}
