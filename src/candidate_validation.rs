//! Read-only deterministic publication check for cooperative local dogfood.
//! This is not a Git publisher, semantic judge, or unmanaged-writer boundary.
use crate::{
    Policy, Result, require,
    status::{self, State, Status},
};
use serde::Serialize;
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
    time::Instant,
};

pub const FIELD_RULE: &str = "52da9df4-4651-4a01-93ae-2ae5ba038a90";
pub const STATUS_RULE: &str = "ca9d414a-a0be-4024-8aad-da1af63cbf77";
pub const CEILING_RULE: &str = "302b4549-ef27-4ab7-a9a7-7f240ffe058e";
pub const CANDIDATE_RULE: &str = "e8234ea5-3467-4f2b-8ca2-2bcc5cc80d11";
pub const CEILING: usize = 5000;

#[derive(Debug, Serialize)]
pub struct Row {
    pub id: Option<String>,
    pub check: &'static str,
    pub rule: &'static str,
    pub tokens: Option<usize>,
    /// Canonical identities only; null means the source could not establish it.
    pub source: Option<String>,
    pub target: Option<String>,
    /// Exact checked predicate, or native encoding guard before Bend can run.
    pub law: Option<&'static str>,
}

#[derive(Debug)]
pub(crate) struct StructuralIssue {
    source: Option<String>,
    target: Option<String>,
    law: &'static str,
    cause: Box<dyn std::error::Error>,
}
impl std::fmt::Display for StructuralIssue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.cause.fmt(f)
    }
}
impl std::error::Error for StructuralIssue {}
impl StructuralIssue {
    pub(crate) fn problem(&self) -> crate::source_error::SourceError {
        let mut path = self
            .source
            .as_ref()
            .map(|id| format!("nodes/{id}"))
            .unwrap_or_else(|| "trees".into());
        let (field, reason) = match self.law {
            "src/lib.rs:Store.read_view/node_uuid_identity" => {
                path.push_str("/node.md");
                (
                    Some("id".into()),
                    "metadata id must match the node directory UUID",
                )
            }
            _ => {
                if self.source.is_some() {
                    path.push_str("/children");
                }
                if let Some(target) = &self.target {
                    path.push('/');
                    path.push_str(target);
                }
                (
                    None,
                    "relationship must name an existing canonical node using the expected relative symlink",
                )
            }
        };
        crate::source_error::SourceError {
            kind: "invalid_candidate",
            path,
            field,
            reason,
            next_action: "repair this relationship or metadata in the retained files, then retry",
        }
    }
}

pub(crate) fn structural_guard(
    ok: bool,
    source: Option<&str>,
    target: Option<&str>,
    law: &'static str,
    message: &'static str,
) -> Result<()> {
    structural_context(require(ok, message), source, target, law)
}

pub(crate) fn structural_context(
    result: Result<()>,
    source: Option<&str>,
    target: Option<&str>,
    law: &'static str,
) -> Result<()> {
    result.map_err(|cause| {
        Box::new(StructuralIssue {
            source: source.filter(|id| crate::uuid(id)).map(str::to_owned),
            target: target.filter(|id| crate::uuid(id)).map(str::to_owned),
            law,
            cause,
        }) as Box<dyn std::error::Error>
    })
}

/// Observation only, never a deserializable proof or acceptance capability.
#[derive(Clone, Debug, Serialize)]
pub struct GraphCheck {
    pub mode: &'static str,
    pub reason: &'static str,
    pub base_version: Option<String>,
    pub candidate_version: Option<String>,
}

/// Bounded same-invocation provenance, not an error-text dump or a verdict.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct Failure {
    pub stage: &'static str,
    pub kind: &'static str,
}

fn failure_kind(stage: &str, error: &(dyn std::error::Error + 'static)) -> &'static str {
    if error.is::<StructuralIssue>() {
        return "invalid_candidate";
    }
    if let Some(issue) = error.downcast_ref::<crate::source_error::SourceError>() {
        return issue.kind;
    }
    if let Some(error) = error.downcast_ref::<std::io::Error>() {
        return match error.kind() {
            std::io::ErrorKind::NotFound => "not_found",
            std::io::ErrorKind::PermissionDenied => "permission_denied",
            std::io::ErrorKind::StorageFull
            | std::io::ErrorKind::FileTooLarge
            | std::io::ErrorKind::OutOfMemory => "resource_exhausted",
            std::io::ErrorKind::TimedOut => "timeout",
            _ => "io",
        };
    }
    if stage == "policy_identity" {
        return match error.to_string().as_str() {
            "validated capture policy changed" => "identity_changed",
            "empty build stamp" => "invalid_configuration",
            _ => "unknown",
        };
    }
    if matches!(
        stage,
        "candidate_capture" | "before_capture" | "source_recheck"
    ) {
        if error.is::<serde_json::Error>() || error.is::<std::str::Utf8Error>() {
            return "invalid_capture";
        }
        // Only fixed native guards. Never expose or interpret arbitrary prose.
        return match error.to_string().as_str() {
            "missing Markdown metadata"
            | "missing Markdown opening fence"
            | "missing Markdown closing fence"
            | "missing required metadata"
            | "duplicate metadata key"
            | "blank node name/micro-summary"
            | "blank relationship reason" => "invalid_capture",
            "changed source identity"
            | "changed base identity"
            | "changed authored bytes"
            | "changed store bytes"
            | "changed base bytes"
            | "changed historical Git source" => "source_changed",
            _ => "unknown",
        };
    }
    if matches!(
        stage,
        "graph_policy" | "before_graph_policy" | "graph_transition"
    ) {
        if error.is::<std::str::Utf8Error>() {
            return "invalid_helper_response";
        }
        if let Some(error) = error.downcast_ref::<std::sync::mpsc::RecvTimeoutError>() {
            return match error {
                std::sync::mpsc::RecvTimeoutError::Timeout => "helper_pipe_timeout",
                std::sync::mpsc::RecvTimeoutError::Disconnected => "unknown",
            };
        }
        // These exact identities originate in the checked native helper path,
        // not its stderr/output. A malformed helper cannot supply a category.
        return match error.to_string().as_str() {
            "checked graph rejected or malformed verdict" => "invalid_candidate",
            "policy process timed out" => "timeout",
            "policy process exited nonzero" => "helper_nonzero",
            "malformed checked graph verdict"
            | "malformed checked transition verdict"
            | "unexpected policy stderr" => "invalid_helper_response",
            "policy process output exceeds limit"
            | "wire exceeds slice limit"
            | "transition wire exceeds slice limit"
            | "wire exceeds frozen backend input limit" => "resource_exhausted",
            "transition policy identity changed"
            | "transition executable changed" => "identity_changed",
            _ => "unknown",
        };
    }
    "unknown"
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub status: &'static str,
    pub version: Option<String>,
    pub before_version: Option<String>,
    pub nodes: usize,
    pub rows: Vec<Row>,
    pub graph: GraphCheck,
    /// Absent on success so successful observations retain their exact shape.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<crate::source_error::SourceError>,
}
impl Report {
    fn observe<T>(&mut self, stage: &'static str, result: Result<T>) -> Result<T> {
        result.inspect_err(|error| {
            self.problem = error
                .downcast_ref::<crate::source_error::SourceError>()
                .cloned();
            self.failure = Some(Failure {
                stage,
                kind: failure_kind(stage, error.as_ref()),
            });
        })
    }
    fn reject(
        &mut self,
        id: Option<&str>,
        check: &'static str,
        rule: &'static str,
        tokens: Option<usize>,
    ) {
        self.status = "rejected";
        self.rows.push(Row {
            id: id.map(str::to_owned),
            check,
            rule,
            tokens,
            source: None,
            target: None,
            law: None,
        });
    }
    fn structural(&mut self, source: Option<&str>, target: Option<&str>, law: &'static str) {
        self.reject(source, "structural_invalid", CANDIDATE_RULE, None);
        let row = self.rows.last_mut().unwrap();
        row.source = source.filter(|id| crate::uuid(id)).map(str::to_owned);
        row.target = target.filter(|id| crate::uuid(id)).map(str::to_owned);
        row.law = Some(law);
    }
    /// The public CLI reports actionable problems; observer serialization retains diagnostics.
    pub fn cli_lean(&self) -> Result<String> {
        if self.status == "current" {
            return Ok(crate::lean_render::render(&json!({
                "nodes": self.nodes, "status": self.status, "version": self.version,
            }))
            .map_err(std::io::Error::other)?);
        }
        let mut value = serde_json::to_value(self)?;
        customer_report(&mut value);
        Ok(crate::lean_render::render(&value).map_err(std::io::Error::other)?)
    }
}

/// One customer projection for direct checks and nested publication receipts.
pub(crate) fn customer_report(value: &mut serde_json::Value) {
    let Some(object) = value.as_object_mut() else {
        return;
    };
    object.remove("graph");
    if object.get("status").is_some_and(|s| s == "current") {
        return;
    }
    let failure = object.remove("failure").filter(|v| !v.is_null());
    if let Some(failure) = &failure {
        object.insert("failure_kind".into(), failure["kind"].clone());
        if !(failure["stage"] == "candidate" && failure["kind"] == "invalid_candidate") {
            object.insert("failure_stage".into(), failure["stage"].clone());
        }
    }
    let problem = object.remove("problem").filter(|v| !v.is_null());
    if let Some(problem) = problem.as_ref().and_then(|p| p.as_object()) {
        for (key, val) in problem {
            if key != "kind" {
                object.insert(key.clone(), val.clone());
            }
        }
    } else {
        let kind = object
            .get("failure_kind")
            .and_then(|v| v.as_str())
            .unwrap_or("invalid_candidate");
        let (reason, action) = match kind {
            "not_found" => (
                "required path is missing",
                "check the supplied knowledge home and restore missing files; do not reinitialize existing knowledge",
            ),
            "permission_denied" => (
                "permission denied",
                "check permissions and retry; retain existing files",
            ),
            "invalid_configuration" => (
                "checked application configuration is invalid",
                "rebuild or reinstall the checked application; retain existing knowledge",
            ),
            "resource_exhausted" => (
                "validation resource limit reached",
                "free resources or use a smaller operation, then retry; retain existing files",
            ),
            "identity_changed" => (
                "checked software or configuration changed",
                "rebuild or reinstall the checked application, then retry; retain knowledge",
            ),
            "source_changed" => (
                "source changed during validation",
                "retry against a stable source; retain the draft",
            ),
            "invalid_candidate" => (
                "knowledge validation rejected",
                "inspect the reported node IDs and checks, repair the retained files, then retry",
            ),
            _ => (
                "validation could not complete",
                "retain existing files and inspect machine-readable diagnostics before retrying",
            ),
        };
        object.insert("reason".into(), json!(reason));
        object.insert("next_action".into(), json!(action));
    }
    object.remove("nodes");
    let rows = object.remove("rows").unwrap_or_else(|| json!([]));
    let rows = rows.as_array().map(Vec::as_slice).unwrap_or_default();
    if object.get("status").is_none_or(|s| s != "stale")
        && !failure
            .as_ref()
            .is_some_and(|f| f["stage"].as_str().is_some_and(|s| s.starts_with("before")))
        && !rows.iter().any(|row| {
            matches!(
                row["check"].as_str(),
                Some(
                    "status_transition_or_reason"
                        | "active_child_blocks_resolution"
                        | "parent_requires_reopening"
                )
            )
        })
    {
        object.remove("before_version");
    }
    object.retain(|_, value| !value.is_null());
    let mut seen = BTreeSet::new();
    let rows = rows
        .iter()
        .filter_map(|row| {
            if row["check"] == "content_tokens"
                || (row["check"] == "validation_unavailable" && failure.is_some())
                || (row["check"] == "structural_invalid" && problem.is_some())
                || (row["id"].is_null()
                    && problem.as_ref().is_some_and(|p| p["kind"] == row["check"]))
            {
                return None;
            }
            let mut row = row.clone();
            let fields = row.as_object_mut()?;
            fields.remove("rule");
            fields.remove("law");
            fields.retain(|_, value| !value.is_null());
            if fields.get("id") == fields.get("source") {
                fields.remove("source");
            }
            if fields
                .get("check")
                .is_some_and(|v| v == "content_over_limit")
            {
                fields.insert("limit".into(), json!(CEILING));
            }
            // Transition and closure can repeat this exact predicate. Other
            // checks may be independent even when their rows look identical.
            if fields
                .get("check")
                .is_some_and(|v| v == "status_transition_or_reason")
                && !seen.insert(row.to_string())
            {
                None
            } else {
                Some(row)
            }
        })
        .collect::<Vec<_>>();
    if !rows.is_empty() {
        object.insert("rows".into(), json!(rows));
    }
}

pub(crate) fn intrinsic_fields(fields: &BTreeMap<&str, &str>) -> u8 {
    u8::from(fields.contains_key("ruled_out"))
        | (u8::from(fields.contains_key("content")) << 1)
        | (u8::from(["scope", "warnings"].iter().any(|key|
            fields.get(key).is_some_and(|value| serde_json::from_str::<String>(value).is_err()))) << 2)
        | (u8::from(["name", "micro_summary"].iter().any(|key|
            fields.get(key).is_none_or(|value| serde_json::from_str::<String>(value)
                .map_or(true, |text| text.trim().is_empty())))) << 3)
}

fn field_rows(report: &mut Report, id: &str, errors: u8) {
    for (bit, check) in [(1, "ruled_out_removed"), (2, "body_metadata_duplicate"), (4, "authored_field_type"), (8, "authored_field_blank")] {
        if errors & bit != 0 { report.reject(Some(id), check, FIELD_RULE, None); }
    }
}

fn intrinsic_node_rows(report: &mut Report, id: &str, field_errors: u8,
    references: impl Iterator<Item = impl AsRef<str>>, state: Option<&State>, body_nonblank: bool, tokens: Option<usize>) {
    field_rows(report, id, field_errors);
    if let Some(tokens) = tokens && tokens > CEILING {
        report.reject(Some(id), "content_over_limit", CEILING_RULE, Some(tokens));
    }
    let mut targets = BTreeSet::new();
    if references.map(|target| target.as_ref().to_owned()).any(|target| target == id || !targets.insert(target)) {
        report.reject(Some(id), "self_or_duplicate_reference", FIELD_RULE, None);
    }
    if !crate::native_kb::documentation(id) && state.is_some_and(|state| state.status == Status::Resolved) && !body_nonblank {
        report.reject(Some(id), "resolved_body_blank", STATUS_RULE, None);
    }
}

// Explanations of an already rejected graph, never an acceptance path. Keep the
// full checked Spec.valid call above these diagnostics; unknown failures stay generic.
fn graph_diagnostics<'a>(
    nodes: impl Iterator<Item = (&'a str, Vec<&'a str>)>,
    children: &BTreeMap<String, Vec<String>>, roots: &[String], report: &mut Report,
) {
    let nodes: BTreeMap<_, _> = nodes.collect();
    let mut parents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (source, children) in children {
        for target in children {
            parents.entry(target).or_default().push(source);
        }
    }
    for (&source, references) in &nodes {
        for &target in references {
            if !nodes.contains_key(target) {
                report.structural(
                    Some(source),
                    Some(target),
                    "laws/Spec.bend:refs_valid",
                );
                report.rows.last_mut().unwrap().check = "dangling_reference";
            }
        }
        let ps = parents
            .get(source)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let placements = ps.len() + roots.iter().filter(|r| r.as_str() == source).count();
        if placements != 1 {
            if ps.is_empty() {
                report.structural(Some(source), None, "laws/Spec.bend:nodes_valid");
                report.rows.last_mut().unwrap().check = "placement_count";
            }
            for parent in ps {
                report.structural(Some(parent), Some(source), "laws/Spec.bend:nodes_valid");
                report.rows.last_mut().unwrap().check = "placement_count";
            }
        }
    }
    // Spec.parent chooses the first matching node in the UUID-sorted wire. Walk
    // its reverse edges from explicit roots to explain Spec.rooted in linear space.
    let mut selected_children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (child, ps) in &parents {
        if let Some(parent) = ps.first() {
            selected_children.entry(parent).or_default().push(child);
        }
    }
    let mut rooted = BTreeSet::new();
    let mut pending: Vec<_> = roots.iter().map(String::as_str).collect();
    while let Some(id) = pending.pop() {
        if rooted.insert(id) {
            pending.extend(selected_children.get(id).into_iter().flatten().copied());
        }
    }
    for &id in nodes.keys() {
        if !rooted.contains(id) {
            report.structural(
                Some(id),
                parents.get(id).and_then(|p| p.first()).copied(),
                "laws/Spec.bend:rooted",
            );
            report.rows.last_mut().unwrap().check = "not_rooted";
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum GitValidation {
    Standard,
    ReceivedFastForward { reuse_ceiling: bool },
}

/// Validate one standalone Git commit (such as initialization or an official KB import).
pub(crate) fn validate_git_commit(
    policy: &Policy,
    repo: &Path,
    revision: &str,
) -> Result<(Report, Arc<crate::git_snapshot::GitView>)> {
    crate::checked_publication::authored_tree(repo, revision)?;
    let mut reader = crate::git_snapshot::GitReader::new(policy, repo)?;
    let view = reader.view(revision)?;
    let explicit = BTreeSet::new();
    let report = validate_git(
        policy,
        &mut reader,
        None,
        &view,
        &explicit,
        GitValidation::Standard,
    );
    Ok((report, view))
}

/// Exact immutable Git inputs: no mutable filesystem capture or source sweep.
pub(crate) fn validate_git(
    policy: &Policy, reader: &mut crate::git_snapshot::GitReader,
    before: Option<&crate::git_snapshot::GitView>, candidate: &crate::git_snapshot::GitView,
    explicit: &BTreeSet<String>, validation: GitValidation,
) -> Report {
    let mut report = Report {
        status: "current", version: Some(candidate.version.clone()),
        before_version: before.map(|view| view.version.clone()), nodes: candidate.nodes.len(),
        rows: vec![], failure: None, problem: None,
        graph: GraphCheck { mode: "full_law",
            reason: "complete structural law on immutable Git shape (same-input cache eligible)",
            base_version: before.map(|view| view.version.clone()), candidate_version: Some(candidate.version.clone()) },
    };
    if let Err(error) = check_git(policy, reader, before, candidate, explicit, validation, &mut report) {
        if let Some(issue) = error.downcast_ref::<StructuralIssue>() {
            report.structural(issue.source.as_deref(), issue.target.as_deref(), issue.law);
            report.problem = Some(issue.problem());
        } else {
            report.problem = error.downcast_ref::<crate::source_error::SourceError>().cloned();
            let check = report.problem.as_ref().map_or("validation_unavailable", |p| p.kind);
            report.reject(None, check, CANDIDATE_RULE, None);
        }
        if report.failure.is_none() {
            report.failure = Some(Failure { stage: "candidate", kind: failure_kind("candidate", error.as_ref()) });
        }
    }
    if report.status != "current" && report.failure.is_none() {
        report.failure = Some(Failure { stage: "candidate", kind: "invalid_candidate" });
    }
    report
}

fn check_git(
    policy: &Policy, reader: &mut crate::git_snapshot::GitReader,
    before: Option<&crate::git_snapshot::GitView>, candidate: &crate::git_snapshot::GitView,
    explicit: &BTreeSet<String>, validation: GitValidation, report: &mut Report,
) -> Result<()> {
    let identity = report.observe("policy_identity", policy.validation_identity())?;
    report.observe("policy_identity", require(reader.policy_identity == identity, "validated capture policy changed"))?;
    require(explicit.iter().all(|id| crate::uuid(id) && candidate.nodes.contains_key(id)), "invalid explicit requests")?;
    reader.suspend_objects();
    // The indexed full law avoids the frontier law's collection-wide
    // reference scans during catch-up. Authored submissions keep their delta path.
    let graph_base = if matches!(validation, GitValidation::Standard) { before } else { None };
    let graph = report.observe("graph_policy", policy.graph_valid_git(
        graph_base, candidate, &reader.repo,
    ))?;
    report.graph.mode = graph.mode;
    report.graph.reason = match (graph.mode, validation) {
        ("full_law", GitValidation::ReceivedFastForward { .. }) => "indexed full law for a received fast-forward",
        _ => graph.reason,
    };
    let valid = graph.valid;
    if !valid {
        graph_diagnostics(candidate.nodes.iter().map(|(id, facts)|
            (id.as_str(), facts.reference_targets.iter().map(String::as_str).collect())),
            &candidate.children, &candidate.roots, report);
        if report.rows.is_empty() { report.reject(None, "graph_invalid", CANDIDATE_RULE, None); }
        return Ok(());
    }
    let reuse_ceiling = matches!(validation, GitValidation::ReceivedFastForward { reuse_ceiling: true });
    let ceiling_started = Instant::now();
    let mut inherited = 0;
    let mut within_byte_ceiling = 0;
    for (id, facts) in &candidate.nodes {
        // Both Git views verified the note path and regular-file mode. Blob
        // equality preserves the parsed body and byte length.
        let tokens = if reuse_ceiling
            && before.is_some_and(|before| before.nodes.get(id).is_some_and(|prior| prior.blob == facts.blob))
        {
            inherited += 1;
            None
        } else {
            // Ordinary BPE merges bytes, so every token consumes at least
            // one byte. An exact count is needed only if the body could exceed the limit.
            let tokens = if facts.body_len <= CEILING {
                within_byte_ceiling += 1;
                None
            } else {
                report.observe("candidate_tokens", reader.ceiling_count(candidate, id))?
            };
            if facts.len > crate::LIMIT as u64 {
                report.reject(Some(id), "file_over_limit", CEILING_RULE, None);
            }
            tokens
        };
        intrinsic_node_rows(report, id, facts.field_errors, facts.reference_targets.iter(),
            Some(&facts.state), facts.body_nonblank, tokens);
    }
    if std::env::var_os("SIFTTEXT_RETRIEVAL_TRACE").is_some() {
        eprintln!(
            "ceiling-work reused_base={reuse_ceiling} inherited={inherited} within_byte_ceiling={within_byte_ceiling} count_requests={} tokenized_bodies={} elapsed_ms={}",
            candidate.nodes.len() - inherited - within_byte_ceiling, reader.tokenized_body_count(), ceiling_started.elapsed().as_millis(),
        );
    }
    reader.suspend_objects();
    crate::token_count::release();
    crate::release_unused_memory();
    let empty_children = BTreeMap::new();
    let old: BTreeMap<_, _> = before.map_or_else(BTreeMap::new, |before| {
        before.nodes.iter().map(|(id, node)| (id.clone(), node.state.clone())).collect()
    });
    let before_children = before.map_or(&empty_children, |before| &before.children);
    let requested: BTreeMap<_, _> = candidate.nodes.iter().map(|(id, node)| (id.clone(), node.state.clone())).collect();
    let edited: BTreeSet<_> = before.map_or_else(BTreeSet::new, |before| {
        candidate.nodes.iter().filter(|(id, node)|
            before.nodes.get(*id).is_some_and(|prior| prior.text_hash != node.text_hash))
            .map(|(id, _)| id.clone()).collect()
    });
    let normalized = status::normalized_states(&old, &requested, before_children,
        &candidate.children, &edited, explicit);
    match normalized {
        Ok(expected) => {
            for (id, state) in &requested {
                if expected.get(id) != Some(state) {
                    let check = if state.status == Status::Resolved
                        && expected.get(id).is_some_and(|state| state.status == Status::InProgress) {
                        "parent_requires_reopening"
                    } else { "status_transition_or_reason" };
                    report.reject(Some(id), check, STATUS_RULE, None);
                }
            }
        }
        Err(_) => {
            let start = report.rows.len();
            for (id, state) in &requested {
                if crate::native_kb::documentation(id) { continue }
                let changed = old.contains_key(id)
                    && (edited.contains(id) || before_children.get(id) != candidate.children.get(id));
                if status::transition(old.get(id), state, changed, explicit.contains(id)).is_err() {
                    report.reject(Some(id), "status_transition_or_reason", STATUS_RULE, None);
                }
                if state.status == Status::Resolved && candidate.children[id].iter()
                    .any(|child| status::blocks(child, &requested[child])) {
                    report.reject(Some(id), "active_child_blocks_resolution", STATUS_RULE, None);
                }
            }
            if report.rows.len() == start { report.reject(None, "status_transition_or_reason", STATUS_RULE, None); }
        }
    }
    // Caller still binds the exact tree and performs the conditional Git advance.
    // An immutable content identity is never permission to skip filesystem safety
    // at that caller's checkout/cleanup boundary.
    Ok(())
}
