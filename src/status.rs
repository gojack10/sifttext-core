//! Candidate-bound authored status validation. No semantic completion inference.
use crate::{Result, markdown, require, uuid};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    NotExamined,
    InProgress,
    Stuck,
    Deferred,
    Discarded,
    Resolved,
}

impl Status {
    pub(crate) fn blocks(self) -> bool {
        matches!(self, Self::NotExamined | Self::InProgress | Self::Stuck)
    }

    fn reason(self) -> Option<&'static str> {
        match self {
            Self::Stuck => Some("blocker"),
            Self::Deferred => Some("deferred_reason"),
            Self::Discarded => Some("discard_reason"),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct State {
    pub(crate) status: Status,
    pub(crate) reasons: BTreeMap<String, String>,
}

impl State {
    fn read(text: &str) -> Result<Self> {
        // Reuse the native metadata grammar, including duplicate/type checks.
        let parsed = markdown(text)?;
        Self::from_fields(|key| parsed.fields.get(key).copied())
    }

    pub(crate) fn from_fields<'a>(field: impl Fn(&str) -> Option<&'a str>) -> Result<Self> {
        let status = serde_json::from_str(field("status").ok_or("missing authored status")?)?;
        let mut reasons = BTreeMap::new();
        for key in ["blocker", "deferred_reason", "discard_reason"] {
            if let Some(value) = field(key) {
                reasons.insert(key.to_owned(), serde_json::from_str(value)?);
            }
        }
        Ok(Self { status, reasons })
    }

    fn validate(&self) -> Result<()> {
        if let Some(key) = self.status.reason() {
            require(
                self.reasons.get(key).is_some_and(|s| !s.trim().is_empty()),
                "missing or blank active status reason",
            )?;
        }
        Ok(())
    }
}

/// Pure first-examination/explicit-transition model. Creation is not an edit.
/// Unlisted state changes are refused except the prescribed automatic activation.
pub(crate) fn transition(
    old: Option<&State>,
    requested: &State,
    authored_changed: bool,
    explicit: bool,
) -> Result<State> {
    let mut result = requested.clone();
    if let Some(old) = old {
        if !explicit {
            result.status = if old.status == Status::NotExamined && authored_changed {
                Status::InProgress
            } else {
                old.status
            };
            require(
                requested.status == old.status || requested.status == result.status,
                "status change needs an explicit request",
            )?;
        }
        if old.status != result.status
            && let Some(key) = old.status.reason()
        {
            result.reasons.remove(key);
        }
    }
    result.validate()?;
    Ok(result)
}

/// Maintained documentation is not an unfinished epistemic work item.
pub(crate) fn blocks(id: &str, state: &State) -> bool {
    !crate::native_kb::documentation(id) && state.status.blocks()
}

/// Pure direct-child closure. Reopening propagates upward, never downward.
/// Explicit resolution is rejected rather than silently changed into activation.
pub(crate) fn child_gate(
    states: &mut BTreeMap<String, State>,
    children: &BTreeMap<String, Vec<String>>,
    explicit: &BTreeSet<String>,
) -> Result<()> {
    require(
        states.keys().all(|id| children.contains_key(id))
            && children.iter().all(|(id, kids)| {
                states.contains_key(id) && kids.iter().all(|child| states.contains_key(child))
            }),
        "missing status relationship endpoint",
    )?;
    let mut blocked: Vec<_> = states
        .iter()
        .filter(|(id, state)| {
            !crate::native_kb::documentation(id) && state.status == Status::Resolved
                && children[*id].iter().any(|c| blocks(c, &states[c]))
        })
        .map(|(id, _)| id.clone())
        .collect();
    if blocked.is_empty() {
        return Ok(());
    }
    // Build only when reopening is needed. Each reopened node visits its parents
    // once, rather than scanning the entire store at every ancestor level.
    let mut parents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (id, kids) in children {
        if !crate::native_kb::documentation(id) && states.get(id).is_some_and(|s| s.status == Status::Resolved) {
            for child in kids {
                parents.entry(child).or_default().push(id);
            }
        }
    }
    while !blocked.is_empty() {
        let mut next = BTreeSet::new();
        for id in blocked {
            require(
                !explicit.contains(&id),
                &format!("node {id}: active direct child blocks resolution"),
            )?;
            states.get_mut(&id).unwrap().status = Status::InProgress;
            for parent in parents.get(id.as_str()).into_iter().flatten() {
                next.insert((*parent).to_owned());
            }
        }
        // Preserve sorted waves, including the original partial state on error.
        blocked = next
            .into_iter()
            .filter(|id| states[id].status == Status::Resolved)
            .collect();
    }
    Ok(())
}

// The native parser has already validated these lines. Patch only a value or
// remove the departing reason line; preserve all other spellings and body bytes.
fn patch(text: &str, key: &str, value: Option<&str>) -> Result<String> {
    let parsed = markdown(text)?;
    require(parsed.fields.contains_key(key), "missing patched metadata")?;
    let mut offset = text.find('\n').ok_or("missing opening fence")? + 1;
    for raw in text[offset..].split_inclusive('\n') {
        let line = raw.trim_end_matches(['\n', '\r']);
        if line == "---" {
            break;
        }
        if let Some((k, v)) = line.split_once(':')
            && k.trim_matches([' ', '\t']) == key
        {
            let mut out = text.to_owned();
            if let Some(value) = value {
                let start = offset + line.find(':').unwrap() + 1 + v.len()
                    - v.trim_start_matches([' ', '\t']).len();
                let end = start + v.trim_matches([' ', '\t']).len();
                out.replace_range(start..end, value);
            } else {
                out.replace_range(offset..offset + raw.len(), "");
            }
            return Ok(out);
        }
        offset += raw.len();
    }
    Err("missing patched metadata line".into())
}

/// Pure normalization over immutable Git candidates.
pub(crate) fn normalized_states(
    before: &BTreeMap<String, State>,
    requested: &BTreeMap<String, State>,
    before_children: &BTreeMap<String, Vec<String>>,
    children: &BTreeMap<String, Vec<String>>,
    edited: &BTreeSet<String>,
    explicit: &BTreeSet<String>,
) -> Result<BTreeMap<String, State>> {
    status_depths(requested.keys(), children)?;
    require(
        explicit.iter().all(|id| uuid(id) && requested.contains_key(id)),
        "explicit request needs a candidate UUID",
    )?;
    for (id, state) in before {
        if !crate::native_kb::documentation(id) {
            state.validate().map_err(|e| format!("node {id}: {e}"))?;
        }
    }
    let mut result = BTreeMap::new();
    for id in requested.keys() {
        let changed = before.contains_key(id)
            && (edited.contains(id) || before_children.get(id) != children.get(id));
        let next = normalized_state(id, before.get(id), requested, children, changed, explicit)?;
        result.insert(id.clone(), next);
    }
    child_gate(&mut result, children, explicit)?;
    Ok(result)
}

// Shared by the map planner and the streaming baseline planner: retries must
// use exactly the same transition and reopening fallback in both paths.
fn normalized_state(
    id: &str,
    old: Option<&State>,
    requested: &BTreeMap<String, State>,
    children: &BTreeMap<String, Vec<String>>,
    changed: bool,
    explicit: &BTreeSet<String>,
) -> Result<State> {
    let state = &requested[id];
    if crate::native_kb::documentation(id) { return Ok(state.clone()) }
    match transition(old, state, changed, explicit.contains(id)) {
        Ok(next) => Ok(next),
        // A previously normalized reopening is valid on retry. Restore the
        // prior resolved state only for the same direct-child closure rule.
        Err(_)
            if !explicit.contains(id)
                && old.is_some_and(|s| s.status == Status::Resolved)
                && state.status == Status::InProgress
                && children[id].iter().any(|child| blocks(child, &requested[child])) =>
        {
            let mut prior = state.clone();
            prior.status = Status::Resolved;
            Ok(prior)
        }
        Err(error) => Err(format!("node {id}: {error}").into()),
    }
}

fn status_depths<'a>(
    ids: impl Iterator<Item = &'a String>,
    children: &BTreeMap<String, Vec<String>>,
) -> Result<BTreeMap<String, usize>> {
    let ids: BTreeSet<_> = ids.collect();
    if let Some(id) = ids.iter().find(|id| !children.contains_key(**id)) {
        return Err(format!("node {id}: missing status children").into());
    }
    let mut placed = BTreeSet::new();
    for (id, kids) in children {
        require(ids.contains(id), &format!("node {id}: missing status parent"))?;
        for child in kids {
            require(ids.contains(child), &format!("node {id}: missing status child {child}"))?;
            require(placed.insert(child), &format!("node {child}: ambiguous status parent"))?;
        }
    }
    let mut depths = BTreeMap::new();
    let mut pending: VecDeque<_> = ids.iter()
        .filter(|id| !placed.contains(**id))
        .map(|id| ((*id).clone(), 0usize))
        .collect();
    while let Some((id, depth)) = pending.pop_front() {
        require(depths.insert(id.clone(), depth).is_none(), "cyclic status relationships")?;
        pending.extend(children[&id].iter().map(|child| (child.clone(), depth + 1)));
    }
    if let Some(id) = ids.iter().find(|id| !depths.contains_key(**id)) {
        return Err(format!("node {id}: cyclic status relationships").into());
    }
    Ok(depths)
}

fn patched_bytes(original: &[u8], raw: &State, state: &State) -> Result<Vec<u8>> {
    let mut text = std::str::from_utf8(original)?.to_owned();
    if state.status != raw.status {
        text = patch(&text, "status", Some(&serde_json::to_string(&state.status)?))?;
    }
    for key in raw.reasons.keys().filter(|key| !state.reasons.contains_key(*key)) {
        text = patch(&text, key, None)?;
    }
    require(text.len() <= crate::LIMIT, "oversized normalized node")?;
    require(State::read(&text)? == *state, "status patch did not match model")?;
    Ok(text.into_bytes())
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Acceptance {
    pub(crate) normalized_ids: Vec<String>,
    pub(crate) reopened_ids: Vec<String>,
    pub(crate) changes: Vec<Change>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub(crate) struct Change {
    pub(crate) id: String,
    pub(crate) from: Status,
    pub(crate) to: Status,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) removed_reason_fields: Vec<String>,
}

impl Acceptance {
    pub(crate) fn report_reopenings(&self) {
        for id in &self.reopened_ids {
            eprintln!("[{id}] set to in_progress.");
        }
    }
}

#[derive(Debug)]
struct Incomplete {
    changes: Vec<Change>,
    failed_id: Option<String>,
    cause: Box<dyn std::error::Error>,
}

impl std::fmt::Display for Incomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut value = serde_json::json!({
            "status": "incomplete", "write_state": "unknown",
            "changes": self.changes, "reason": self.cause.to_string(),
            "next_action": "retain and inspect the draft; some status patches may already be applied; recheck before retrying",
        });
        if let Some(id) = &self.failed_id {
            value["failed_id"] = serde_json::json!(id);
        }
        write!(f, "{value}")
    }
}
impl std::error::Error for Incomplete {}

// A successful rename is an own write even if a later patch or verification fails.
pub(crate) fn apply_changes(changes: &[Change], mut apply: impl FnMut(&str) -> Result<()>) -> Result<()> {
    for (index, change) in changes.iter().enumerate() {
        apply(&change.id).map_err(|cause| Incomplete {
            changes: changes[..index].to_vec(),
            failed_id: Some(change.id.clone()),
            cause,
        })?;
    }
    Ok(())
}

/// Plan exact Markdown replacements without touching a mutable working tree.
pub(crate) fn normalize_git(
    reader: &mut crate::git_snapshot::GitReader,
    before: &crate::git_snapshot::GitView,
    candidate: &crate::git_snapshot::GitView,
    explicit: &BTreeSet<String>,
) -> Result<(Acceptance, BTreeMap<String, Vec<u8>>)> {
    let old = before.nodes.iter().map(|(id, node)| (id.clone(), node.state.clone())).collect();
    let requested: BTreeMap<_, _> = candidate.nodes.iter()
        .map(|(id, node)| (id.clone(), node.state.clone())).collect();
    let edited = candidate.nodes.iter()
        .filter(|(id, node)| before.nodes.get(*id).is_none_or(|old| old.text_hash != node.text_hash))
        .map(|(id, _)| id.clone()).collect();
    let result = normalized_states(
        &old, &requested, &before.children, &candidate.children, &edited, explicit,
    )?;
    drop(old);
    drop(edited);
    let mut patches = BTreeMap::new();
    for (id, state) in &result {
        if state != &requested[id] {
            let original = reader.bytes(candidate, id)?;
            patches.insert(id.clone(), patched_bytes(&original, &requested[id], state)
                .map_err(|e| format!("node {id}: {e}"))?);
        }
    }
    let depths = status_depths(candidate.nodes.keys(), &candidate.children)?;
    let mut ids: Vec<_> = patches.keys().cloned().collect();
    ids.sort_by_key(|id| (depths[id], id.clone()));
    drop(depths);
    let reopened_ids = ids.iter()
        .filter(|id| !explicit.contains(*id)
            && requested[*id].status != Status::InProgress
            && result[*id].status == Status::InProgress)
        .cloned().collect();
    let changes = ids.iter().map(|id| Change {
        id: id.clone(), from: requested[id].status, to: result[id].status,
        removed_reason_fields: requested[id].reasons.keys()
            .filter(|key| !result[id].reasons.contains_key(*key)).cloned().collect(),
    }).collect();
    drop(requested);
    Ok((Acceptance {
        normalized_ids: ids, reopened_ids, changes,
    }, patches))
}
