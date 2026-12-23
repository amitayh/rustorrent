use std::collections::HashSet;
use std::path::PathBuf;

use anyhow::{Error, Result, anyhow};

use crate::{bencoding::Value, core::Md5};

/// Whether the torrent holds a single file or a directory of files.
#[derive(Debug, PartialEq, Clone)]
pub enum FileLayout {
    SingleFile {
        name: String,
        size: usize,
        md5sum: Option<Md5>,
    },
    MultiFile {
        directory_name: String,
        files: Vec<FileEntry>,
    },
}

impl TryFrom<Value> for FileLayout {
    type Error = Error;

    fn try_from(mut value: Value) -> Result<Self> {
        let name: String = value.remove_entry("name")?.try_into()?;
        validate_component(&name)?;
        if let Some(length) = value.try_remove_entry("length")? {
            let length = length.try_into()?;
            let md5sum = match value.try_remove_entry("md5sum") {
                Ok(Some(value)) => Some(value.try_into()?),
                _ => None,
            };
            return Ok(FileLayout::SingleFile {
                name,
                size: length,
                md5sum,
            });
        }

        if let Some(files) = value.try_remove_entry("files")? {
            let files: Vec<Value> = files.try_into()?;
            if files.is_empty() {
                return Err(anyhow!("no files"));
            }
            let mut result: Vec<FileEntry> = Vec::with_capacity(files.len());
            for file in files {
                result.push(file.try_into()?);
            }
            let mut seen = HashSet::with_capacity(result.len());
            for entry in &result {
                if !seen.insert(&entry.path) {
                    return Err(anyhow!("duplicate path {}", entry.path.display()));
                }
            }
            return Ok(FileLayout::MultiFile {
                directory_name: name,
                files: result,
            });
        }

        Err(anyhow!("invalid metainfo"))
    }
}

/// Rejects a name that could escape the download folder or is not a single path component.
fn validate_component(part: &str) -> Result<()> {
    if part.is_empty() || part == "." || part == ".." || part.contains(['/', '\\', '\0']) {
        return Err(anyhow!("invalid path component {part:?}"));
    }
    Ok(())
}

/// One file of a multi-file torrent.
#[derive(Debug, PartialEq, Clone)]
pub struct FileEntry {
    pub path: PathBuf,
    pub size: usize,
    pub md5sum: Option<Md5>,
}

impl TryFrom<Value> for FileEntry {
    type Error = Error;

    fn try_from(mut value: Value) -> Result<Self> {
        let size = value.remove_entry("length")?.try_into()?;
        let parts: Vec<Value> = value.remove_entry("path")?.try_into()?;
        if parts.is_empty() {
            return Err(anyhow!("empty path"));
        }
        let mut path = PathBuf::with_capacity(parts.len());
        for part in parts {
            let part: String = part.try_into()?;
            validate_component(&part)?;
            path.push(part);
        }
        let md5sum = match value.try_remove_entry("md5sum") {
            Ok(Some(value)) => Some(value.try_into()?),
            _ => None,
        };
        Ok(FileEntry { size, path, md5sum })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UNSAFE: &[&str] = &["", ".", "..", "a/b", "/etc", "a\\b", "a\0b"];

    fn multi(name: &str, paths: &[&[&str]]) -> Value {
        let mut files = Value::list();
        for path in paths {
            let mut parts = Value::list();
            for part in *path {
                parts = parts.with_value(Value::string(part));
            }
            files = files.with_value(
                Value::dictionary()
                    .with_entry("length", Value::Integer(1))
                    .with_entry("path", parts),
            );
        }
        Value::dictionary()
            .with_entry("name", Value::string(name))
            .with_entry("files", files)
    }

    #[test]
    fn rejects_unsafe_single_file_name() {
        for name in UNSAFE {
            let value = Value::dictionary()
                .with_entry("name", Value::string(name))
                .with_entry("length", Value::Integer(1));
            assert!(FileLayout::try_from(value).is_err(), "accepted {name:?}");
        }
    }

    #[test]
    fn rejects_unsafe_directory_name() {
        for name in UNSAFE {
            assert!(
                FileLayout::try_from(multi(name, &[&["a"]])).is_err(),
                "accepted {name:?}"
            );
        }
    }

    #[test]
    fn rejects_unsafe_path_component() {
        for part in UNSAFE {
            assert!(
                FileLayout::try_from(multi("root", &[&["dir", part]])).is_err(),
                "accepted {part:?}"
            );
        }
    }

    #[test]
    fn rejects_empty_path() {
        assert!(FileLayout::try_from(multi("root", &[&[]])).is_err());
    }

    #[test]
    fn rejects_empty_file_list() {
        assert!(FileLayout::try_from(multi("root", &[])).is_err());
    }

    #[test]
    fn rejects_duplicate_paths() {
        assert!(FileLayout::try_from(multi("root", &[&["a", "b"], &["a", "b"]])).is_err());
    }

    #[test]
    fn accepts_paths_differing_only_in_case() {
        assert!(FileLayout::try_from(multi("root", &[&["README"], &["readme"]])).is_ok());
    }
}
