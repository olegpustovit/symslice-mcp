//! Filesystem exploration shared by the shell and code-mode host.

pub mod grep;
pub mod headers;
pub mod show;
mod spans;

use std::ffi::OsString;
use std::path::Path;

fn utf8(arg: OsString) -> anyhow::Result<String> {
    arg.into_string()
        .map_err(|_| anyhow::anyhow!("arguments must be UTF-8"))
}

const EXPLORATION_BYTES: usize = 4 * 1024 * 1024;

fn scoped_read(root: &Path, path: &Path) -> std::io::Result<Vec<u8>> {
    use symslice_storage::source_file::{read_bytes_limited, relative_path};
    let relative = relative_path(root, path)?;
    read_bytes_limited(root, &relative, 32 * 1024 * 1024).map(|(bytes, _)| bytes)
}

fn within(root: &Path, path: &Path) -> bool {
    path.canonicalize()
        .is_ok_and(|canonical| canonical.starts_with(root) && canonical == path)
}
