//! Repository-relative paths and bounded, UTF-8 source reads.

use std::fs::{File, Metadata};
use std::io::{self, Read};
use std::path::{Component, Path};

pub const MAX_SOURCE_BYTES: u64 = 1024 * 1024;

pub fn relative_path(root: &Path, path: &Path) -> io::Result<String> {
    let relative = path.strip_prefix(root).map_err(io::Error::other)?;
    relative
        .components()
        .map(|component| match component {
            Component::Normal(name) => name.to_str().ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidData, "source path is not UTF-8")
            }),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid source path",
            )),
        })
        .collect::<io::Result<Vec<_>>>()
        .map(|components| components.join("/"))
}

/// Canonical containment with the same no-symlink policy as the workspace walk.
fn checked_path(root: &Path, relative: &str) -> io::Result<std::path::PathBuf> {
    let canonical_root = root.canonicalize()?;
    if root.is_absolute() && canonical_root != root {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "workspace root changed identity",
        ));
    }
    let root = canonical_root;
    let path = root.join(relative);
    if relative.is_empty() || relative_path(&root, &path)? != relative {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid source path",
        ));
    }
    let canonical = path.canonicalize()?;
    if !canonical.starts_with(&root) || canonical != path {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "source traverses a symlink",
        ));
    }
    Ok(canonical)
}

pub fn read_source(root: &Path, relative: &str) -> io::Result<(String, Metadata)> {
    read_source_limited(root, relative, MAX_SOURCE_BYTES)
}

pub(crate) fn read_indexed_source(root: &Path, file: &str, hash: &str) -> Option<String> {
    let (source, _) = read_source(root, file).ok()?;
    (blake3::hash(source.as_bytes()).to_hex().as_str() == hash).then_some(source)
}

pub(crate) struct LiveBodies {
    root: std::path::PathBuf,
    file: String,
    source: Option<String>,
}

impl LiveBodies {
    pub(crate) fn new(root: std::path::PathBuf) -> Self {
        Self {
            root,
            file: String::new(),
            source: None,
        }
    }

    pub(crate) fn get(&mut self, path: &str, hash: &str, start: u32, end: u32) -> Option<&str> {
        if self.file != path {
            self.file.clear();
            self.file.push_str(path);
            self.source = read_indexed_source(&self.root, path, hash);
        }
        self.source.as_deref()?.get(start as usize..end as usize)
    }
}

pub fn read_source_limited(
    root: &Path,
    relative: &str,
    max_bytes: u64,
) -> io::Result<(String, Metadata)> {
    let (bytes, metadata) = read_bytes_limited(root, relative, max_bytes)?;
    let source = String::from_utf8(bytes)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    Ok((source, metadata))
}

/// Read raw bytes with workspace containment and a hard size limit.
pub fn read_bytes_limited(
    root: &Path,
    relative: &str,
    max_bytes: u64,
) -> io::Result<(Vec<u8>, Metadata)> {
    let path = checked_path(root, relative)?;
    if !path.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "source is not a regular file",
        ));
    }
    let file = File::open(&path)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let opened = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
        if opened != path {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "source moved during open",
            ));
        }
    }
    let metadata = file.metadata()?;
    if metadata.len() > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("source exceeds {max_bytes} bytes"),
        ));
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    (&file).take(max_bytes + 1).read_to_end(&mut bytes)?;
    let after_read = file.metadata()?;
    if metadata.len() != after_read.len() || metadata.modified()? != after_read.modified()? {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "source changed during read",
        ));
    }
    if bytes.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::FileTooLarge,
            format!("source exceeds {max_bytes} bytes"),
        ));
    }
    Ok((bytes, metadata))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::symlink;

    #[test]
    fn rejects_symlinks_inside_and_outside_even_through_parent() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path().canonicalize().unwrap().join("root");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("source.ts"), "ok").unwrap();
        fs::write(folder.path().join("other.ts"), "outside").unwrap();
        symlink(root.join("source.ts"), root.join("inside.ts")).unwrap();
        symlink(folder.path().join("other.ts"), root.join("outside.ts")).unwrap();
        symlink(folder.path(), root.join("parent")).unwrap();
        assert_eq!(read_source(&root, "source.ts").unwrap().0, "ok");
        for path in ["inside.ts", "outside.ts", "parent/other.ts", "../other.ts"] {
            assert!(read_source(&root, path).is_err(), "{path}");
        }
    }

    #[test]
    fn preserves_literal_backslash_and_rejects_non_utf8_names() {
        let folder = tempfile::tempdir().unwrap();
        let canonical = folder.path().canonicalize().unwrap();
        let root = canonical.as_path();
        let name = "a\\b.ts";
        let path = root.join(name);
        fs::write(&path, "ok").unwrap();
        assert_eq!(relative_path(root, &path).unwrap(), name);
        assert_eq!(read_source(root, name).unwrap().0, "ok");
        let invalid = root.join(std::ffi::OsStr::from_bytes(b"a\xff.ts"));
        assert!(relative_path(root, &invalid).is_err());
    }
}
