//! First-party seed compiled from the readable, Git-tracked `nodes/` and `trees/`.
//! The installed executable never needs the build checkout or a private KB path.
use crate::{Policy, Result, local};
use serde_json::Value;
use std::path::Path;

/// Documentation ownership comes from this executable's bundled, Git-tracked
/// seed, never a customer-supplied exemption flag or a check receipt. These
/// reserved identities remain documentation when locally maintained.
pub(crate) fn documentation(id: &str) -> bool {
    static IDS: std::sync::OnceLock<std::collections::BTreeSet<&'static str>> = std::sync::OnceLock::new();
    IDS.get_or_init(|| FILES.iter().filter_map(|(path, _)|
        path.strip_prefix("nodes/")?.strip_suffix("/node.md")
    ).collect()).contains(id)
}

/// Existing homes are recognized before touching the destination.
pub fn init(policy: &Policy, home: &Path) -> Result<Value> {
    local::init_starter(
        policy,
        home,
        local::Starter::Native {
            dirs: DIRS,
            files: FILES,
            links: LINKS,
        },
    )
}

// Generated at build time; authored text exists only in the native files.
include!(concat!(env!("OUT_DIR"), "/native_kb.rs"));
