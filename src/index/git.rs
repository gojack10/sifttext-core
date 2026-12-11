//! Git owns discovery. SQLite retains immutable object inputs; only dirty paths need native reads.
use crate::{Result, require};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{collections::{BTreeMap, BTreeSet}, ffi::OsStr, fs::{self, OpenOptions}, io::Read,
    os::unix::{ffi::OsStrExt, fs::{MetadataExt, OpenOptionsExt}}, path::{Path, PathBuf}};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Native {
    dev: u64, ino: u64, size: u64, mtime: (i64, i64), ctime: (i64, i64),
}
impl Native {
    fn new(m: &fs::Metadata) -> Self {
        Self { dev: m.dev(), ino: m.ino(), size: m.len(),
            mtime: (m.mtime(), m.mtime_nsec()), ctime: (m.ctime(), m.ctime_nsec()) }
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Source {
    pub kind: u8,
    pub size: u64,
    pub target: Option<PathBuf>,
    pub blob: Option<String>,
    native: Option<Native>,
}
impl Source {
    pub(super) fn directory() -> Self {
        Self { kind: 0, size: 0, target: None, blob: None, native: None }
    }
    pub fn encode(&self) -> Result<Vec<u8>> {
        // Keep the kind prefix used by the existing SQL relationship projection.
        let mut bytes = vec![1, self.kind];
        bytes.extend(serde_json::to_vec(self)?);
        Ok(bytes)
    }
    pub fn decode(bytes: &[u8]) -> Result<Self> {
        let source: Self = serde_json::from_slice(bytes.get(2..).ok_or("invalid source signature")?)?;
        require(bytes.get(..2) == Some([1, source.kind].as_slice()), "invalid source kind")?;
        Ok(source)
    }
    pub(super) fn from_git(path: &Path, kind: u8, blob: String, size: u64) -> Result<Self> {
        require(valid_oid(&blob) && size <= crate::migration_size::input_limit(path) as u64, "unsafe Git source object")?;
        let source = Self { kind, size, target: link_target(path, kind)?, blob: Some(blob), native: None };
        validate(path, &source)?;
        Ok(source)
    }
}
fn valid_oid(oid: &str) -> bool {
    matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn link_target(path: &Path, kind: u8) -> Result<Option<PathBuf>> {
    if kind != 2 { return Ok(None) }
    let text = path.to_str().ok_or("non-UTF-8 source path")?;
    let id = path.file_name().and_then(|p| p.to_str()).ok_or("missing relationship UUID")?;
    Ok(Some(PathBuf::from(if text.starts_with("trees/") {
        format!("../nodes/{id}")
    } else { format!("../../{id}") })))
}
fn validate(path: &Path, source: &Source) -> Result<()> {
    let text = path.to_str().ok_or("non-UTF-8 source path")?;
    let parts: Vec<_> = text.split('/').collect();
    let valid = match parts.as_slice() {
        ["nodes" | "trees"] => source.kind == 0,
        ["nodes" | "trees", ".keep"] => source.kind == 1 && source.size == 0,
        ["nodes", id] if crate::uuid(id) => source.kind == 0,
        ["nodes", id, "children"] if crate::uuid(id) => source.kind == 0,
        ["nodes", id, "node.md" | "children.order"] if crate::uuid(id) => source.kind == 1,
        ["nodes", id, "children", ".keep"] if crate::uuid(id) => source.kind == 1 && source.size == 0,
        ["nodes", id, "children", child] if crate::uuid(id) && crate::uuid(child) => source.kind == 2,
        ["trees", id] if crate::uuid(id) => source.kind == 2,
        _ => false,
    };
    require(valid && source.target == link_target(path, source.kind)?,
        &format!("unsafe authored path: {}", path.display()))
}
fn fingerprint(root: &Path, relative: &Path) -> Result<Option<Source>> {
    crate::real_dir(root)?;
    let mut path = root.to_owned();
    let parts: Vec<_> = relative.components().collect();
    for (i, part) in parts.iter().enumerate() {
        require(matches!(part, std::path::Component::Normal(_)), "unsafe authored path")?;
        path.push(part);
        let m = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if i + 1 < parts.len() {
            require(m.is_dir(), "unsafe authored parent")?;
            continue;
        }
        let kind = if m.is_file() { 1 } else if m.file_type().is_symlink() { 2 } else { return Err("unsafe authored entry".into()) };
        require(m.len() <= crate::migration_size::input_limit(relative) as u64 && (kind != 1 || m.nlink() == 1), "unsafe or oversized authored file")?;
        let source = Source { kind, size: m.len(), blob: None, native: Some(Native::new(&m)),
            target: (kind == 2).then(|| fs::read_link(&path)).transpose()? };
        validate(relative, &source)?;
        return Ok(Some(source));
    }
    Err("empty authored path".into())
}
fn output(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    checked_output(crate::local::reader_command(root, args))
}
fn checked_output(command: std::process::Command) -> Result<Vec<u8>> {
    let output = crate::checked_publication::run_command(command)?;
    require(output.status.success(), &format!("Git change discovery failed: {}", String::from_utf8_lossy(&output.stderr)))?;
    Ok(output.stdout)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Checkpoint {
    Never,
    IfMissing,
    Always,
}

pub(super) fn attested_clean_main() -> Option<String> {
    let value = std::env::var("SIFTTEXT_ASSUME_CLEAN_MAIN").ok()?;
    (value.len() == 40
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(value)
}

fn index_path(root: &Path) -> Option<PathBuf> {
    let dotgit = root.join(".git");
    let meta = fs::symlink_metadata(&dotgit).ok()?;
    if meta.is_dir() {
        return Some(dotgit.join("index"));
    }
    if meta.is_file() {
        let text = fs::read_to_string(&dotgit).ok()?;
        let dir = text.trim().strip_prefix("gitdir:")?.trim();
        let path = Path::new(dir);
        return Some(if path.is_absolute() {
            path.join("index")
        } else {
            root.join(path).join("index")
        });
    }
    None
}

pub fn git_index_has_untracked_cache(data: &[u8]) -> bool {
    if data.len() < 32 || &data[..4] != b"DIRC" {
        return true;
    }
    let version = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    if !matches!(version, 2..=4) {
        return true;
    }
    let entries = u32::from_be_bytes([data[8], data[9], data[10], data[11]]) as usize;
    let mut pos = 12usize;
    for _ in 0..entries {
        if pos + 62 > data.len() {
            return true;
        }
        let flags = u16::from_be_bytes([data[pos + 60], data[pos + 61]]);
        let extended = version >= 3 && (flags & 0x4000) != 0;
        let mut cursor = pos + if extended { 64 } else { 62 };
        if cursor > data.len() {
            return true;
        }
        if version == 4 {
            while cursor < data.len() {
                let byte = data[cursor];
                cursor += 1;
                if byte & 0x80 == 0 {
                    break;
                }
            }
            let Some(nul) = data.get(cursor..).and_then(|s| s.iter().position(|&b| b == 0)) else {
                return true;
            };
            pos = cursor + nul + 1;
        } else {
            let Some(nul) = data.get(cursor..).and_then(|s| s.iter().position(|&b| b == 0)) else {
                return true;
            };
            let entry_len = (cursor - pos) + nul + 1;
            let pad = (8 - (entry_len % 8)) % 8;
            pos = match pos.checked_add(entry_len).and_then(|p| p.checked_add(pad)) {
                Some(next) => next,
                None => return true,
            };
        }
    }
    let limit = data.len().saturating_sub(20);
    while pos + 8 <= limit {
        let sig = &data[pos..pos + 4];
        let len =
            u32::from_be_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]])
                as usize;
        if sig == b"UNTR" {
            return true;
        }
        let Some(next) = pos.checked_add(8).and_then(|p| p.checked_add(len)) else {
            return true;
        };
        if next > data.len() {
            return true;
        }
        pos = next;
    }
    false
}

pub(super) fn index_has_untracked_cache(root: &Path) -> bool {
    let Some(path) = index_path(root) else {
        return true;
    };
    let Ok(data) = fs::read(path) else {
        return true;
    };
    git_index_has_untracked_cache(&data)
}

pub(super) fn native_monitor_enabled(root: &Path) -> bool {
    cfg!(target_os = "macos")
        && fs::symlink_metadata(root.join(".git")).is_ok_and(|entry| entry.is_dir())
        && crate::local::reader_git(root, &["config", "--local", "--no-includes", "--get-all", "core.fsmonitor"])
            .is_ok_and(|value| value == "true")
}

fn discovery_command(root: &Path, monitor: Option<bool>) -> std::process::Command {
    let mut command = crate::local::reader_command(root, &[]);
    if let Some(running) = monitor {
        command.args(["-c", if running { "core.fsmonitor=true" } else { "core.fsmonitor=false" }]);
    }
    command
}

fn cached_changed_paths(root: &Path, monitor: Option<bool>, save_checkpoint: bool) -> Result<Vec<u8>> {
    let mut command = discovery_command(root, monitor);
    if save_checkpoint {
        command.env("GIT_OPTIONAL_LOCKS", "1");
    }
    // Git only reuses its untracked cache with whole-worktree status in normal mode.
    command.args(["-c", "core.untrackedCache=true", "status", "--porcelain=v1", "-z",
        "--untracked-files=normal", "--no-renames"]);
    let status = checked_output(command)?;
    let mut scoped = Vec::new();
    let mut untracked = Vec::new();
    let mut directories = Vec::new();
    for record in status.split(|byte| *byte == 0).filter(|record| !record.is_empty()) {
        require(record.len() > 3 && record[2] == b' ', "malformed Git status")?;
        let path = &record[3..];
        if !(path == b"nodes" || path == b"trees" || path.starts_with(b"nodes/") || path.starts_with(b"trees/")) {
            continue;
        }
        if record.starts_with(b"?? ") {
            if path.ends_with(b"/") {
                directories.push(OsStr::from_bytes(path));
            } else {
                untracked.push(path);
            }
        } else {
            scoped.extend_from_slice(record);
            scoped.push(0);
        }
    }
    // Expand only the directories Git collapsed, with the same ignore rules as status.
    let expanded = if directories.is_empty() {
        Vec::new()
    } else {
        let mut command = discovery_command(root, monitor);
        command.args(["--literal-pathspecs", "ls-files", "--others", "--exclude-standard", "-z", "--"])
            .args(directories);
        checked_output(command)?
    };
    untracked.extend(expanded.split(|byte| *byte == 0).filter(|path| !path.is_empty()));
    // Match the scoped porcelain order used in the snapshot identity.
    untracked.sort_unstable();
    untracked.dedup();
    for path in untracked {
        scoped.extend_from_slice(b"?? ");
        scoped.extend_from_slice(path);
        scoped.push(0);
    }
    Ok(scoped)
}

fn changed_paths(root: &Path, native_monitor: bool, checkpoint: Checkpoint) -> Result<Vec<u8>> {
    // An inactive built-in monitor would start a daemon from inside status.
    let running = native_monitor && crate::local::reader_git(root, &["fsmonitor--daemon", "status"]).is_ok();
    let monitor = native_monitor.then_some(running);
    // Persist Git's untracked cache on Linux and macOS without requiring fsmonitor.
    let save_checkpoint = match checkpoint {
        Checkpoint::Always => true,
        Checkpoint::IfMissing => !index_has_untracked_cache(root),
        Checkpoint::Never => false,
    };
    let error = match cached_changed_paths(root, monitor, save_checkpoint) {
        Ok(status) => return Ok(status),
        Err(error) => error,
    };
    let timed_out = crate::checked_publication::failure_kind(error.as_ref()) == "timeout";
    if timed_out && !running {
        return Err(error);
    }
    // A failed directory expansion can be collected in one scoped scan. After
    // a native monitor timeout, use the same scan with that daemon disabled.
    let mut command = discovery_command(root, if timed_out { Some(false) } else { monitor });
    command.args(["-c", "core.untrackedCache=true", "status", "--porcelain=v1", "-z",
        "--untracked-files=all", "--no-renames", "--", "nodes", "trees"]);
    checked_output(command)
}

fn is_exact_head_bytes(bytes: &[u8], expected_head: &str) -> bool {
    bytes.len() == expected_head.len() + 1
        && bytes.starts_with(expected_head.as_bytes())
        && bytes[expected_head.len()] == b'\n'
}

fn attested_head_matches(root: &Path, expected_head: &str) -> bool {
    let dotgit = root.join(".git");
    if !fs::symlink_metadata(&dotgit).is_ok_and(|entry| entry.is_dir())
        || dotgit.join("commondir").exists()
        || dotgit.join("reftable").exists()
    {
        return false;
    }
    let Ok(head) = crate::read_regular(&dotgit.join("HEAD")) else {
        return false;
    };
    if is_exact_head_bytes(&head, expected_head) {
        return true;
    }
    let Ok(text) = std::str::from_utf8(&head) else {
        return false;
    };
    let Some(ref_name) = text.strip_prefix("ref: ").and_then(|s| s.strip_suffix('\n')) else {
        return false;
    };
    if !ref_name.starts_with("refs/heads/") || ref_name.contains('\0') {
        return false;
    }
    let parts: Vec<_> = ref_name.split('/').collect();
    if parts.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
        return false;
    }
    let mut path = dotgit;
    for dir in &parts[..parts.len() - 1] {
        path.push(dir);
        if crate::real_dir(&path).is_err() {
            return false;
        }
    }
    path.push(parts[parts.len() - 1]);
    crate::read_regular(&path).is_ok_and(|bytes| is_exact_head_bytes(&bytes, expected_head))
}

pub(super) struct Snapshot {
    pub identity: String,
    pub repo: PathBuf,
    head: Option<String>,
    tree: String,
    changes: BTreeMap<PathBuf, Option<Source>>,
    native_monitor: Option<bool>,
    attested_head: Option<String>,
    attested_direct: bool,
}
impl Snapshot {
    /// Zero-subprocess fast path for a main checkout (detached or loose branch
    /// ref) whose Git HEAD file matches `expected_head` and whose prepared
    /// `index.sqlite` already records that exact clean commit and tree. Any
    /// mismatch (including packed refs or linked worktrees) returns `Ok(None)`
    /// so the caller falls back to Git resolution and, if needed, full status.
    pub fn try_attested_head(
        root: &Path,
        expected_head: &str,
        connection: &Connection,
    ) -> Result<Option<Self>> {
        if !attested_head_matches(root, expected_head) {
            return Ok(None);
        }
        let has_meta: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='metadata')",
            [],
            |r| r.get(0),
        )?;
        if !has_meta {
            return Ok(None);
        }
        let read_meta = |key: &str| -> Result<Option<String>> {
            Ok(connection
                .query_row("SELECT value FROM metadata WHERE key=?1", [key], |r| r.get(0))
                .optional()?)
        };
        if read_meta("git_head")?.as_deref() != Some(expected_head) {
            return Ok(None);
        }
        let Some(tree) = read_meta("git_tree")?.filter(|t| valid_oid(t)) else {
            return Ok(None);
        };
        let identity = crate::sha256(tree.as_bytes());
        if read_meta("git_working")?.as_deref() != Some(identity.as_str()) {
            return Ok(None);
        }
        if !attested_head_matches(root, expected_head) {
            return Ok(None);
        }
        Ok(Some(Self {
            identity,
            repo: root.to_owned(),
            head: Some(expected_head.to_owned()),
            tree,
            changes: BTreeMap::new(),
            native_monitor: None,
            attested_head: Some(expected_head.to_owned()),
            attested_direct: true,
        }))
    }

    pub fn read(root: &Path, checkpoint: Checkpoint, attested_clean: Option<&str>) -> Result<Self> {
        Self::read_with_monitor(root, None, checkpoint, attested_clean)
    }

    fn read_with_monitor(
        root: &Path,
        known_monitor: Option<bool>,
        checkpoint: Checkpoint,
        attested_clean: Option<&str>,
    ) -> Result<Self> {
        let discovery = crate::local::reader_git(root, &["rev-parse", "--show-toplevel", "HEAD", "HEAD^{tree}"])?;
        let mut lines = discovery.lines();
        let top = lines.next().ok_or("missing Git source root")?;
        let head = lines.next().ok_or("missing Git HEAD identity")?;
        let tree = lines.next().ok_or("missing Git tree identity")?;
        require(lines.next().is_none(), "malformed Git source root")?;
        require(fs::canonicalize(top)? == root, "knowledge view must be its Git root")?;
        require(valid_oid(head), "invalid Git HEAD identity")?;
        require(valid_oid(tree), "invalid Git tree identity")?;
        let head = head.to_owned();
        let tree = tree.to_owned();
        // Only a main checkout (own .git directory, never a linked draft worktree)
        // may use the opt-in attested-clean fast path.
        let allow_attested = attested_clean.is_some()
            && fs::symlink_metadata(root.join(".git")).is_ok_and(|entry| entry.is_dir());
        let attested_head = allow_attested
            .then_some(head.as_str())
            .filter(|actual| attested_clean == Some(*actual))
            .map(str::to_owned);
        // The guest publisher sealed this detached source *and its Git directory*
        // on the read-only work disk. The receipt is private to that mount epoch;
        // it cannot be reused after thaw or by an ordinary working-tree query.
        let epoch = crate::node_links::sealed_workspace(root)
            .then(|| Path::new(crate::node_links::EPOCH).join("clean-tree"));
        let known_sealed = epoch.as_ref().is_some_and(|p| fs::read_to_string(p).ok().as_ref() == Some(&tree));
        let (status, native_monitor) = if attested_head.is_some() || known_sealed {
            (Vec::new(), known_monitor)
        } else {
            let native_monitor = known_monitor.unwrap_or_else(|| native_monitor_enabled(root));
            (changed_paths(root, native_monitor, checkpoint)?, Some(native_monitor))
        };
        let mut changes = BTreeMap::new();
        let mut hash = Sha256::new();
        hash.update(tree.as_bytes());
        for record in status.split(|b| *b == 0).filter(|r| !r.is_empty()) {
            require(record.len() > 3 && record[2] == b' ', "malformed Git status")?;
            require(!record[..2].iter().any(|b| matches!(b, b'U' | b'R' | b'C'))
                && &record[..2] != b"AA" && &record[..2] != b"DD", "unmerged Git working inputs")?;
            let path = PathBuf::from(std::str::from_utf8(&record[3..])?);
            if !crate::coherent_capture::authored_path(&path) && path != Path::new("nodes") { continue }
            let source = match fingerprint(root, &path)? {
                Some(source) => Some(source),
                None if !record[..2].contains(&b'D') => skipped_source(root, &path)?,
                None => None,
            };
            hash.update((record.len() as u64).to_le_bytes());
            hash.update(record);
            if let Some(source) = &source { hash.update(source.encode()?); }
            changes.insert(path, source);
        }
        // A concurrent checkout is a retry, not a different baseline for this capture.
        // Attested-clean reads resolved HEAD and HEAD^{tree} atomically without an
        // intervening status scan and re-verify HEAD after the query in unchanged().
        if attested_head.is_none() {
            let after = crate::local::reader_git(root, &["rev-parse", "HEAD", "HEAD^{tree}"])?;
            let mut after_lines = after.lines();
            let (Some(after_head), Some(after_tree), None) =
                (after_lines.next(), after_lines.next(), after_lines.next())
            else {
                return Err(super::Refusal::changed_source().into());
            };
            if after_head != head || after_tree != tree {
                return Err(super::Refusal::changed_source().into());
            }
        }
        Ok(Self {
            identity: format!("{:x}", hash.finalize()),
            repo: root.to_owned(),
            head: Some(head),
            tree,
            changes,
            native_monitor,
            attested_head,
            attested_direct: false,
        })
    }
    pub(super) fn is_attested_clean(&self) -> bool {
        self.attested_head.is_some()
    }
    pub(super) fn clean_head(&self) -> Option<&str> {
        self.changes.is_empty().then_some(self.head.as_deref()).flatten()
    }
    pub(super) fn clean_tree(&self) -> Option<&str> {
        self.changes.is_empty().then_some(self.tree.as_str())
    }
    pub fn accepted_version<'a>(&self, accepted: Option<(&str, &'a str)>) -> Option<&'a str> {
        accepted.filter(|(tree, _)| *tree == self.tree && self.changes.is_empty())
            .map(|(_, version)| version)
    }
    pub fn unchanged(&self) -> Result<bool> {
        if let Some(expected_head) = &self.attested_head {
            if self.attested_direct {
                return Ok(attested_head_matches(&self.repo, expected_head));
            }
            let discovery = match crate::local::reader_git(&self.repo, &["rev-parse", "HEAD", "HEAD^{tree}"]) {
                Ok(discovery) => discovery,
                Err(_) => return Ok(false),
            };
            let mut lines = discovery.lines();
            let (Some(head), Some(tree), None) = (lines.next(), lines.next(), lines.next()) else {
                return Ok(false);
            };
            return Ok(head == expected_head && tree == self.tree);
        }
        match Self::read_with_monitor(&self.repo, self.native_monitor, Checkpoint::Never, None) {
            Ok(after) => Ok(after.identity == self.identity),
            Err(error) if super::Refusal::is_changed_source(error.as_ref()) => Ok(false),
            Err(error) => Err(error),
        }
    }
    pub fn stage(&self, connection: &mut Connection, root: &Path, indexed_working: Option<&str>) -> Result<bool> {
        let started = std::time::Instant::now();
        connection.execute_batch(GIT_SCHEMA)?;
        // Cold staging can contain many identical blobs whose hashes are all
        // still unknown. Index only known hashes so each miss does not rescan
        // those rows; the covering key also avoids fetching their source data.
        let previous: Option<String> = connection.query_row("SELECT value FROM metadata WHERE key='git_tree'", [], |r| r.get(0)).optional()?;
        let mut owners = None;
        if previous.as_deref() != Some(&self.tree) {
            let tx = connection.transaction()?;
            let mut objects = Objects::new(root);
            if let Some(previous) = previous.as_deref().filter(|p| valid_oid(p)) {
                let delta = output(root, &["diff-tree", "-r", "--no-renames", "--name-only", "-z", previous, &self.tree, "--", "nodes", "trees"])?;
                let paths = delta.split(|b| *b == 0).filter(|p| !p.is_empty())
                    .map(std::str::from_utf8).collect::<std::result::Result<Vec<_>, _>>()?;
                if indexed_working.is_some_and(|identity| identity == crate::sha256(previous.as_bytes())) {
                    let mut affected = paths.iter().filter_map(|path| {
                        let (id, _) = path.strip_prefix("nodes/")?.split_once('/')?;
                        crate::uuid(id).then(|| id.to_owned())
                    }).collect();
                    include_parents(&tx, &mut affected)?;
                    owners = Some(affected);
                }
                for path in &paths {
                    tx.execute("DELETE FROM git_sources WHERE path=?1", [path])?;
                }
                for paths in paths.chunks(128) {
                    let mut args = vec!["--literal-pathspecs", "ls-tree", "-l", "-z", &self.tree, "--"];
                    args.extend(paths.iter().copied());
                    let listing = output(root, &args)?;
                    for record in listing.split(|b| *b == 0).filter(|r| !r.is_empty()) {
                        let (header, path) = std::str::from_utf8(record)?.split_once('\t').ok_or("malformed Git tree entry")?;
                        if !crate::coherent_capture::authored_path(Path::new(path)) { continue }
                        let words: Vec<_> = header.split_ascii_whitespace().collect();
                        require(words.len() == 4 && words[1] == "blob", "unsupported Git source entry")?;
                        let kind = match words[0] { "100644" => 1, "120000" => 2, _ => return Err("unsupported Git source mode".into()) };
                        let source = Source::from_git(Path::new(path), kind, words[2].to_owned(), words[3].parse()?)?;
                        insert_git(&tx, &mut objects, path, &source)?;
                    }
                }
            } else {
                tx.execute("DELETE FROM git_sources", [])?;
                let ledger = crate::git_snapshot::GitReader::inventory(root, &self.tree)?;
                let mut query = ledger.connection.prepare("SELECT path,kind,oid,len FROM entries WHERE kind<>0 ORDER BY ordering")?;
                let mut rows = query.query([])?;
                while let Some(row) = rows.next()? {
                    let path: String = row.get(0)?;
                    let source = Source::from_git(Path::new(&path), row.get(1)?, row.get(2)?, u64::try_from(row.get::<_, i64>(3)?)?)?;
                    insert_git(&tx, &mut objects, &path, &source)?;
                }
            }
            tx.execute("INSERT INTO metadata VALUES('git_tree',?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [&self.tree])?;
            tx.commit()?;
        }
        let materialize = std::time::Instant::now();
        let tx = connection.transaction()?;
        let copied = if let Some(owners) = &owners {
            let mut copied = stage_prefix(&tx, "trees")? + stage_prefix(&tx, "nodes/.keep")?;
            for id in owners {
                copied += stage_prefix(&tx, &format!("nodes/{id}"))?;
            }
            copied
        } else {
            tx.execute("INSERT INTO expected_sources(path,signature,content_hash,ordering) SELECT path,signature,content_hash,replace(path,'/',char(0)) FROM git_sources", [])?
        };
        for (path, source) in &self.changes {
            let path = path.to_str().ok_or("non-UTF-8 authored path")?;
            tx.execute("DELETE FROM expected_sources WHERE path=?1", [path])?;
            if let Some(source) = source {
                tx.execute("INSERT INTO expected_sources(path,signature,ordering) VALUES (?1,?2,?3)", params![path, source.encode()?, path.replace('/', "\0")])?;
            }
        }
        // Git omits empty directories. The complete logical inventory has the
        // two root containers and the structural parents of every authored leaf.
        let directory = Source::directory().encode()?;
        tx.execute("INSERT OR IGNORE INTO expected_sources(path,signature,ordering) VALUES ('nodes',?1,'nodes'),('trees',?1,'trees')", [&directory])?;
        tx.execute("INSERT OR IGNORE INTO expected_sources(path,signature,ordering)
            SELECT substr(path,1,42),?1,replace(substr(path,1,42),'/',char(0)) FROM expected_sources
            WHERE path GLOB 'nodes/*/*'", [&directory])?;
        tx.execute("INSERT OR IGNORE INTO expected_sources(path,signature,ordering)
            SELECT substr(path,1,42)||'/children',?1,replace(substr(path,1,42)||'/children','/',char(0)) FROM expected_sources
            WHERE path GLOB 'nodes/*' AND length(path)=42", [&directory])?;
        tx.commit()?;
        let scoped = owners.is_some();
        if std::env::var_os("SIFTTEXT_RETRIEVAL_TRACE").is_some() {
            eprintln!(
                "index-source-stage git_us={} materialize_us={} copied_rows={copied} scoped={scoped}",
                materialize.duration_since(started).as_micros(), materialize.elapsed().as_micros(),
            );
        }
        Ok(scoped)
    }
}

pub(super) fn include_parents(connection: &Connection, owners: &mut BTreeSet<String>) -> Result<()> {
    let children: Vec<_> = owners.iter().cloned().collect();
    let mut parents = connection.prepare("SELECT source FROM child_links WHERE target=?1")?;
    for child in children {
        for parent in parents.query_map([child], |row| row.get::<_, String>(0))? {
            owners.insert(parent?);
        }
    }
    Ok(())
}

// The next ASCII byte after '/' bounds both the owner and its descendants.
fn stage_prefix(tx: &Transaction<'_>, prefix: &str) -> Result<usize> {
    let end = format!("{prefix}0");
    tx.execute(
        "INSERT INTO prior_source_paths SELECT path FROM sources WHERE path>=?1 AND path<?2",
        params![prefix, end],
    )?;
    Ok(tx.execute(
        "INSERT INTO expected_sources(path,signature,content_hash,ordering)
         SELECT path,signature,content_hash,replace(path,'/',char(0)) FROM git_sources
         WHERE path>=?1 AND path<?2",
        params![prefix, end],
    )?)
}

pub(super) const GIT_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS git_sources (
    path TEXT PRIMARY KEY, signature BLOB NOT NULL, content_hash TEXT, oid TEXT NOT NULL);
    CREATE INDEX IF NOT EXISTS git_sources_known_hash ON git_sources(oid,content_hash) WHERE content_hash IS NOT NULL;";

fn insert_git(connection: &Connection, objects: &mut Objects<'_>, path: &str, source: &Source) -> Result<()> {
    // Relationship targets are checked against object bytes, not inferred from names.
    let hash = if source.kind == 2 {
        let bytes = objects.bytes(source.blob.as_deref().ok_or("missing Git object")?, source.size)?;
        require(Some(bytes.as_slice()) == source.target.as_ref().map(|p| p.as_os_str().as_encoded_bytes()), "unsafe Git relationship target")?;
        Some(format!("{:x}", Sha256::digest(&bytes)))
    } else {
        connection.query_row("SELECT content_hash FROM git_sources WHERE oid=?1 AND content_hash IS NOT NULL LIMIT 1", [&source.blob], |r| r.get::<_, String>(0)).optional()?
    };
    connection.execute("INSERT INTO git_sources VALUES (?1,?2,?3,?4)", params![path, source.encode()?, hash, source.blob])?;
    Ok(())
}

// An omitted skip-worktree path inherits its index object, including a staged
// change. A normal missing tracked path remains an explicit working deletion.
fn skipped_source(root: &Path, path: &Path) -> Result<Option<Source>> {
    let path_text = path.to_str().ok_or("non-UTF-8 authored path")?;
    let entries = output(root, &["--literal-pathspecs", "ls-files", "-v", "--stage", "-z", "--", path_text])?;
    let Some(record) = entries.split(|b| *b == 0).find(|r| !r.is_empty()) else { return Ok(None) };
    if record.first() != Some(&b'S') { return Ok(None) }
    let text = std::str::from_utf8(record)?;
    let (header, actual) = text.split_once('\t').ok_or("malformed sparse index source")?;
    let fields: Vec<_> = header.split_ascii_whitespace().collect();
    require(fields.len() == 4 && fields[3] == "0" && actual == path_text && valid_oid(fields[2]), "invalid sparse index source")?;
    let kind = match fields[1] { "100644" => 1, "120000" => 2, _ => return Err("unsupported sparse source mode".into()) };
    let size = crate::local::reader_git(root, &["cat-file", "-s", fields[2]])?.parse()?;
    let source = Source::from_git(path, kind, fields[2].to_owned(), size)?;
    if kind == 2 {
        let bytes = Objects::new(root).bytes(fields[2], size)?;
        require(Some(bytes.as_slice()) == source.target.as_ref().map(|p| p.as_os_str().as_encoded_bytes()), "unsafe sparse relationship target")?;
    }
    Ok(Some(source))
}

pub(super) struct Objects<'a> { root: &'a Path, batch: Option<crate::git_snapshot::Batch> }
impl<'a> Objects<'a> {
    pub fn new(root: &'a Path) -> Self { Self { root, batch: None } }
    pub fn bytes(&mut self, oid: &str, size: u64) -> Result<Vec<u8>> {
        if self.batch.is_none() { self.batch = Some(crate::git_snapshot::Batch::new(self.root)?); }
        self.batch.as_mut().ok_or("missing Git object reader")?.bytes(oid, size)
    }
    pub fn source_bytes(&mut self, path: &Path, source: &Source) -> Result<Vec<u8>> {
        if let Some(blob) = &source.blob { return self.bytes(blob, source.size) }
        require(fingerprint(self.root, path)?.as_ref() == Some(source), "changed source identity")?;
        let mut file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(self.root.join(path))?;
        require(file.metadata()?.is_file() && source.native.as_ref() == Some(&Native::new(&file.metadata()?)), "changed source identity")?;
        let mut bytes = Vec::new();
        file.by_ref().take(crate::migration_size::input_limit(path) as u64 + 1).read_to_end(&mut bytes)?;
        require(bytes.len() as u64 == source.size && source.native.as_ref() == Some(&Native::new(&file.metadata()?))
            && fingerprint(self.root, path)?.as_ref() == Some(source), "changed authored bytes")?;
        Ok(bytes)
    }
}
