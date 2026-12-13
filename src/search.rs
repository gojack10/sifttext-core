//! Ranked lexical retrieval from the native current working-view index.
mod packet;

use crate::leviathan_search;
use crate::{Policy, Result, index, require};
use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, btree_map::Entry},
    path::{Path, PathBuf},
};

const TITLE_WEIGHT: f64 = 2.0;
const LIMIT: usize = 20;

#[derive(Debug, Serialize)]
struct Hit {
    id: String,
    name: String,
    micro_summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    matching_excerpt: Option<String>,
    path: PathBuf,
    status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    active_reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    warnings: Option<String>,
}

struct Outcome {
    total_matches: i64,
    path_template: String,
    hits: Vec<Hit>,
    rows: Vec<Value>,
}

/// Local source bodies and navigation assembled inside the same capture as ranking.
pub fn local_packet(
    policy: &Policy,
    store: &Path,
    queries: &[&str],
    under: Option<&str>,
) -> Result<String> {
    require(!queries.is_empty(), "search requires a query")?;
    let mut seen = BTreeSet::new();
    let queries: Vec<_> = queries.iter().map(|q| q.trim()).filter(|q| seen.insert(*q)).collect();
    require(
        queries.iter().map(|query| query.len()).sum::<usize>() <= 65_536,
        "oversized search",
    )?;
    Ok(index::with_current_read_only(policy, store, |tx, _| {
        let scope = match under {
            Some(prefix) => {
                let root_id = resolve_under_node(tx, prefix)?;
                Some(subtree_ids(tx, &root_id)?)
            }
            None => None,
        };
        let (total, cards) = retrieve_phrasings(tx, scope.as_ref(), &queries)?;
        let root = std::fs::canonicalize(store)?;
        let mut record_query = tx.prepare_cached("SELECT record FROM nodes WHERE id=?1")?;
        let mut make_hit = |id: &str, matching_excerpt: Option<String>| -> Result<Hit> {
            let record: String = record_query.query_row([id], |r| r.get(0))?;
            let row: Value = serde_json::from_str(&record)?;
            let status = row["status"].as_str().ok_or("invalid indexed status")?;
            let reason = match status {
                "stuck" => "blocker",
                "deferred" => "deferred_reason",
                "discarded" => "discard_reason",
                _ => "",
            };
            let text = |key| row[key].as_str().map(str::to_owned);
            Ok(Hit {
                id: id.to_owned(),
                name: text("name").ok_or("invalid indexed name")?,
                micro_summary: text("micro_summary").ok_or("invalid indexed summary")?,
                matching_excerpt,
                path: root.join("nodes").join(id).join("node.md"),
                status: status.to_owned(),
                active_reason: text(reason),
                warnings: text("warnings").filter(|s| !s.trim().is_empty()),
            })
        };
        let hits = cards
            .iter()
            .map(|c| make_hit(&c.text.id, c.text.snippet.clone()))
            .collect::<Result<Vec<_>>>()?;
        let mut parent_query = tx.prepare_cached(
            "SELECT c.source
             FROM child_links c
             WHERE c.target = ?1
               AND EXISTS (SELECT 1 FROM nodes n WHERE n.id = c.source)
             ORDER BY c.source DESC
             LIMIT 1",
        )?;
        let mut parent_cache: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut ancestor_cache: BTreeMap<String, serde_json::Map<String, Value>> =
            BTreeMap::new();
        let mut rows = Vec::new();
        for (rank, hit) in hits.iter().enumerate() {
            let mut chain = vec![hit.id.clone()];
            let mut seen = BTreeSet::from([hit.id.clone()]);
            loop {
                let current = chain.last().unwrap();
                let parent = if let Some(cached) = parent_cache.get(current) {
                    cached.clone()
                } else {
                    let found: Option<String> =
                        parent_query.query_row([current], |r| r.get(0)).optional()?;
                    parent_cache.insert(current.clone(), found.clone());
                    found
                };
                let Some(parent) = parent else {
                    break;
                };
                if !seen.insert(parent.clone()) {
                    break;
                }
                chain.push(parent);
            }
            chain.reverse();
            for (depth, id) in chain.into_iter().enumerate() {
                let mut row = if id == hit.id {
                    let mut row = serde_json::to_value(hit)?.as_object().unwrap().clone();
                    row.insert("match".into(), Value::Bool(true));
                    row
                } else if let Some(cached) = ancestor_cache.get(&id) {
                    cached.clone()
                } else {
                    let mut row = serde_json::to_value(make_hit(&id, None)?)?
                        .as_object()
                        .unwrap()
                        .clone();
                    row.remove("path");
                    ancestor_cache.insert(id.clone(), row.clone());
                    row
                };
                row.insert("hit".into(), (rank + 1).into());
                row.insert("depth".into(), depth.into());
                rows.push(Value::Object(row));
            }
        }
        drop(parent_query);
        drop(record_query);
        let path_template = root
            .join("nodes/{id}/node.md")
            .to_str()
            .ok_or("non-UTF-8 store path")?
            .to_owned();
        Outcome {
            total_matches: total,
            path_template,
            hits,
            rows,
        }
        .packet(tx)
    })?.1)
}

/// Standard reciprocal-rank fusion (k=60) over each phrasing's first 50 hits.
/// Native single-query ordering is unchanged. Exact ties prefer the best single
/// rank, then the earlier phrasing, then node ID.
fn retrieve_phrasings(
    tx: &rusqlite::Transaction<'_>,
    scope: Option<&BTreeSet<String>>,
    queries: &[&str],
) -> Result<(i64, Vec<leviathan_search::Card>)> {
    let boosts = BTreeMap::new();
    let retrieve = |query: &str, limit: usize| {
        leviathan_search::retrieve_indexed(
            tx,
            scope,
            &boosts,
            query,
            limit,
            0,
            TITLE_WEIGHT,
        )
    };
    if let [query] = queries {
        return retrieve(query, LIMIT);
    }
    let mut expressions = Vec::new();
    // Per note: score, best rank, the phrasing that gave it and that phrasing's card.
    let mut merged: BTreeMap<String, (f64, usize, usize, leviathan_search::Card)> = BTreeMap::new();
    for (phrasing, query) in queries.iter().enumerate() {
        // Alone, a query without searchable words browses every node; here it ranks nothing.
        let parsed = crate::leviathan_query::Query::parse(query);
        let Some(positive) = parsed.fts() else { continue };
        let mut expression = format!("{{title body}} : ({positive})");
        if let Some(negative) = parsed.not_fts() {
            expression = format!("({expression}) NOT ({negative})");
        }
        expressions.push(format!("({expression})"));
        let (_, cards) = retrieve(query, crate::relevance::MAX_LIMIT)?;
        for (index, card) in cards.into_iter().enumerate() {
            let rank = index + 1;
            let vote = 1.0 / (60.0 + rank as f64);
            match merged.entry(card.text.id.clone()) {
                Entry::Occupied(mut entry) => {
                    let note = entry.get_mut();
                    note.0 += vote;
                    if rank < note.1 {
                        (note.1, note.2, note.3) = (rank, phrasing, card);
                    }
                }
                Entry::Vacant(entry) => {
                    entry.insert((vote, rank, phrasing, card));
                }
            }
        }
    }
    // Exact union count, not the sum of per-query counts or a page-size estimate.
    let total = if expressions.is_empty() {
        0
    } else if let Some(scope) = scope {
        tx.query_row(
            "SELECT count(*) FROM search_ids
             WHERE id IN (SELECT value FROM json_each(?1)) AND rowid IN
             (SELECT rowid FROM search_fts WHERE search_fts MATCH ?2)",
            rusqlite::params![serde_json::to_string(scope)?, expressions.join(" OR ")],
            |row| row.get(0),
        )?
    } else {
        tx.query_row(
            "SELECT count(*) FROM search_fts WHERE search_fts MATCH ?1",
            [expressions.join(" OR ")],
            |row| row.get(0),
        )?
    };
    let mut ordered: Vec<_> = merged.into_values().collect();
    ordered.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1))
        .then(a.2.cmp(&b.2)).then(a.3.text.id.cmp(&b.3.text.id)));
    let cards = ordered.into_iter().take(LIMIT).enumerate()
        .map(|(index, note)| {
            let mut card = note.3;
            card.rank = Some(index + 1);
            card.relevance = None; // BM25 scores from different phrasings are not comparable.
            card
        }).collect();
    Ok((total, cards))
}

fn resolve_under_node(
    tx: &rusqlite::Transaction<'_>,
    prefix: &str,
) -> Result<String> {
    if prefix.is_empty()
        || prefix.len() > 36
        || !prefix.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
    {
        return Err("UUID prefix absent or ambiguous".into());
    }
    let matches: Vec<String> = tx
        .prepare_cached("SELECT id FROM nodes WHERE id>=?1 AND id<?2 ORDER BY id LIMIT 2")?
        .query_map(rusqlite::params![prefix, format!("{prefix}g")], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    require(
        matches.len() == 1 && matches[0].starts_with(prefix),
        "UUID prefix absent or ambiguous",
    )?;
    Ok(matches.into_iter().next().unwrap())
}

fn subtree_ids(tx: &rusqlite::Transaction<'_>, root_id: &str) -> Result<BTreeSet<String>> {
    let mut stmt = tx.prepare_cached(
        "WITH RECURSIVE subtree(id) AS (
             SELECT ?1
             UNION
             SELECT c.target
             FROM child_links c
             JOIN subtree s ON c.source = s.id
             WHERE EXISTS (SELECT 1 FROM nodes n WHERE n.id = c.target)
         )
         SELECT id FROM subtree",
    )?;
    Ok(stmt
        .query_map([root_id], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?)
}

impl Outcome {
    fn cli_value(&self) -> Value {
        let path_template = &self.path_template;
        let mut output = serde_json::json!({"total_matches": self.total_matches});
        let mut warnings = BTreeMap::new();
        let mut rows = Vec::new();
        let mut chain = Vec::new();
        for source in &self.rows {
            if source["depth"] == 0 {
                chain.clear();
            }
            chain.push(source);
            if let (Some(id), Some(warning)) = (source["id"].as_str(), source["warnings"].as_str())
            {
                warnings.entry(id).or_insert(warning);
            }
            if source["match"] != true {
                continue;
            }
            let mut row = source.as_object().unwrap().clone();
            for key in ["hit", "depth", "match", "path", "active_reason", "warnings"] {
                row.remove(key);
            }
            let context =
                |source: &Value| source["id"].as_str().unwrap_or("unavailable").to_owned();
            if chain.len() > 1 {
                row.insert("root".into(), context(chain[0]).into());
                row.insert("parent".into(), context(chain[chain.len() - 2]).into());
            }
            // Upstream snippets are query-specific; don't repeat text already shown intact.
            if let Some(excerpt) = row.get("matching_excerpt").and_then(Value::as_str) {
                let flat = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
                let excerpt = flat(excerpt.trim_matches('…'));
                if ["name", "micro_summary"]
                    .iter()
                    .any(|key| flat(row[*key].as_str().unwrap()).contains(&excerpt))
                {
                    row.remove("matching_excerpt");
                }
            }
            rows.push(Value::Object(row));
        }
        // Guardrails apply along every readable ancestor chain, once per source.
        // Oversized guidance becomes an explicit mandatory source read, never a clipped warning.
        for (id, warning) in warnings {
            if warning.len() > 512 && crate::token_count::ordinary(warning) > 512 {
                output[format!("must_read_warnings_{id}")] =
                    path_template.replace("{id}", id).into();
            } else {
                output[format!("warnings_{id}")] = warning.into();
            }
        }
        output["rows"] = rows.into();
        output
    }
}
