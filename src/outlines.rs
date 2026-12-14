//! Indexed outline reads.
mod format;
mod indexed;
use crate::{Result, require};
use std::{fs, path::Path};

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

/// Project top-level tree roots from `trees/` directly in-process as an `id`/`name` LEAN table.
pub fn trees_table(policy: &crate::Policy, store: &Path) -> Result<String> {
    let mut ids = Vec::new();
    for entry in fs::read_dir(store.join("trees"))? {
        let entry = entry?;
        if !entry.file_type()?.is_symlink() {
            continue;
        }
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| "non-UTF-8 tree root name")?;
        require(crate::uuid(&name), "tree root entry must be a full node UUID")?;
        ids.push(name);
    }
    ids.sort();
    let (_, rows) = crate::index::with_current_read_only(policy, store, |tx, _| selected_rows(tx, &ids))?;
    let table_rows: Vec<Vec<serde_json::Value>> = rows
        .into_iter()
        .map(|row| vec![row["id"].clone(), row["name"].clone()])
        .collect();
    Ok(crate::lean_render::render_table("rows", &["id", "name"], &table_rows)?)
}

/// Result of an outline read with an optional output token limit.
pub enum Outline {
    Text(String),
    Suppressed(usize),
}
pub(crate) use indexed::{indexed_current, indexed_outline, refresh_indexed_from, selected_rows, write_compiled};
