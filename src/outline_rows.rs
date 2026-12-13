// Pure graph-to-outline-row projection: authored preorder, coverage membership, counts, guardrails.
//
// One complete logical forest in, one metadata-plus-rows document out. No Markdown parsing, no
// SQLite hydration, no file access, no LEAN encoding and no token measurement. The later integrated
// outline operation feeds these rows to the accepted renderer and adds its own generated-view costs;
// this contribution stops exactly where a row stops being a scalar navigation record.
//
// Hierarchy comes only from authored-order `children`. Input array order is never traversal order,
// and no parent pointer is repeated in a row. Authored fields a row must not carry (scope,
// content except as a resolved guard, timestamps, parents, backlinks, and any `ruled_out`
// text, which the target Core does not have) are ignored here and never emitted.
//
// Library and standalone observers share this projection. Artifact observers use the prepared
// forest directly; the row observer retains the one-request entry point.

use serde::{Deserialize, Serialize};
use crate::{status::Status, uuid};
use std::collections::{HashMap, HashSet};

pub(crate) const PATH_TEMPLATE: &str = "nodes/{id}/node.md";

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Coverage {
    Shallow,
    Full,
    Asc,
}

/// One complete logical node record. Only the fields a row can carry are typed; every other
/// authored field is ignored, so a real hydrated record needs no stripping before projection.
#[derive(Deserialize, Serialize)]
pub(crate) struct Node {
    pub id: String,
    pub name: String,
    pub status: Status,
    pub micro_summary: String,
    pub children: Vec<String>,
    #[serde(default, deserialize_with = "text")]
    pub kind: Option<String>,
    #[serde(default)]
    pub warnings: Option<String>,
    #[serde(default)]
    pub blocker: Option<String>,
    #[serde(default)]
    pub deferred_reason: Option<String>,
    #[serde(default)]
    pub discard_reason: Option<String>,
}

/// `kind` is display metadata the source grammar does not type. A value of any
/// other JSON type stays opaque, as all unknown metadata does, and the row shows none.
fn text<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(text) => Some(text),
        _ => None,
    })
}

#[derive(Serialize)]
pub(crate) struct Row<'a> {
    pub depth: usize,
    pub id: &'a str,
    /// Always keyed, so rows keep one column order; a node without a kind shows null.
    pub kind: Option<&'a str>,
    pub name: &'a str,
    pub status: Status,
    pub children: usize,
    pub descendants: usize,
    pub micro_summary: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warnings: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub blocker: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deferred_reason: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub discard_reason: Option<&'a str>,
}

/// Identity, ownership and authored-text guards over the complete input forest, including nodes
/// this owner never displays. Nothing here is repaired: an invalid store is rejected.
fn index<'a>(nodes: &'a [Node]) -> Result<Forest<'a>, String> {
    let mut forest = Forest {
        nodes: HashMap::new(),
        parents: HashMap::new(),
        preorder: Vec::with_capacity(nodes.len()),
        descendants: HashMap::with_capacity(nodes.len()),
    };
    for node in nodes {
        if !uuid(&node.id) {
            return Err(format!("malformed node id {:?}", node.id));
        }
        if forest.nodes.insert(node.id.as_str(), node).is_some() {
            return Err(format!("duplicate node id {}", node.id));
        }
    }
    for node in nodes {
        let mut listed = HashSet::new();
        for child in &node.children {
            if !listed.insert(child.as_str()) {
                return Err(format!("node {} lists child {child} twice", node.id));
            }
            if !uuid(child) {
                return Err(format!(
                    "node {} has a malformed child id {child:?}",
                    node.id
                ));
            }
            if !forest.nodes.contains_key(child.as_str()) {
                return Err(format!("node {} names missing child {child}", node.id));
            }
            if forest
                .parents
                .insert(child.as_str(), node.id.as_str())
                .is_some()
            {
                return Err(format!("child {child} has more than one parent"));
            }
        }
    }
    Ok(forest)
}

impl<'a> Forest<'a> {
    pub(crate) fn indexed_rows(&self) -> impl Iterator<Item = (&'a Node, Option<&'a str>, Row<'a>)> + '_ {
        self.preorder.iter().map(|&(node, depth)| {
            (node, self.parents.get(node.id.as_str()).copied(), row(node, depth, &self.descendants))
        })
    }

    /// Draft retrieval projects authored fields without imposing submit-only status/body rules.
    /// Structural failures remain explicit: callers must publish a refusal view, not stale rows.
    pub(crate) fn draft(nodes: &'a [Node]) -> Result<Self, String> {
        let mut forest = index(nodes)?;
        let mut pending = Vec::new();
        for node in nodes {
            if forest.parents.contains_key(node.id.as_str()) {
                continue;
            }
            pending.push((node, 0));
            while let Some((node, depth)) = pending.pop() {
                forest.preorder.push((node, depth));
                pending.extend(
                    node.children
                        .iter()
                        .rev()
                        .map(|id| (forest.nodes[id.as_str()], depth + 1)),
                );
            }
        }
        if forest.preorder.len() != nodes.len() {
            return Err("cycle in supplied forest".to_owned());
        }
        for (node, _) in forest.preorder.iter().rev() {
            let total = node
                .children
                .iter()
                .map(|id| 1 + forest.descendants[id.as_str()])
                .sum();
            forest.descendants.insert(node.id.as_str(), total);
        }
        Ok(forest)
    }
}

fn row<'a>(node: &'a Node, depth: usize, descendants: &HashMap<&'a str, usize>) -> Row<'a> {
    Row {
        depth,
        id: &node.id,
        kind: nonempty(node.kind.as_deref()),
        name: &node.name,
        status: node.status,
        children: node.children.len(),
        descendants: descendants[node.id.as_str()],
        micro_summary: &node.micro_summary,
        warnings: nonempty(node.warnings.as_deref()),
        blocker: active_reason(node, "blocker"),
        deferred_reason: active_reason(node, "deferred_reason"),
        discard_reason: active_reason(node, "discard_reason"),
    }
}

pub(crate) struct Forest<'a> {
    nodes: HashMap<&'a str, &'a Node>,
    parents: HashMap<&'a str, &'a str>,
    preorder: Vec<(&'a Node, usize)>,
    descendants: HashMap<&'a str, usize>,
}

/// The active-reason key an accepted status requires. Mirrors the authored status model in
/// `src/status.rs`, whose own mapping is private to that crate module.
fn required_reason(status: Status) -> Option<&'static str> {
    match status {
        Status::Stuck => Some("blocker"),
        Status::Deferred => Some("deferred_reason"),
        Status::Discarded => Some("discard_reason"),
        Status::NotExamined | Status::InProgress | Status::Resolved => None,
    }
}

fn reason_field<'a>(node: &'a Node, key: &str) -> Option<&'a str> {
    let value = match key {
        "blocker" => &node.blocker,
        "deferred_reason" => &node.deferred_reason,
        "discard_reason" => &node.discard_reason,
        _ => return None,
    };
    value.as_deref()
}

/// Active reasons only: a reason key that the node's own status does not carry is never emitted,
/// even when the record still holds text for it.
fn active_reason<'a>(node: &'a Node, key: &str) -> Option<&'a str> {
    if required_reason(node.status) != Some(key) {
        return None;
    }
    reason_field(node, key)
}

/// An empty optional authored field is absent from a row; a nonempty one is preserved exactly.
fn nonempty(text: Option<&str>) -> Option<&str> {
    text.filter(|value| !value.is_empty())
}
