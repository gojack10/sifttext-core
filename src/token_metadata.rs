//! Recognition of legacy node-local token metadata sidecars during inventory capture.
use crate::{LIMIT, Result, require};
use serde::Deserialize;
use std::{
    fs::{self, File, Metadata, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};

const ENCODING: &str = "o200k_base";
const TOKENIZER_VERSION: &str = "tiktoken-rs/0.6.0;ordinary;complete-utf8/v1";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Measurement {
    #[allow(dead_code)]
    tokens: usize,
    hash: String,
    encoding: String,
    tokenizer_version: String,
}

fn identity(a: &Metadata, b: &Metadata) -> bool {
    a.dev() == b.dev() && a.ino() == b.ino()
}

fn same_version(a: &Metadata, b: &Metadata) -> bool {
    identity(a, b)
        && a.len() == b.len()
        && a.nlink() == b.nlink()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && a.ctime() == b.ctime()
        && a.ctime_nsec() == b.ctime_nsec()
}

fn regular(file: &File, path: &Path) -> Result<Metadata> {
    let meta = file.metadata()?;
    let named = fs::symlink_metadata(path)?;
    require(
        meta.is_file() && meta.nlink() == 1 && named.is_file() && identity(&meta, &named),
        "unsafe or replaced native file",
    )?;
    Ok(meta)
}

fn open_read(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    regular(&file, path)?;
    Ok(file)
}

/// Only canonical node-local outputs are disposable; a matching basename elsewhere
/// is still protected.
pub(crate) fn derived(relative: &Path) -> bool {
    let parts: Vec<_> = relative.components().collect();
    parts.len() == 3
        && parts[0].as_os_str() == "nodes"
        && parts[1].as_os_str().to_str().is_some_and(crate::uuid)
        && ["node.meta.json", "node.meta.lock"]
            .iter()
            .any(|name| parts[2].as_os_str() == *name)
}

pub(crate) fn safe_derived(path: &Path) -> Result<bool> {
    let file = open_read(path)?;
    let meta = regular(&file, path)?;
    if path.file_name().is_some_and(|n| n == "node.meta.lock") {
        require(meta.len() == 0, "nonempty token metadata lock")?;
        return Ok(true);
    }
    let mut bytes = Vec::new();
    (&file).take((LIMIT + 1) as u64).read_to_end(&mut bytes)?;
    require(
        same_version(&meta, &regular(&file, path)?),
        "metadata changed during capture",
    )?;
    Ok(
        serde_json::from_slice::<Measurement>(&bytes).is_ok_and(|m| {
            m.encoding == ENCODING
                && m.tokenizer_version == TOKENIZER_VERSION
                && m.hash.len() == 64
                && m.hash
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        }),
    )
}
