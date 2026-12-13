//! First-party seed compiled from the readable, Git-tracked `nodes/` and `trees/`.
//! The installed executable never needs the build checkout or a private KB path.
use crate::{Policy, Result, local};
use serde_json::Value;
use std::{fs, os::unix::fs::symlink, path::Path};

/// Documentation ownership comes from this executable's bundled, Git-tracked
/// seed, never a customer-supplied exemption flag or a check receipt. These
/// reserved identities remain documentation when locally maintained.
pub(crate) fn documentation(id: &str) -> bool {
    static IDS: std::sync::OnceLock<std::collections::BTreeSet<&'static str>> = std::sync::OnceLock::new();
    IDS.get_or_init(|| FILES.iter().filter_map(|(path, _)|
        path.strip_prefix("nodes/")?.strip_suffix("/node.md")
    ).collect()).contains(id)
}

/// Existing homes are recognized before even materializing the default seed.
pub fn init(policy: &Policy, home: &Path) -> Result<Value> {
    if fs::symlink_metadata(home).is_ok() {
        return local::init(policy, home, None);
    }
    let seed = crate::scratch::Directory::new()?;
    materialize(seed.path())?;
    local::init(policy, home, Some(seed.path()))
}

fn materialize(path: &Path) -> Result<()> {
    for dir in DIRS {
        fs::create_dir(path.join(dir))?;
    }
    for (name, text) in FILES {
        fs::write(path.join(name), text.as_bytes())?;
    }
    for (name, target) in LINKS {
        symlink(target, path.join(name))?;
    }
    Ok(())
}

// Generated at build time; authored text exists only in the native files.
include!(concat!(env!("OUT_DIR"), "/native_kb.rs"));
