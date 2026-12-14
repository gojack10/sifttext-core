use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Instant,
};

/// Return freed phase buffers to the OS before spawning another working set.
pub(crate) fn release_unused_memory() {
    #[cfg(target_os = "macos")]
    unsafe {
        unsafe extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut libc::c_void, goal: usize) -> usize;
        }
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe { libc::malloc_trim(0); }
}

// Per-command policy: fence only knobs that can transform authored bytes or run
// repository-supplied programs. Git keeps its own caches, stat handling and
// index threading.
pub(crate) const GIT_CONFIG_FENCES: [&str; 10] = [
    "-c", "core.autocrlf=false",
    "-c", "core.attributesFile=/dev/null",
    "-c", "core.filemode=true",
    "-c", "core.symlinks=true",
    "-c", "diff.external=",
];

pub mod account;
pub(crate) mod candidate_validation;
#[path = "vendor/leviathan/card.rs"]
pub(crate) mod card;
pub mod checked_publication;
mod checked_publication_attribution;
pub mod claude_chat;
pub mod openai_cloud_thread;
pub mod git;
pub(crate) mod git_snapshot;
pub mod hosted_checks;
pub mod hosted_drafter;
pub(crate) mod http;
pub mod node_links;
pub(crate) mod source_version;
pub mod index;
pub mod lean_render;
#[path = "vendor/leviathan/query_text.rs"]
pub(crate) mod leviathan_query;
#[path = "vendor/leviathan/search.rs"]
pub(crate) mod leviathan_search;
pub mod local;
pub(crate) mod skills;
pub mod native_kb;
pub mod outline_rows;
pub mod outlines;
pub mod ordering;
pub mod tree_render;
pub mod tree_selection;
pub mod sync_policy;
mod source_error;
#[path = "vendor/leviathan/relevance.rs"]
pub(crate) mod relevance;
pub mod search;
pub mod scratch;
pub(crate) mod search_document;
#[path = "vendor/leviathan/snippet.rs"]
pub(crate) mod snippet;
pub(crate) mod status;
pub mod token_count;
pub mod updates;

pub type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const LIMIT: usize = 1_048_576;
const BEND_NAT_MAX: u64 = (1u64 << 48) - 1;

fn reserved<T>(count: usize) -> Result<Vec<T>> {
    let mut values = Vec::new();
    values.try_reserve_exact(count)?;
    Ok(values)
}

fn require(ok: bool, message: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(message.into()) }
}

pub fn uuid(s: &str) -> bool {
    s.len() == 36
        && s.bytes().enumerate().all(|(i, c)| {
            if [8, 13, 18, 23].contains(&i) {
                c == b'-'
            } else {
                c.is_ascii_digit() || (b'a'..=b'f').contains(&c)
            }
        })
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Reference {
    pub target: String,
    pub reason: String,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Authored {
    pub id: String,
    pub name: String,
    pub micro_summary: String,
    pub content: String,
    pub see_also: Vec<Reference>,
}

// A deliberately small front matter grammar: one key and JSON value per line.
// Body and unknown metadata remain opaque bytes.
struct Markdown<'a> {
    authored: Authored,
    fields: BTreeMap<&'a str, &'a str>,
}

fn markdown(text: &str) -> Result<Markdown<'_>> {
    let mut lines = text.split_inclusive('\n');
    let first = lines.next().ok_or("missing Markdown metadata")?;
    require(
        first == "---\n" || first == "---\r\n",
        "missing Markdown opening fence",
    )?;
    let mut offset = first.len();
    let mut fields = BTreeMap::new();
    let mut body = None;
    for raw in lines {
        let line = raw
            .strip_suffix('\n')
            .ok_or("unterminated Markdown metadata")?;
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line == "---" {
            body = Some(&text[offset + raw.len()..]);
            break;
        }
        if !line.trim().is_empty() {
            let (key, value) = line.split_once(':').ok_or("malformed metadata line")?;
            let key = key.trim_matches([' ', '\t']);
            require(
                !key.is_empty()
                    && key.bytes().all(|c| {
                        c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-'
                    }),
                "malformed metadata key",
            )?;
            require(
                !["parent", "parents", "children"].contains(&key),
                "second authored hierarchy source",
            )?;
            let trimmed = value.trim_matches([' ', '\t']);
            // Validate even unknown metadata, but never reserialize it.
            let known = [
                "id",
                "name",
                "micro_summary",
                "see_also",
                "status",
                "scope",
                "warnings",
                "blocker",
                "deferred_reason",
                "discard_reason",
            ]
            .contains(&key)
            .then_some(key);
            source_error::context(
                serde_json::from_str::<serde_json::Value>(trimmed)
                    .map(|_| ())
                    .map_err(Into::into),
                Path::new("."),
                known,
            )?;
            source_error::context(
                require(
                    fields.insert(key, trimmed).is_none(),
                    "duplicate metadata key",
                ),
                Path::new("."),
                known,
            )?;
        }
        offset += raw.len();
    }
    fn field<'a, T: serde::Deserialize<'a>>(
        fields: &BTreeMap<&str, &'a str>,
        key: &str,
    ) -> Result<T> {
        source_error::context(
            (|| {
                Ok(serde_json::from_str(
                    fields
                        .get(key)
                        .copied()
                        .ok_or("missing required metadata")?,
                )?)
            })(),
            Path::new("."),
            Some(key),
        )
    }
    let authored = Authored {
        id: field(&fields, "id")?,
        name: field(&fields, "name")?,
        micro_summary: field(&fields, "micro_summary")?,
        see_also: field(&fields, "see_also")?,
        content: body.ok_or("missing Markdown closing fence")?.to_owned(),
    };
    Ok(Markdown {
        authored,
        fields,
    })
}

pub fn parse_markdown(text: &str) -> Result<Authored> {
    Ok(markdown(text)?.authored)
}

pub(crate) fn authored_path(p: &Path) -> bool {
    let parts: Vec<_> = p.components().collect();
    parts.first().is_some_and(|p| p.as_os_str() == "trees")
        || (parts.len() >= 2
            && parts[0].as_os_str() == "nodes"
            && (parts.len() == 2
                || ["node.md", "children"]
                    .iter()
                    .any(|n| parts[2].as_os_str() == *n)))
}

/// One Markdown grammar and intrinsic identity boundary for Git inputs.
pub(crate) fn node_markdown<'a>(bytes: &'a [u8], id: &str) -> Result<Markdown<'a>> {
    let file = PathBuf::from(format!("nodes/{id}/node.md"));
    let parsed = source_error::context(
        (|| markdown(std::str::from_utf8(bytes)?))(),
        &file,
        None,
    )?;
    let authored = &parsed.authored;
    candidate_validation::structural_guard(
        authored.id == id,
        Some(id),
        Some(&authored.id),
        "src/lib.rs:Store.read_view/node_uuid_identity",
        "duplicate/mismatched node UUID",
    )?;
    for (field, value) in [
        ("name", &authored.name),
        ("micro_summary", &authored.micro_summary),
    ] {
        source_error::context(
            require(!value.trim().is_empty(), "blank node name/micro-summary"),
            &file,
            Some(field),
        )?;
    }
    for reference in &authored.see_also {
        source_error::context(
            require(uuid(&reference.target), "reference target is not a UUID"),
            &file,
            Some("see_also.target"),
        )?;
        source_error::context(
            require(
                !reference.reason.trim().is_empty(),
                "blank relationship reason",
            ),
            &file,
            Some("see_also.reason"),
        )?;
    }
    Ok(parsed)
}

fn real_dir(path: &Path) -> Result<()> {
    require(
        fs::symlink_metadata(path)?.is_dir(),
        &format!("not a real directory: {}", path.display()),
    )
}

// Only absence means an empty child list; existing redirected or unreadable
// paths must still fail at the filesystem boundary.
fn optional_dir(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            require(metadata.is_dir(), &format!("not a real directory: {}", path.display()))?;
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn entries(path: &Path) -> Result<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for entry in fs::read_dir(path)? {
        paths.try_reserve(1)?;
        paths.push(entry?.path());
    }
    paths.sort();
    Ok(paths)
}

fn read_regular(path: &Path) -> Result<Vec<u8>> {
    let meta = fs::symlink_metadata(path)?;
    require(
        meta.is_file() && meta.len() <= LIMIT as u64,
        "unsafe or oversized authored file",
    )?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        require(meta.nlink() == 1, "hard-linked authored file")?;
    }
    let bytes = fs::read(path)?;
    require(bytes.len() <= LIMIT, "oversized authored file")?;
    Ok(bytes)
}

fn name(path: &Path) -> Result<String> {
    Ok(path
        .file_name()
        .ok_or("missing filename")?
        .to_str()
        .ok_or("non-UTF-8 path")?
        .to_owned())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WireNode {
    id: usize,
    payload: usize,
    children: Vec<usize>,
    refs: Vec<(usize, usize)>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Graph {
    assets: usize,
    roots: Vec<usize>,
    nodes: Vec<WireNode>,
}

// Hash the exact normalized shape sent to the same compiled full validator.
fn graph_validation_key(graph: &Graph, policy: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(b"sifttext-valid-graph-v1\0");
    hash.update(policy.as_bytes());
    let mut word = |value: usize| hash.update((value as u64).to_le_bytes());
    word(0); // erased assets
    word(graph.roots.len());
    for &root in &graph.roots {
        word(root);
    }
    word(graph.nodes.len());
    for node in &graph.nodes {
        word(node.id);
        word(0); // erased payload
        word(node.children.len());
        for &child in &node.children {
            word(child);
        }
        word(node.refs.len());
        for &(target, reason) in &node.refs {
            word(target);
            word(reason);
        }
    }
    format!("{:x}", hash.finalize())
}

// Optional, reconstructible exact graph results in the cooperative workflow.
// Only native-result records support same-law structural inheritance. Physical,
// field, status and live publication checks remain independent of these records.
// Git common metadata shares successful checks across accepted/draft worktrees.
fn graph_cache_dir(store: &Path) -> Result<PathBuf> {
    let root = fs::canonicalize(store)?;
    let (parent, cache_name) = match fs::symlink_metadata(root.join(".git")) {
        Ok(meta) => {
            require(meta.is_dir() || meta.is_file(), "unsafe Git metadata entry")?;
            let common = PathBuf::from(local::reader_git(
                &root,
                &["rev-parse", "--path-format=absolute", "--git-common-dir"],
            )?);
            require(fs::canonicalize(&common)? == common, "unsafe Git metadata path")?;
            real_dir(&common)?;
            (common, "sifttext-valid-graphs")
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            // No cache inside authored standalone stores: checking must not mutate
            // their captured source. Git-backed drafts share immutable-input results.
            return Err("graph cache requires Git metadata".into());
        }
        Err(error) => return Err(error.into()),
    };
    let directory = parent.join(cache_name);
    // Only create these two known levels; never follow an existing symlink.
    for path in [&parent, &directory] {
        match fs::create_dir(path) {
            Ok(()) => (),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(error) => return Err(error.into()),
        }
        real_dir(path)?;
    }
    Ok(directory)
}

// Cooperative provenance for one native full-law or checked delta success.
// Concurrent publications may replace the memo, which can only cause a miss.
fn native_graph_marker(key: &str) -> String {
    format!("sifttext-native-graph-v2 {key}\n")
}

fn graph_cache_hit(directory: &Path, key: &str) -> bool {
    let path = directory.join("latest");
    let expected = native_graph_marker(key);
    fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && meta.len() == expected.len() as u64)
        && read_regular(&path).is_ok_and(|bytes| bytes == expected.as_bytes())
}

fn graph_cache_record(directory: &Path, key: &str) -> Result<()> {
    real_dir(directory)?;
    let mut marker = tempfile::NamedTempFile::new_in(directory)?;
    marker.write_all(native_graph_marker(key).as_bytes())?;
    marker.persist(directory.join("latest"))?;
    Ok(())
}

fn graph_word_count(g: &Graph) -> Result<usize> {
    let mut count = 3usize
        .checked_add(g.roots.len())
        .ok_or("graph size overflow")?;
    for n in &g.nodes {
        count = count
            .checked_add(4)
            .and_then(|c| c.checked_add(n.children.len()))
            .and_then(|c| n.refs.len().checked_mul(2).and_then(|r| c.checked_add(r)))
            .ok_or("graph size overflow")?;
    }
    Ok(count)
}

fn push_word(words: &mut Vec<u64>, value: usize) -> Result<()> {
    let word = u64::try_from(value).map_err(|_| "graph size overflow")?;
    require(word <= BEND_NAT_MAX, "graph word exceeds Bend immediate Nat limit")?;
    words.push(word);
    Ok(())
}

fn extend_graph_words(words: &mut Vec<u64>, g: &Graph) -> Result<()> {
    push_word(words, g.assets)?;
    push_word(words, g.roots.len())?;
    for &root in &g.roots {
        push_word(words, root)?;
    }
    push_word(words, g.nodes.len())?;
    for n in &g.nodes {
        push_word(words, n.id)?;
        push_word(words, n.payload)?;
        push_word(words, n.children.len())?;
        for &child in &n.children {
            push_word(words, child)?;
        }
        push_word(words, n.refs.len())?;
        for &(t, r) in &n.refs {
            push_word(words, t)?;
            push_word(words, r)?;
        }
    }
    Ok(())
}

pub fn sha256(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

unsafe extern "C" {
    fn sifttext_bend_eval(words: *const u64, len: usize) -> i32;
}

fn eval_bend_policy(words: &[u64]) -> Result<bool> {
    require(
        words.iter().all(|&w| w <= BEND_NAT_MAX),
        "graph word exceeds Bend immediate Nat limit",
    )?;
    let verdict = unsafe { sifttext_bend_eval(words.as_ptr(), words.len()) };
    match verdict {
        2 => Ok(true),
        1 => Ok(false),
        -2 => Err(std::io::Error::new(
            std::io::ErrorKind::OutOfMemory,
            "graph policy memory reservation failed",
        )
        .into()),
        _ => Err("malformed checked graph verdict".into()),
    }
}

fn graph_policy_identity() -> &'static str {
    env!("SIFTTEXT_GRAPH_POLICY_SHA256")
}

fn validation_code_identity() -> &'static str {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ID.get_or_init(|| {
        sha256(
            concat!(
                "sifttext-validation/1;",
                include_str!("lib.rs"),
                include_str!("candidate_validation.rs"),
                include_str!("status.rs"),
                include_str!("git_snapshot.rs"),
                include_str!("../laws/successor/validation/Shape.bend"),
                include_str!("../Cargo.lock"),
            )
            .as_bytes(),
        )
    })
}

pub struct Policy {
    project: PathBuf,
}

pub(crate) struct GraphEvaluation {
    pub(crate) valid: bool,
    pub(crate) mode: &'static str,
    pub(crate) reason: &'static str,
}
impl Policy {
    pub fn checked(project: &Path) -> Result<Self> {
        let canonical = fs::canonicalize(project)?;
        require(canonical.is_dir(), "invalid policy runtime directory")?;
        Ok(Self {
            project: project.to_path_buf(),
        })
    }

    /// Validator identity combining the policy home, compiled validation code,
    /// and the compiled-in Bend graph policy digest.
    pub(crate) fn validation_identity(&self) -> Result<String> {
        let mut bytes = Vec::new();
        for value in [
            fs::canonicalize(&self.project)?
                .as_os_str()
                .as_encoded_bytes(),
            validation_code_identity().as_bytes(),
            graph_policy_identity().as_bytes(),
        ] {
            bytes.extend_from_slice(&(value.len() as u64).to_le_bytes());
            bytes.extend_from_slice(value);
        }
        Ok(sha256(&bytes))
    }

    fn call_full(&self, graph: &Graph) -> Result<bool> {
        let count = graph_word_count(graph)?
            .checked_add(1)
            .ok_or("graph size overflow")?;
        let mut words = reserved(count)?;
        words.push(1);
        extend_graph_words(&mut words, graph)?;
        eval_bend_policy(&words)
    }

    pub(crate) fn graph_valid_git(
        &self, before: Option<&git_snapshot::GitView>, candidate: &git_snapshot::GitView,
        cache_root: &Path,
    ) -> Result<GraphEvaluation> {
        self.graph_evaluation(&candidate.graph(), cache_root,
            before.map(|before| (before, candidate)))
    }

    fn graph_evaluation(
        &self, graph: &Graph, cache_root: &Path,
        delta: Option<(&git_snapshot::GitView, &git_snapshot::GitView)>,
    ) -> Result<GraphEvaluation> {
        let started = Instant::now();
        // Graph truth depends on this predicate and proved normalization, not
        // unrelated documentation, SQL rendering, or the runtime's install path.
        let predicate = sha256(&[
            graph_policy_identity().as_bytes(),
            include_bytes!("../laws/successor/validation/Shape.bend"),
        ].concat());
        let key = graph_validation_key(graph, &predicate);
        let directory = graph_cache_dir(cache_root).ok();
        let hit = directory.as_ref().is_some_and(|directory|
            graph_cache_hit(directory, &key));
        let mut mode = if hit { "same_input" } else { "full_law" };
        let mut reason = if hit { "successful exact normalized input under the same law" }
            else { "no native same-law valid base is available" };
        let delta_words = if !hit && let (Some(directory), Some((before, candidate))) = (&directory, delta) {
            let base_key = graph_validation_key(&before.graph(), &predicate);
            if graph_cache_hit(directory, &base_key) {
                let frontier = candidate.placement_frontier(before);
                let count = graph_word_count(graph)?
                    .checked_add(frontier.len())
                    .and_then(|count| count.checked_add(2))
                    .ok_or("graph size overflow")?;
                let mut words = reserved(count)?;
                words.push(2);
                push_word(&mut words, frontier.len())?;
                for id in frontier {
                    push_word(&mut words, id)?;
                }
                extend_graph_words(&mut words, graph)?;
                Some(words)
            } else { None }
        } else { None };
        let result = if hit {
            Ok(true)
        } else if let Some(words) = delta_words {
            mode = "delta_law";
            reason = "native same-law base success and complete semantic placement frontier";
            eval_bend_policy(&words)
        } else {
            self.call_full(graph)
        };
        let recorded = !hit && matches!(result, Ok(true)) && directory.as_ref().is_some_and(|directory| {
            graph_cache_record(directory, &key).is_ok()
        });
        if std::env::var_os("SIFTTEXT_RETRIEVAL_TRACE").is_some() {
            eprintln!(
                "graph-work cache_hit={hit} law_run={} mode={mode} valid={} cache_write={recorded} elapsed_ms={}",
                !hit,
                match &result { Ok(true) => "true", Ok(false) => "false", Err(_) => "error" },
                started.elapsed().as_millis(),
            );
        }
        result.map(|valid| GraphEvaluation { valid, mode, reason })
    }
}
