//! Rebuildable per-working-view SQLite. Authored files remain the only source.
mod current;
mod git;
pub(crate) mod residue;
pub(crate) use current::{cached, refresh_current, retire_host_index, with_current, with_current_read_only};
use crate::{Policy, Result, sha256};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

/// Fixed failure identity with optional safe native path/field context.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct Refusal {
    pub stage: &'static str,
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<crate::source_error::SourceError>,
}
impl Refusal {
    pub(crate) fn changed_source() -> Self {
        Self { stage: "source_freshness", kind: "source_changed", problem: None }
    }
    pub(crate) fn is_changed_source(error: &(dyn std::error::Error + 'static)) -> bool {
        error.downcast_ref::<Self>().is_some_and(|e|
            e.stage == "source_freshness" && e.kind == "source_changed")
    }
    pub fn from_error(stage: &'static str, error: &(dyn std::error::Error + 'static)) -> Self {
        let kind = error_kind(error);
        Self {
            stage,
            kind: if kind == "rejected" { "unknown" } else { kind },
            problem: error
                .downcast_ref::<crate::source_error::SourceError>()
                .cloned(),
        }
    }
}
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "retrieval refused ({}: {})", self.stage, self.kind)?;
        if let Some(problem) = &self.problem {
            write!(f, ": {problem}")?;
        }
        if self.kind == "source_changed" {
            write!(f, ". Retry after concurrent publication or editing finishes.")?;
        }
        Ok(())
    }
}
impl std::error::Error for Refusal {}

// Retrieval classification is restricted to typed errors and fixed identities.
fn error_kind(error: &(dyn std::error::Error + 'static)) -> &'static str {
    if let Some(refusal) = error.downcast_ref::<Refusal>() {
        return refusal.kind;
    }
    if let Some(problem) = error.downcast_ref::<crate::source_error::SourceError>() {
        return problem.kind;
    }
    if error.is::<serde_json::Error>() {
        return "invalid_request";
    }
    if let Some(error) = error.downcast_ref::<std::io::Error>() {
        return match error.kind() {
            std::io::ErrorKind::NotFound => "not_found",
            std::io::ErrorKind::PermissionDenied => "permission_denied",
            std::io::ErrorKind::StorageFull
            | std::io::ErrorKind::FileTooLarge
            | std::io::ErrorKind::OutOfMemory => "resource_exhausted",
            std::io::ErrorKind::TimedOut => "timeout",
            std::io::ErrorKind::WouldBlock => "busy",
            _ => "io",
        };
    }
    if let Some(rusqlite::Error::SqliteFailure(error, _)) = error.downcast_ref() {
        return match error.code {
            rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => "busy",
            rusqlite::ErrorCode::DiskFull
            | rusqlite::ErrorCode::OutOfMemory
            | rusqlite::ErrorCode::TooBig => "resource_exhausted",
            rusqlite::ErrorCode::PermissionDenied | rusqlite::ErrorCode::ReadOnly => {
                "permission_denied"
            }
            _ => "sqlite",
        };
    }
    let text = error.to_string();
    if text.starts_with(crate::CANDIDATE_CHANGED_PREFIX) {
        return "runtime_changed";
    }
    match text.as_str() {
        "policy process timed out" => "timeout",
        "oversized request"
        | "oversized search"
        | "oversized node file"
        | "oversized authored file"
        | "policy process output exceeds limit" => "resource_exhausted",
        "unsafe or oversized authored file" => "unsafe_or_oversized_source",
        "policy process exited nonzero" => "helper_failed",
        "unexpected policy stderr" | "malformed checked graph verdict" => "helper_invalid_output",
        "checked graph rejected or malformed verdict" => "invalid_source",
        "changed source identity"
        | "changed base identity"
        | "changed base bytes"
        | "changed authored bytes" => "source_changed",
        "candidate file set changed; rebuild and recheck" => "runtime_changed",
        _ => "rejected",
    }
}

fn processing_identity() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        sha256(
            concat!(
                "sifttext-index/1;o200k_base;tiktoken-rs/0.6.0;",
                include_str!("lib.rs"),
                include_str!("coherent_capture.rs"),
                include_str!("index.rs"),
                include_str!("index/current.rs"),
                include_str!("index/fresh.rs"),
                include_str!("index/generation.rs"),
                include_str!("index/page_image.rs"),
                include_str!("index/inode_source.rs"),
                include_str!("index/posting_segment.rs"),
                include_str!("node_links.rs"),
                include_str!("ordering.rs"),
                include_str!("index/git.rs"),
                include_str!("git_snapshot.rs"),
                include_str!("index/residue.rs"),
                include_str!("source_version.rs"),
                include_str!("status.rs"),
                include_str!("search.rs"),
                include_str!("search_document.rs"),
                include_str!("token_metadata.rs"),
                include_str!("token_count.rs"),
                include_str!("vendor/leviathan/search.rs"),
                include_str!("vendor/leviathan/query_text.rs"),
                include_str!("vendor/leviathan/relevance.rs"),
                include_str!("vendor/leviathan/card.rs"),
                include_str!("vendor/leviathan/snippet.rs"),
                include_str!("../Cargo.lock")
            )
            .as_bytes(),
        )
    })
}

fn project_body(row: &Value) -> Result<String> {
    Ok(
        crate::search_document::project(crate::search_document::Fields {
            name: row["name"].as_str().ok_or("missing name")?,
            micro_summary: row["micro_summary"].as_str().ok_or("missing summary")?,
            scope: row["scope"].as_str().unwrap_or(""),
            content: row["content"].as_str().ok_or("missing content")?,
        })?
        .body,
    )
}

type Identity = (u64, u64, i64, i64);
fn identity(path: &Path) -> Result<Identity> {
    let m = fs::symlink_metadata(path)?;
    Ok((m.dev(), m.ino(), m.ctime(), m.ctime_nsec()))
}

/// Prepare a working view during creation, installation or an explicit index operation.
/// Ordinary reads only refresh Git-detected edits against an already compatible cache.
pub(crate) fn prepare(policy: &Policy, path: &Path, donor: Option<&Path>) -> Result<Value> {
    let (version, nodes) = current::prepare(policy, path, donor)?;
    crate::scratch::retire_legacy_facts(path);
    if let Ok(home) = fs::canonicalize(path) {
        let common = home.join(".git");
        if fs::symlink_metadata(&common).is_ok_and(|entry| entry.is_dir()) {
            if let Err(error) = crate::scratch::retire_repository_worktrees(&home) {
                eprintln!("Draft expiry deferred for {}: {error}", home.display());
            }
            if let Err(error) = crate::retire_graph_markers(&common) {
                eprintln!("Old graph markers retained in {}: {error}", home.display());
            }
            if let Err(error) = crate::hosted_checks::retire_node_results(&common) {
                eprintln!("Duplicate check receipts retained in {}: {error}", home.display());
            }
            if let Err(error) = crate::local::compact_completed_journals(&common) {
                eprintln!("Completed save journal cleanup deferred in {}: {error}", home.display());
            }
            crate::local::maintain_git(&home);
        }
    }
    Ok(serde_json::json!({"status":"current", "version":version, "nodes":nodes}))
}

pub(crate) fn prepare_node_links(path: &Path) -> Result<()> {
    current::prepare_node_links(path)
}

pub(crate) fn invalidate_node_links(path: &Path) -> Result<()> {
    current::invalidate_node_links(path)
}

/// Explicitly repair generated outputs after loss or damage; authored knowledge is unchanged.
pub fn repair(policy: &Policy, path: &Path) -> Result<Value> {
    let (version, nodes) = current::repair(policy, path)?;
    Ok(serde_json::json!({"status":"current", "version":version, "nodes":nodes}))
}

pub fn outline_with_limit(
    policy: &Policy, path: &Path, id: &str, coverage: crate::outline_rows::Coverage, limit: Option<usize>,
) -> Result<crate::outlines::Outline> {
    Ok(with_current_read_only(policy, path, |tx, version| {
        crate::outlines::indexed_outline(tx, id, coverage, version, limit)
    })?.1)
}

// Check the root boundary before any derived write, without traversing live artifacts.
fn working_path(path: &Path) -> Result<PathBuf> {
    crate::real_dir(path)?;
    Ok(fs::canonicalize(path)?)
}
