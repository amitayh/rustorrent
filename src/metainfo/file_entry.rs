use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Result, anyhow};

use crate::{bencoding::Value, core::Md5};

/// One file of the torrent.
#[derive(Debug, PartialEq, Clone)]
pub struct FileEntry {
    /// Where to save it in the download folder. Starts with the torrent's name: `name`
    /// for a single file, and `name/dir/file` for one of many.
    pub path: PathBuf,
    pub size: usize,
    pub md5sum: Option<Md5>,
}

/// The files that an info dictionary describes, in torrent order. Never empty.
pub(super) fn parse_files(mut info: Value) -> Result<Vec<FileEntry>> {
    let name: String = info.remove_entry("name")?.try_into()?;
    validate_component(&name)?;
    if let Some(length) = info.try_remove_entry("length")? {
        return Ok(vec![FileEntry {
            path: name.into(),
            size: length.try_into()?,
            md5sum: remove_md5sum(&mut info)?,
        }]);
    }

    let Some(files) = info.try_remove_entry("files")? else {
        return Err(anyhow!("invalid metainfo"));
    };
    let files: Vec<Value> = files.try_into()?;
    if files.is_empty() {
        return Err(anyhow!("no files"));
    }
    let files = files
        .into_iter()
        .map(|file| parse_file(&name, file))
        .collect::<Result<Vec<_>>>()?;
    let mut seen = HashSet::with_capacity(files.len());
    for file in &files {
        if !seen.insert(&file.path) {
            return Err(anyhow!("duplicate path {}", file.path.display()));
        }
    }
    Ok(files)
}

/// One of the `files` of an info dictionary. All of them are in `directory`.
fn parse_file(directory: &str, mut file: Value) -> Result<FileEntry> {
    let size = file.remove_entry("length")?.try_into()?;
    let parts: Vec<Value> = file.remove_entry("path")?.try_into()?;
    if parts.is_empty() {
        return Err(anyhow!("empty path"));
    }
    let mut path = PathBuf::from(directory);
    for part in parts {
        let part: String = part.try_into()?;
        validate_component(&part)?;
        path.push(part);
    }
    let md5sum = remove_md5sum(&mut file)?;
    Ok(FileEntry { path, size, md5sum })
}

fn remove_md5sum(file: &mut Value) -> Result<Option<Md5>> {
    let md5sum = file.try_remove_entry("md5sum")?;
    md5sum.map(Md5::try_from).transpose()
}

/// Rejects a name that could escape the download folder or is not a single path component.
fn validate_component(part: &str) -> Result<()> {
    if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
        return Err(anyhow!("invalid path component {part:?}"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::metainfo::Info;

    const UNSAFE: &[&str] = &["", ".", "..", "a/b", "/etc", "a\\b", "a\0b"];

    const MD5SUM: &str = "5d41402abc4b2a76b9719d911017c592";

    /// The info dictionary of a torrent with one file
    fn one_file(name: &str) -> Value {
        info(name).with_entry("length", Value::Integer(1))
    }

    /// The info dictionary of a torrent with a directory of files
    fn many_files(name: &str, files: Vec<Value>) -> Value {
        info(name).with_entry("files", Value::List(files))
    }

    /// What both have
    fn info(name: &str) -> Value {
        Value::dictionary()
            .with_entry("piece length", Value::Integer(1))
            .with_entry("pieces", Value::string(""))
            .with_entry("name", Value::string(name))
    }

    /// One of `many_files`
    fn file(path: &[&str]) -> Value {
        let path = path.iter().map(|part| Value::string(part)).collect();
        Value::dictionary()
            .with_entry("length", Value::Integer(1))
            .with_entry("path", Value::List(path))
    }

    fn malformed_md5sums() -> [Value; 5] {
        [
            Value::string(""),
            Value::string(&MD5SUM[1..]),
            Value::string(&MD5SUM[2..]),
            Value::string(&MD5SUM.replace('5', "x")),
            Value::Integer(5),
        ]
    }

    #[test]
    fn rejects_unsafe_single_file_name() {
        assert!(Info::try_from(one_file("a")).is_ok());
        for name in UNSAFE {
            assert!(Info::try_from(one_file(name)).is_err(), "accepted {name:?}");
        }
    }

    #[test]
    fn rejects_unsafe_directory_name() {
        let parse = |name| Info::try_from(many_files(name, vec![file(&["a"])]));
        assert!(parse("root").is_ok());
        for name in UNSAFE {
            assert!(parse(name).is_err(), "accepted {name:?}");
        }
    }

    #[test]
    fn rejects_unsafe_path_component() {
        let parse = |part| Info::try_from(many_files("root", vec![file(&["dir", part])]));
        assert!(parse("a").is_ok());
        for part in UNSAFE {
            assert!(parse(part).is_err(), "accepted {part:?}");
        }
    }

    #[test]
    fn rejects_empty_path() {
        let parse = |path| Info::try_from(many_files("root", vec![file(path)]));
        assert!(parse(&["a"]).is_ok());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn rejects_empty_file_list() {
        let parse = |files| Info::try_from(many_files("root", files));
        assert!(parse(vec![file(&["a"])]).is_ok());
        assert!(parse(vec![]).is_err());
    }

    #[test]
    fn rejects_duplicate_paths() {
        let parse = |path| Info::try_from(many_files("root", vec![file(&["a", "b"]), file(path)]));
        assert!(parse(&["a", "c"]).is_ok());
        assert!(parse(&["a", "b"]).is_err());
    }

    #[test]
    fn accepts_paths_differing_only_in_case() {
        let files = vec![file(&["README"]), file(&["readme"])];
        assert!(Info::try_from(many_files("root", files)).is_ok());
    }

    #[test]
    fn rejects_malformed_md5sum_of_one_file() {
        let parse = |md5sum| Info::try_from(one_file("a").with_entry("md5sum", md5sum));
        assert!(parse(Value::string(MD5SUM)).is_ok());
        for md5sum in malformed_md5sums() {
            assert!(parse(md5sum.clone()).is_err(), "accepted {md5sum:?}");
        }
    }

    #[test]
    fn rejects_malformed_md5sum_of_one_of_many_files() {
        let parse = |md5sum| {
            let files = vec![file(&["a"]), file(&["b"]).with_entry("md5sum", md5sum)];
            Info::try_from(many_files("root", files))
        };
        assert!(parse(Value::string(MD5SUM)).is_ok());
        for md5sum in malformed_md5sums() {
            assert!(parse(md5sum.clone()).is_err(), "accepted {md5sum:?}");
        }
    }

    #[test]
    fn length_wins_over_files() {
        let files = Value::List(vec![file(&["b"]), file(&["c"])]);
        let info = Info::try_from(one_file("a").with_entry("files", files)).unwrap();
        assert_eq!(info.total_size(), 1);
    }
}
