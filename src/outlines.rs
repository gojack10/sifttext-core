//! Indexed outline reads and recognition of legacy generated files.
mod format;
mod indexed;
use crate::{Result, require};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

/// Project IDs or producer paths from stdin as named rows, once each in input order.
pub fn producer_outline(policy: &crate::Policy, store: &Path, input: &str) -> Result<String> {
    let mut ids = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for line in input.lines().map(str::trim).filter(|line| !line.is_empty()) {
        // Accept rg paths, path:line:hit records, folder links and bare full UUIDs.
        let location = line.split(':').next().unwrap();
        let id = location.split('/').rev().find(|part| crate::uuid(part))
            .ok_or("outline input must contain a full node UUID or node path")?;
        if seen.insert(id.to_owned()) {
            ids.push(id.to_owned());
        }
    }
    let (_, rows) = crate::index::with_current_read_only(policy, store, |tx, _| selected_rows(tx, &ids))?;
    Ok(crate::lean_render::render(&serde_json::json!({"rows":rows}))? + "\n")
}

/// Result of an outline read with an optional output token limit.
pub enum Outline {
    Text(String),
    Suppressed(usize),
}
pub(crate) use indexed::{indexed_current, indexed_outline, refresh_indexed_from, selected_rows, write_compiled};

/// Only known generated paths are excluded from authored inventory. Never follow a link.
pub(crate) fn derived(relative: &Path) -> bool {
    let p: Vec<_> = relative.components().collect();
    (p.len() >= 2
        && p[0].as_os_str() == ".sifttext"
        && ["outline-stage", "outlines"]
            .iter()
            .any(|s| p[1].as_os_str() == *s))
        || (p.len() == 3
            && p[0].as_os_str() == "nodes"
            && [
                "outline.lean",
                "outline.full.lean",
                "outline.lean.meta.json",
                "outline.full.lean.meta.json",
            ]
            .iter()
            .any(|s| p[2].as_os_str() == *s))
}

pub(crate) fn safe_derived(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path)?;
    if m.is_dir() {
        for p in crate::entries(path)? {
            safe_derived(&p)?;
        }
        Ok(())
    } else {
        require(m.is_file() && m.nlink() == 1, "unsafe generated entry")
    }
}
