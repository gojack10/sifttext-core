// Adapted Leviathan src/index.rs:63-73 and src/query.rs:438-566 at
// 702ea92dc4695de00c488a66b43d75419bbb78e8 (Apache-2.0).
// Reuses accepted query, relevance and card regions. Differences: a caller's
// checked SQLite transaction/UUID rows replace Store/file stamps; one bounded
// permitted group replaces fuzzy groups; no fallback, dates or custom filters.
// Synthetic names are inert hashed group tokens, preserving upstream column
// lengths without removing real authored text or making group labels searchable.
// See THIRD_PARTY.md in this directory for the adaptation boundary.
use crate::{Result, card, leviathan_query::Query, relevance};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

pub struct Document<'a> {
    pub id: &'a str,
    pub title: &'a str,
    pub body: &'a str,
    pub permitted: bool,
    pub boost: f64,
}

#[derive(Debug, Serialize)]
pub struct Card {
    #[serde(flatten)]
    pub text: card::Card,
    pub group: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rank: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relevance: Option<f64>,
}

// Upstream text::fnv1a/group_token, one group part (no separators needed).
fn group_token(key: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in key.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x100_0000_01b3);
    }
    format!("g{h:016x}")
}

pub(crate) fn permitted_group() -> String { group_token("permitted") }

/// Maintain only verified text. No query, scope, permission, or boost persists.
pub fn maintain(tx: &Transaction<'_>, documents: &[Document<'_>]) -> Result<BTreeMap<i64, usize>> {
    // Content-backed FTS lets SQLite verify postings against their stored text;
    // compare that text to the complete checked source, never trust a version stamp.
    const SCHEMA: &str = "CREATE VIRTUAL TABLE search_fts USING fts5(title,body,names,tags, tokenize='porter unicode61')";
    let schema: Option<String> = tx
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name='search_fts'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if schema.as_deref() != Some(SCHEMA) {
        tx.execute_batch("DROP TABLE IF EXISTS search_fts;")?;
        tx.execute_batch(SCHEMA)?;
    }
    // This FTS5 command checks content/posting checksums without changing pages.
    // Corruption is an explicit error; no damaged result is labeled current.
    tx.execute(
        "INSERT INTO search_fts(search_fts) VALUES ('integrity-check')",
        [],
    )?;
    let existing: BTreeMap<i64, Vec<String>> = tx
        .prepare("SELECT rowid,title,body,names,tags FROM search_fts ORDER BY rowid")?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                (1..5).map(|i| r.get(i)).collect::<rusqlite::Result<_>>()?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;
    // Stable identities prevent a middle UUID insertion from rewriting unrelated
    // postings. Ordering for browse remains the caller's upstream logical order.
    tx.execute_batch("CREATE TABLE IF NOT EXISTS search_ids (rowid INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE)")?;
    let ids: BTreeMap<String, i64> = tx
        .prepare("SELECT id,rowid FROM search_ids")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut next = existing
        .keys()
        .copied()
        .chain(ids.values().copied())
        .max()
        .unwrap_or(0)
        .max(0);
    let mut by_rowid = BTreeMap::new();
    for (i, doc) in documents.iter().enumerate() {
        let rowid = match ids.get(doc.id).filter(|n| **n > 0) {
            Some(n) => *n,
            None => {
                next = next.checked_add(1).ok_or("search rowid overflow")?;
                next
            }
        };
        crate::require(
            by_rowid.insert(rowid, i).is_none(),
            "duplicate searchable identity",
        )?;
    }
    let token = group_token("permitted");
    let (mut removed, mut updated) = (0usize, 0usize);
    for rowid in existing
        .keys()
        .filter(|rowid| !by_rowid.contains_key(rowid))
    {
        tx.execute("DELETE FROM search_fts WHERE rowid=?1", [rowid])?;
        removed += 1;
    }
    for (id, rowid) in &ids {
        if by_rowid.get(rowid).is_none_or(|i| documents[*i].id != id) {
            tx.execute("DELETE FROM search_ids WHERE id=?1", [id])?;
        }
    }
    for (&rowid, &i) in &by_rowid {
        let doc = &documents[i];
        tx.execute("INSERT INTO search_ids(rowid,id) VALUES (?1,?2) ON CONFLICT(rowid) DO UPDATE SET id=excluded.id WHERE id<>excluded.id", params![rowid,doc.id])?;
        let wanted = [doc.title.trim(), doc.body, &token, &token];
        if !existing
            .get(&rowid)
            .is_some_and(|values| values.iter().map(String::as_str).eq(wanted))
        {
            updated += 1;
            tx.execute("DELETE FROM search_fts WHERE rowid=?1", [rowid])?;
            tx.execute(
                "INSERT INTO search_fts(rowid,title,body,names,tags) VALUES (?1,?2,?3,?4,?4)",
                params![rowid, doc.title.trim(), doc.body, token],
            )?;
        }
    }
    if std::env::var_os("SIFTTEXT_RETRIEVAL_TRACE").is_some() {
        eprintln!(
            "retrieval-postings {}",
            serde_json::json!({"updated":updated,"removed":removed,"verified":documents.len()})
        );
    }
    Ok(by_rowid)
}

/// Native full-worktree maintenance. The source ledger, not a complete reread of
/// stored bodies, selects changed inputs. Acceptance validation remains separate.
pub(crate) fn initialize_incremental(tx: &Transaction<'_>) -> Result<()> {
    tx.execute_batch("CREATE VIRTUAL TABLE IF NOT EXISTS search_fts USING fts5(title,body,names,tags, tokenize='porter unicode61');
        CREATE TABLE IF NOT EXISTS search_ids (rowid INTEGER PRIMARY KEY, id TEXT NOT NULL UNIQUE);")?;
    Ok(())
}
/// A compiled generation keeps the full positional index but only one stored
/// copy of the node body. SQLite fetches snippet/content columns from the
/// primary record. Keep Rust's Unicode title trimming in the rowid map.
pub(crate) fn initialize_compiled(tx: &Transaction<'_>) -> Result<()> {
    let token = group_token("permitted");
    tx.execute_batch(&format!("CREATE TABLE search_ids(rowid INTEGER PRIMARY KEY,id TEXT NOT NULL UNIQUE,title TEXT NOT NULL);
        CREATE VIEW search_projection AS SELECT i.rowid AS rowid,i.title AS title,
        n.micro_summary||char(10)||n.scope||char(10)||json_extract(n.record,'$.content') AS body,
        '{token}' AS names,'{token}' AS tags FROM search_ids i JOIN nodes n ON n.id=i.id;
        CREATE VIRTUAL TABLE search_fts USING fts5(title,body,names,tags,tokenize='porter unicode61',content='search_projection',content_rowid='rowid');"))?;
    Ok(())
}

pub(crate) fn external(tx: &Transaction<'_>) -> Result<bool> {
    Ok(tx.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM main.sqlite_schema WHERE type='view' AND name='search_projection')",
    )?.query_row([], |row| row.get(0))?)
}

pub(crate) fn set_compiled(tx: &Transaction<'_>, id: &str, title: &str, body: &str) -> Result<()> {
    let title = title.trim();
    let rowid: i64 = tx.prepare_cached("INSERT INTO search_ids(id,title) VALUES(?1,?2) ON CONFLICT(id) DO UPDATE SET title=excluded.title RETURNING rowid")?.query_row(params![id,title], |r| r.get(0))?;
    tx.prepare_cached("INSERT INTO search_fts(rowid,title,body,names,tags) VALUES(?1,?2,?3,?4,?4)")?
        .execute(params![rowid,title,body,group_token("permitted")])?;
    Ok(())
}

pub(crate) fn unindex_old(tx: &Transaction<'_>, id: &str) -> Result<()> {
    // Before changing the record, supply the text which produced its postings.
    tx.prepare_cached("INSERT INTO search_fts(search_fts,rowid,title,body,names,tags) SELECT 'delete',rowid,title,body,names,tags FROM search_projection WHERE rowid=(SELECT rowid FROM search_ids WHERE id=?1)")?.execute([id])?;
    Ok(())
}

pub(crate) fn remove_one(tx: &Transaction<'_>, id: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM search_fts WHERE rowid=(SELECT rowid FROM search_ids WHERE id=?1)",
        [id],
    )?;
    tx.execute("DELETE FROM search_ids WHERE id=?1", [id])?;
    Ok(())
}
/// Append to an empty index in UUID order, using the same identities and text as maintain_one.
pub(crate) fn insert_new(tx: &Transaction<'_>, id: &str, title: &str, body: &str) -> Result<()> {
    let rowid = tx.prepare_cached("INSERT INTO search_ids(id) VALUES (?1)")?.insert([id])?;
    tx.prepare_cached("INSERT INTO search_fts(rowid,title,body,names,tags) VALUES (?1,?2,?3,?4,?4)")?
        .execute(params![rowid, title.trim(), body, group_token("permitted")])?;
    Ok(())
}
pub(crate) fn maintain_one(tx: &Transaction<'_>, id: &str, title: &str, body: &str) -> Result<()> {
    let title = title.trim();
    let old: Option<(i64, String, String)> = tx.query_row(
        "SELECT i.rowid,f.title,f.body FROM search_ids AS i JOIN search_fts AS f ON f.rowid=i.rowid WHERE i.id=?1",
        [id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    if old
        .as_ref()
        .is_some_and(|(_, t, b)| t == title && b == body)
    {
        return Ok(());
    }
    tx.execute("INSERT OR IGNORE INTO search_ids(id) VALUES (?1)", [id])?;
    let rowid: i64 = tx.query_row("SELECT rowid FROM search_ids WHERE id=?1", [id], |r| {
        r.get(0)
    })?;
    tx.execute("DELETE FROM search_fts WHERE rowid=?1", [rowid])?;
    tx.execute(
        "INSERT INTO search_fts(rowid,title,body,names,tags) VALUES (?1,?2,?3,?4,?4)",
        params![rowid, title, body, group_token("permitted")],
    )?;
    Ok(())
}

/// Same accepted Leviathan query/ranking/snippet pipeline over persisted input.
/// Permissions and boosts remain invocation-local. Only page bodies are decoded.
pub(crate) fn retrieve_indexed(
    tx: &Transaction<'_>,
    scope: Option<&BTreeSet<String>>,
    boosts: &BTreeMap<String, f64>,
    query: &str,
    limit: usize,
    offset: usize,
    title_weight: f64,
) -> Result<(i64, Vec<Card>)> {
    let parsed = Query::parse(query);
    let limit = limit.clamp(1, relevance::MAX_LIMIT);
    let mut total = 0;
    let page = if parsed.is_empty() {
        if let Some(scope) = scope {
            let permitted = serde_json::to_string(scope)?;
            total = tx.query_row(
                "SELECT count(*) FROM search_ids WHERE id IN (SELECT value FROM json_each(?1))",
                [&permitted],
                |r| r.get(0),
            )?;
            tx.prepare("SELECT rowid FROM search_ids WHERE id IN (SELECT value FROM json_each(?1)) ORDER BY id DESC LIMIT ?2 OFFSET ?3")?
                .query_map(params![permitted, limit as i64, offset as i64], |r| Ok((r.get::<_, i64>(0)?, None, None)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        } else {
            total = tx.query_row("SELECT count(*) FROM search_ids", [], |r| r.get(0))?;
            tx.prepare("SELECT rowid FROM search_ids ORDER BY id DESC LIMIT ?1 OFFSET ?2")?
                .query_map(params![limit as i64, offset as i64], |r| Ok((r.get::<_, i64>(0)?, None, None)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        }
    } else {
        // Every row in search_fts carries the single synthetic permitted group
        // token with zero BM25 weight; intersecting its full-corpus posting list
        // changes neither candidate membership nor scores.
        let positive = parsed.fts().unwrap();
        let mut expr = format!("{{title body}} : ({positive})");
        if let Some(negative) = parsed.not_fts() {
            expr = format!("({expr}) NOT ({negative})");
        }
        let overfetch = ((offset + limit) * 10).max(100) as i64;
        let permitted = scope.map(serde_json::to_string).transpose()?;
        let scope_filter = if permitted.is_some() {
            "AND rowid IN (SELECT rowid FROM search_ids WHERE id IN (SELECT value FROM json_each(?4)))"
        } else {
            ""
        };
        let parameters: [&dyn rusqlite::ToSql; 3] = [&expr, &overfetch, &title_weight];
        let parameters = rusqlite::params_from_iter(
            parameters.into_iter().chain(permitted.as_ref().map(|ids| ids as &dyn rusqlite::ToSql)),
        );
        let candidates = tx
            .prepare(&format!(
                "WITH hits AS MATERIALIZED (
            SELECT rowid,bm25(search_fts,?3,1.0,0.5,0.0) AS score FROM search_fts
            WHERE search_fts MATCH ?1 {scope_filter})
            SELECT rowid,score,count(*) OVER () FROM hits ORDER BY score LIMIT ?2",
            ))?
            .query_map(parameters, |r| {
                total = r.get(2)?;
                Ok((r.get::<_, i64>(0)?, r.get::<_, f64>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let hits = if boosts.is_empty() {
            candidates
                .into_iter()
                .map(|(rowid, bm25)| relevance::Hit {
                    rowid,
                    bm25,
                    boost: 1.0,
                    date: None,
                })
                .collect()
        } else {
            let mut id_query = tx.prepare_cached("SELECT id FROM search_ids WHERE rowid=?1")?;
            candidates
                .into_iter()
                .map(|(rowid, bm25)| {
                    let id: String = id_query.query_row([rowid], |r| r.get(0))?;
                    Ok(relevance::Hit {
                        rowid,
                        bm25,
                        boost: *boosts.get(&id).unwrap_or(&1.0),
                        date: None,
                    })
                })
                .collect::<Result<Vec<_>>>()?
        };
        relevance::page(&hits, limit, offset)
            .results
            .into_iter()
            .map(|r| (r.rowid, Some(r.rank), Some(r.relevance)))
            .collect()
    };
    let highlight = parsed.highlight();
    let mut card_query = tx.prepare_cached(
        "SELECT i.id,f.title,f.body FROM search_ids AS i JOIN search_fts AS f ON f.rowid=i.rowid WHERE i.rowid=?1",
    )?;
    let cards = page
        .into_iter()
        .map(|(rowid, rank, relevance)| {
            let (id, title, body): (String, String, String) =
                card_query.query_row([rowid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            let mut text = card::build(&id, &title, &body, &highlight, 300);
            let shown = text.title.iter().cloned().collect::<Vec<_>>();
            text.snippet = crate::snippet::select(&[body], &highlight, &shown, 300);
            Ok(Card {
                text,
                group: "permitted",
                rank,
                relevance,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok((total, cards))
}

pub fn retrieve(
    tx: &Transaction<'_>,
    documents: &[Document<'_>],
    query: &str,
    limit: usize,
    offset: usize,
    title_weight: f64,
) -> Result<(i64, Vec<Card>)> {
    let by_rowid = maintain(tx, documents)?;
    // Invocation-only permissions and weights never enter persisted postings.
    // All synthetic group columns keep their upstream lengths and zero tag weight.
    let permitted: String = serde_json::to_string(
        &by_rowid
            .iter()
            .filter(|(_, i)| documents[**i].permitted)
            .map(|(rowid, _)| *rowid)
            .collect::<Vec<_>>(),
    )?;
    let parsed = Query::parse(query);
    let limit = limit.clamp(1, relevance::MAX_LIMIT);
    let mut total = 0;
    let page = if parsed.is_empty() {
        // Upstream browse: date DESC,rowid DESC; mapping here has no dates.
        let rowids_by_position: BTreeMap<_, _> =
            by_rowid.iter().map(|(rowid, i)| (*i, *rowid)).collect();
        let rowids: Vec<_> = rowids_by_position
            .iter()
            .rev()
            .filter(|(i, _)| documents[**i].permitted)
            .map(|(_, rowid)| *rowid)
            .collect();
        total = rowids.len() as i64;
        rowids
            .into_iter()
            .skip(offset)
            .take(limit)
            .map(|rowid| (rowid, None, None))
            .collect::<Vec<_>>()
    } else {
        let positive = parsed.fts().unwrap();
        let mut expr = format!(
            "tags : \"{}\" AND {{title body}} : ({positive})",
            group_token("permitted")
        );
        if let Some(negative) = parsed.not_fts() {
            expr = format!("({expr}) NOT ({negative})");
        }
        let overfetch = ((offset + limit) * 10).max(100) as i64;
        // Exact upstream candidate cutoff/count window, before boosts and paging.
        let hits = tx
            .prepare(
                "WITH hits AS MATERIALIZED (
                    SELECT rowid,bm25(search_fts,?4,1.0,0.5,0.0) AS score FROM search_fts
                    WHERE search_fts MATCH ?1 AND rowid IN (SELECT value FROM json_each(?3)))
                 SELECT rowid,score,count(*) OVER () FROM hits ORDER BY score LIMIT ?2",
            )?
            .query_map(params![expr, overfetch, permitted, title_weight], |row| {
                total = row.get(2)?;
                let rowid: i64 = row.get(0)?;
                Ok(relevance::Hit {
                    rowid,
                    bm25: row.get(1)?,
                    boost: documents[by_rowid[&rowid]].boost,
                    date: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        relevance::page(&hits, limit, offset)
            .results
            .into_iter()
            .map(|r| (r.rowid, Some(r.rank), Some(r.relevance)))
            .collect()
    };
    let highlight = parsed.highlight();
    let cards = page
        .into_iter()
        .map(|(rowid, rank, relevance)| {
            let doc = &documents[by_rowid[&rowid]];
            let mut text = card::build(doc.id, doc.title, doc.body, &highlight, 300);
            // The integrated upstream mapping is title=[title], text=[body],
            // unlike the pure card helper's text=[title,body]. A clipped long
            // title must not enter the snippet pool merely because it is indexed.
            let shown = text.title.iter().cloned().collect::<Vec<_>>();
            text.snippet = crate::snippet::select(&[doc.body.to_owned()], &highlight, &shown, 300);
            Card {
                text,
                group: "permitted",
                rank,
                relevance,
            }
        })
        .collect();
    Ok((total, cards))
}
