//! Git discovers working changes; immutable objects and unchanged derived rows are reused.
use super::git::{Checkpoint, Objects, Snapshot, Source, attested_clean_main, include_parents};
use super::{identity, processing_identity, working_path};
use crate::{Policy, Result, require};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, params, types::ValueRef};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[path = "fresh.rs"]
mod fresh;

const SCHEMA: &str = "sifttext-index/7";
#[derive(Default)]
struct Work {
    refreshed: bool,
    source_rows_examined: u64,
    source_rows_changed: u64,
    nodes_parsed: u64,
    files_hashed: u64,
    hash_reused: u64,
    nodes_main_reused: u64,
    nodes_donor_reused: u64,
    outline_rows_written: u64,
    node_link_writes: u64,
    node_link_extract_us: u128,
    node_link_refresh_us: u128,
    refresh_lock_wait_us: u128,
    sql_writer_held_us: u128,
    source_diff_us: u128,
    source_publish_us: u128,
    outline_refresh_us: u128,
}
impl Drop for Work {
    fn drop(&mut self) {
        crate::token_count::release();
        crate::release_unused_memory();
        if std::env::var_os("SIFTTEXT_RETRIEVAL_TRACE").is_some() {
            eprintln!("index-work {}", json!({
                "path":if self.refreshed {"refresh"} else {"warm"},
                "source_rows_examined":self.source_rows_examined,
                "source_rows_changed":self.source_rows_changed,
                "nodes_parsed":self.nodes_parsed,"nodes_main_reused":self.nodes_main_reused,
                "files_hashed":self.files_hashed,"hash_reused":self.hash_reused,
                "nodes_donor_reused":self.nodes_donor_reused,"outline_rows_written":self.outline_rows_written,
                "node_link_writes":self.node_link_writes,"node_link_extract_us":self.node_link_extract_us,
                "node_link_refresh_us":self.node_link_refresh_us,
                "refresh_lock_wait_us":self.refresh_lock_wait_us,"sql_writer_held_us":self.sql_writer_held_us,
                "source_diff_us":self.source_diff_us,"source_publish_us":self.source_publish_us,
                "outline_refresh_us":self.outline_refresh_us
            }));
        }
    }
}

fn source(connection: &Connection, path: &Path) -> Result<Source> {
    let encoded: Vec<u8> = connection.query_row("SELECT signature FROM expected_sources WHERE path=?1", [path.to_str().ok_or("non-UTF-8 path")?], |r| r.get(0))?;
    Source::decode(&encoded)
}
fn bytes(connection: &Connection, objects: &mut Objects<'_>, p: &Path) -> Result<Vec<u8>> {
    objects.source_bytes(p, &source(connection, p)?)
}

fn raw_hash(text: &str) -> Option<[u8; 32]> {
    if text.len() != 64 { return None }
    let mut hash = [0; 32];
    let digit = |c| match c { b'0'..=b'9' => Some(c - b'0'), b'a'..=b'f' => Some(c - b'a' + 10), _ => None };
    for (byte, pair) in hash.iter_mut().zip(text.as_bytes().chunks_exact(2)) {
        *byte = digit(pair[0])? * 16 + digit(pair[1])?;
    }
    Some(hash)
}

// Reuse committed bytes by object identity, and dirty bytes by exact native identity.
fn version(
    connection: &mut Connection,
    snapshot: &Snapshot,
    reuse: bool,
    accepted_version: Option<&str>,
    indexed_working: Option<&str>,
    work: &mut Work,
) -> Result<(String, bool)> {
    use crate::source_version::{self, Part};
    let scoped = snapshot.stage(connection, &snapshot.repo, indexed_working)?;
    let mut version = source_version::start();
    let mut objects = Objects::new(&snapshot.repo);
    let tx = connection.transaction()?;
    let mut known = tx.prepare("SELECT signature,content_hash FROM sources WHERE path=?1")?;
    // Acceptance already hashed this exact immutable tree. Staging still
    // discovers the Git delta, but only missing file hashes need native work;
    // do not fold every unchanged source into the same content identity again.
    let mut entries = tx.prepare(if accepted_version.is_some() {
        "SELECT path,signature,content_hash FROM expected_sources WHERE content_hash IS NULL AND substr(signature,1,2)=x'0101' ORDER BY ordering"
    } else {
        "SELECT path,signature,content_hash FROM expected_sources ORDER BY ordering"
    })?;
    let mut rows = entries.query([])?;
    let mut update = tx.prepare("UPDATE expected_sources SET content_hash=?2 WHERE path=?1")?;
    while let Some(row) = rows.next()? {
        work.source_rows_examined += 1;
        let path: String = row.get(0)?;
        let p = Path::new(&path);
        let encoded: Vec<u8> = row.get(1)?;
        let source = Source::decode(&encoded)?;
        let immutable: Option<String> = row.get(2)?;
        let hash = match source.kind {
            0 => None,
            1 => {
                let cached = if let Some(hash) = immutable.as_deref().and_then(raw_hash) {
                    Some(hash)
                } else if reuse {
                    known.query_row([path.as_str()], |row| {
                        let (ValueRef::Blob(signature), ValueRef::Text(hash)) = (row.get_ref(0)?, row.get_ref(1)?) else { return Ok(None) };
                        Ok((Source::decode(signature).ok().as_ref() == Some(&source))
                            .then(|| std::str::from_utf8(hash).ok().and_then(raw_hash)).flatten())
                    }).optional()?.flatten()
                } else { None };
                Some(if let Some(hash) = cached {
                    work.hash_reused += 1;
                    hash
                } else {
                    let bytes = objects.source_bytes(p, &source)?;
                    work.files_hashed += 1;
                    Sha256::digest(&bytes).into()
                })
            }
            2 => {
                let target = source.target.as_ref().and_then(|p| p.to_str()).ok_or("invalid link target")?;
                Some(Sha256::digest(target.as_bytes()).into())
            }
            _ => return Err("invalid source kind".into()),
        };
        if accepted_version.is_none() && crate::coherent_capture::authored_path(p) {
            let part = match source.kind {
                0 => Part::Directory,
                1 => Part::File { len: source.size, hash: hash.as_ref().ok_or("missing file hash")? },
                2 => Part::Link {
                    len: source.target.as_ref().and_then(|p| p.to_str()).ok_or("invalid link target")?.len() as u64,
                    hash: hash.as_ref().ok_or("missing link hash")?,
                },
                _ => unreachable!(),
            };
            source_version::add(&mut version, p, part)?;
        }
        let hash = hash.map(|hash| {
            let hash: sha2::digest::Output<Sha256> = hash.into();
            format!("{hash:x}")
        });
        update.execute(params![path, hash])?;
        if immutable != hash && let Some(blob) = &source.blob {
            tx.execute("UPDATE git_sources SET content_hash=?2 WHERE path=?1 AND oid=?3", params![path, hash, blob])?;
        }
    }
    drop(rows);
    drop(entries);
    drop(known);
    drop(update);
    tx.commit()?;
    let version = accepted_version.map(str::to_owned)
        .unwrap_or_else(|| format!("{:x}", version.finalize()));
    Ok((version, scoped))
}

fn safe_regular(path: &Path) -> Result<()> {
    let m = fs::symlink_metadata(path)?;
    require(m.is_file() && m.nlink() == 1, "unsafe derived cache file")
}
// A knowledge view is a Git root. Refuse other folders before writing derived
// state there; Snapshot::read still confirms the exact top level.
fn knowledge_root(path: &Path) -> Result<PathBuf> {
    let root = working_path(path, None)?;
    require(fs::symlink_metadata(root.join(".git")).is_ok(), "knowledge view must be its Git root")?;
    Ok(root)
}
fn preparation_required(root: &Path) -> String {
    format!("derived data requires update preparation, not a read-time rebuild. Run `sifttext index {}` (managed installation: `sifttext update --prepare`), then retry", root.display())
}
// Only preparation creates the index. Reads open an existing one.
fn cache_directory(root: &Path, create: bool) -> Result<PathBuf> {
    let directory = root.join(".sifttext");
    if create {
        match fs::create_dir(&directory) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.into()),
        }
    }
    crate::real_dir(&directory)?;
    Ok(directory)
}

fn open_cache(directory: &Path, create: bool) -> Result<Connection> {
    crate::real_dir(directory)?;
    let path = directory.join("index.sqlite");
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = directory.join(format!("index.sqlite{suffix}"));
        match fs::symlink_metadata(&p) {
            Ok(_) => safe_regular(&p)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    let mut flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    if create {
        flags |= OpenFlags::SQLITE_OPEN_CREATE;
    }
    let connection = Connection::open_with_flags(&path, flags)?;
    safe_regular(&path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection
        .execute_batch("PRAGMA cache_size=-2048; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; PRAGMA temp.cache_size=-1024; PRAGMA synchronous=FULL;")?;
    Ok(connection)
}

fn readonly_open_error(error: &(dyn std::error::Error + 'static)) -> bool {
    if let Some(io) = error.downcast_ref::<std::io::Error>() {
        return matches!(
            io.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
        );
    }
    if let Some(rusqlite::Error::SqliteFailure(sqlite, _)) = error.downcast_ref() {
        return matches!(
            sqlite.code,
            rusqlite::ErrorCode::CannotOpen
                | rusqlite::ErrorCode::PermissionDenied
                | rusqlite::ErrorCode::ReadOnly
        );
    }
    false
}

fn readonly_sidecars_clean(directory: &Path) -> Result<bool> {
    if !absent(&directory.join("index.sqlite-journal"))? {
        return Ok(false);
    }
    let wal = directory.join("index.sqlite-wal");
    match fs::symlink_metadata(&wal) {
        Ok(meta) => {
            safe_regular(&wal)?;
            Ok(meta.len() == 0)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

fn sqlite_readonly_uri(path: &Path) -> Result<String> {
    let raw = path.to_str().ok_or("non-UTF-8 cache path")?;
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    Ok(encoded)
}

fn open_readonly_cache(directory: &Path) -> Result<Connection> {
    crate::real_dir(directory)?;
    let path = directory.join("index.sqlite");
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = directory.join(format!("index.sqlite{suffix}"));
        match fs::symlink_metadata(&p) {
            Ok(_) => safe_regular(&p)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !suffix.is_empty() => (),
            Err(e) => return Err(e.into()),
        }
    }
    require(
        readonly_sidecars_clean(directory)?,
        "knowledge index has uncheckpointed writes and needs writable access",
    )?;
    let uri = sqlite_readonly_uri(&path)?;
    let connection = Connection::open_with_flags(
        uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    safe_regular(&path)?;
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.execute_batch(
        "PRAGMA cache_size=-2048; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; PRAGMA temp.cache_size=-1024; PRAGMA query_only=ON;",
    )?;
    Ok(connection)
}

fn lock_shared_readonly(directory: &Path) -> Result<Option<File>> {
    let path = directory.join("refresh.lock");
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let m = file.metadata()?;
    require(m.is_file() && m.nlink() == 1, "unsafe refresh lock")?;
    file.lock_shared()?;
    let actual = fs::symlink_metadata(&path)?;
    require(
        actual.is_file()
            && actual.nlink() == 1
            && actual.dev() == m.dev()
            && actual.ino() == m.ino(),
        "replaced refresh lock",
    )?;
    Ok(Some(file))
}

fn absent(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}

fn no_sidecars(directory: &Path) -> Result<bool> {
    for name in ["index.sqlite-wal", "index.sqlite-shm", "index.sqlite-journal"] {
        if !absent(&directory.join(name))? { return Ok(false) }
    }
    Ok(true)
}

// Readers keep seeing an absent index. Only prepare on the same filesystem can
// publish a new one by rename; never replace an existing database or its log.
fn private_build(directory: &Path) -> Result<Option<(File, crate::scratch::Directory)>> {
    let target = directory.join("index.sqlite");
    if !absent(&target)? { return Ok(None) }
    let gate = lock(directory)?;
    if !absent(&target)? || !no_sidecars(directory)? { return Ok(None) }
    // A bind mount of the same device is not the same mount for rename(2).
    // Keep both private builders on the destination mount, even when /tmp
    // is a separate bind mount of the same filesystem.
    let stage = if directory.parent().is_some_and(crate::node_links::private_workspace) {
        let intent = Path::new(crate::node_links::EPOCH).join("disk-stage");
        if intent.is_file() {
            let id = fs::read_to_string(intent)?;
            require(crate::uuid(&id), "invalid disk staging directory")?;
            crate::scratch::Directory::new_in(&directory.join(format!(".build-{id}")))?
        } else { crate::scratch::Directory::new_in(directory)? }
    } else { crate::scratch::Directory::new()? };
    if fs::metadata(stage.path())?.dev() != fs::metadata(directory)?.dev() { return Ok(None) }
    Ok(Some((gate, stage)))
}

fn meta(connection: &Connection, key: &str) -> Result<Option<String>> {
    let exists: bool = connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='metadata')",
        [],
        |r| r.get(0),
    )?;
    if !exists {
        return Ok(None);
    }
    Ok(connection
        .query_row("SELECT value FROM metadata WHERE key=?1", [key], |r| {
            r.get(0)
        })
        .optional()?)
}
fn put(connection: &Connection, key: &str, value: &str) -> Result<()> {
    connection.execute("INSERT INTO metadata(key,value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value WHERE value<>excluded.value", params![key,value])?;
    Ok(())
}
fn compatible(connection: &Connection) -> Result<bool> {
    Ok(meta(connection, "schema")?.as_deref() == Some(SCHEMA)
        && meta(connection, "source_version_algorithm")?.as_deref() == Some(crate::source_version::ALGORITHM)
        && meta(connection, "processing")?.as_deref() == Some(processing_identity()))
}

fn current(connection: &Connection, snapshot: &Snapshot, node_links: bool) -> Result<Option<(String, String)>> {
    if !compatible(connection)? || meta(connection, "artifacts_ready")?.as_deref() != Some("1")
        || (node_links && meta(connection, "node_links_ready")?.as_deref() != Some("1"))
    {
        return Ok(None);
    }
    let (Some(version), Some(generation)) = (meta(connection, "version")?, meta(connection, "generation")?) else {
        return Ok(None);
    };
    if meta(connection, "git_working")?.as_deref() != Some(&snapshot.identity)
        || !crate::outlines::indexed_current(connection)? {
        return Ok(None);
    }
    if meta(connection, "artifacts_ready")?.as_deref() != Some("1")
        || meta(connection, "generation")?.as_deref() != Some(&generation) {
        return Ok(None);
    }
    Ok(Some((version, generation)))
}

// A donor is an optional exact-input memo, never an acceptance or source-freshness
// authority. Hold its read transaction for the complete record/artifact reuse.
fn donor(path: &Path) -> Result<(Connection, PathBuf)> {
    let (connection, root) = cached(path)?;
    require(compatible(&connection)?, "incompatible prepared cache")?;
    Ok((connection, root))
}

// Ownership hashes remain useful after a processor upgrade. Read the retained
// generation without refreshing away the removed owner's evidence.
pub(crate) fn cached(path: &Path) -> Result<(Connection, PathBuf)> {
    let root = working_path(path, None)?;
    crate::real_dir(&root.join(".sifttext"))?;
    let db = root.join(".sifttext/index.sqlite");
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let p = root.join(format!(".sifttext/index.sqlite{suffix}"));
        match fs::symlink_metadata(&p) {
            Ok(_) => safe_regular(&p)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && !suffix.is_empty() => (),
            Err(e) => return Err(e.into()),
        }
    }
    let connection = Connection::open_with_flags(db, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    connection.execute_batch("PRAGMA cache_size=-1024; PRAGMA mmap_size=0; PRAGMA temp_store=FILE; BEGIN;")?;
    Ok((connection, root))
}
/// Canonical hosted storage has no retrieval consumer. Guest homes prepare
/// their own indexes. Retain legacy evidence if generated bytes are ambiguous.
pub(crate) fn retire_host_index(home: &Path) -> Result<()> {
    let directory = home.join(".sifttext");
    let database = directory.join("index.sqlite");
    if !database.try_exists()? { return Ok(()); }
    crate::real_dir(&directory)?;
    let _gate = lock(&directory)?;
    let (connection, root) = cached(home)?;
    let remaining = super::residue::retire_legacy_outline_files(&connection, &root)?;
    require(remaining == 0, "unrecognized generated files still need their ownership record")?;
    drop(connection);
    for suffix in ["-wal", "-shm", "-journal", ""] {
        let path = directory.join(format!("index.sqlite{suffix}"));
        if path.try_exists()? {
            safe_regular(&path)?;
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn memo(connection: &Connection, id: &str, hash: &str) -> Option<(Value, String)> {
    let read = || -> Result<(Value, String)> {
        let (record, body): (String, String) = connection.query_row(
            "SELECT n.record,f.body FROM nodes n JOIN sources s ON s.path='nodes/'||n.id||'/node.md' JOIN search_ids i ON i.id=n.id JOIN search_fts f ON f.rowid=i.rowid WHERE n.id=?1 AND s.content_hash=?2",
            params![id,hash], |r| Ok((r.get(0)?,r.get(1)?)))?;
        let row: Value = serde_json::from_str(&record)?;
        require(row["id"].as_str() == Some(id), "invalid memo owner")?;
        Ok((row, body))
    };
    read().ok()
}
fn lock(directory: &Path) -> Result<File> {
    let path = directory.join("refresh.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?;
    let m = file.metadata()?;
    require(m.is_file() && m.nlink() == 1, "unsafe refresh lock")?;
    file.lock()?;
    let actual = fs::symlink_metadata(path)?;
    require(
        actual.is_file()
            && actual.nlink() == 1
            && actual.dev() == m.dev()
            && actual.ino() == m.ino(),
        "replaced refresh lock",
    )?;
    Ok(file)
}

fn setup(connection: &Connection, fresh_rollback: bool) -> Result<()> {
    if !fresh_rollback {
        connection.execute_batch("PRAGMA journal_mode=WAL")?;
    }
    connection.execute_batch("CREATE TABLE IF NOT EXISTS nodes (
            id TEXT PRIMARY KEY, name TEXT NOT NULL, micro_summary TEXT NOT NULL,
            scope TEXT NOT NULL, content TEXT NOT NULL, status TEXT NOT NULL,
            children TEXT NOT NULL, record TEXT NOT NULL);
        DROP TABLE IF EXISTS outline_selected_views;
        CREATE TABLE IF NOT EXISTS links (source TEXT NOT NULL, target TEXT NOT NULL,
            reason TEXT NOT NULL, position INTEGER NOT NULL, PRIMARY KEY(source,target));
        CREATE INDEX IF NOT EXISTS links_target ON links(target);
        CREATE TABLE IF NOT EXISTS body_links (source TEXT NOT NULL, target TEXT NOT NULL, PRIMARY KEY(source,target));
        CREATE INDEX IF NOT EXISTS body_links_target ON body_links(target);
        CREATE TABLE IF NOT EXISTS metadata (key TEXT PRIMARY KEY, value TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS sources (path TEXT PRIMARY KEY, signature BLOB NOT NULL, content_hash TEXT);
        CREATE TABLE IF NOT EXISTS child_links (source TEXT NOT NULL, target TEXT NOT NULL, PRIMARY KEY(source,target));
        CREATE INDEX IF NOT EXISTS child_links_target ON child_links(target);
        CREATE TABLE IF NOT EXISTS tree_roots (id TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS relationship_mismatches (source TEXT PRIMARY KEY, detail TEXT NOT NULL);
        CREATE TEMP TABLE IF NOT EXISTS projected (id TEXT PRIMARY KEY, record TEXT NOT NULL, body TEXT);
        DELETE FROM projected;
        CREATE TEMP TABLE IF NOT EXISTS expected_sources (path TEXT PRIMARY KEY, signature BLOB NOT NULL, content_hash TEXT, ordering TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS temp.expected_source_order ON expected_sources(ordering);
        DELETE FROM expected_sources;
        CREATE TEMP TABLE IF NOT EXISTS prior_source_paths (path TEXT PRIMARY KEY) WITHOUT ROWID;
        DELETE FROM prior_source_paths;")?;
    Ok(())
}

fn ids(connection: &Connection) -> Result<BTreeSet<String>> {
    Ok(connection.prepare("SELECT substr(path,7) FROM expected_sources WHERE path GLOB 'nodes/*' AND length(path)=42 AND substr(signature,1,2)=x'0100'")?
        .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
}
fn project(connection: &Connection, objects: &mut Objects<'_>, id: &str) -> Result<Value> {
    let relative = PathBuf::from(format!("nodes/{id}/node.md"));
    crate::source_error::context(
        (|| {
            let bytes = bytes(connection, objects, &relative)?;
            project_bytes(&bytes, id)
        })(), &relative, None,
    )
}

fn project_bytes(bytes: &[u8], id: &str) -> Result<Value> {
            let parsed = crate::markdown(std::str::from_utf8(bytes)?)?;
            require(
                parsed.authored.id == id && crate::uuid(&parsed.authored.id),
                "node UUID disagrees with path",
            )?;
            let mut row = parsed
                .fields
                .iter()
                .map(|(k, v)| Ok(((*k).to_owned(), serde_json::from_str(v)?)))
                .collect::<Result<serde_json::Map<String, Value>>>()?;
            require(
                !row.contains_key("content"),
                "body cannot also be authored as metadata",
            )?;
            require(
                row.get("status").is_some_and(Value::is_string),
                "missing or invalid status",
            )?;
            for field in [
                "scope",
                "warnings",
                "blocker",
                "deferred_reason",
                "discard_reason",
            ] {
                require(
                    row.get(field).is_none_or(Value::is_string),
                    "invalid authored field type",
                )?;
            }
            row.insert("content".into(), json!(parsed.authored.content));
            Ok(Value::Object(row))
}
fn child_members(connection: &Connection, id: &str) -> Result<Vec<String>> {
    let prefix = format!("nodes/{id}/children/");
    Ok(connection.prepare("SELECT substr(path,length(?1)+1) FROM expected_sources WHERE path>=?1 AND path<?2 AND substr(signature,1,2)=x'0102'")?
        .query_map(params![prefix, format!("nodes/{id}/children0")], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}
fn bytes_for_order(connection: &Connection, objects: &mut Objects<'_>, id: &str, scoped: bool) -> Result<Vec<String>> {
    let own = bytes(connection, objects, &PathBuf::from(format!("nodes/{id}/node.md")))?;
    require(crate::ordering::position(std::str::from_utf8(&own)?)?.is_some(), "missing display position")?;
    let names = child_members(connection, id)?;
    // A scoped refresh still needs the positions of unchanged children.
    let mut child_source = connection.prepare(if scoped {
        "SELECT signature FROM git_sources WHERE path=?1"
    } else {
        "SELECT signature FROM expected_sources WHERE path=?1"
    })?;
    crate::ordering::sort(names, |child| {
        let path = format!("nodes/{child}/node.md");
        let encoded: Vec<u8> = child_source.query_row([&path], |row| row.get(0))?;
        let text = objects.source_bytes(Path::new(&path), &Source::decode(&encoded)?)?;
        crate::ordering::position(std::str::from_utf8(&text)?)
    })
}
fn write_record(tx: &Transaction<'_>, row: &Value, body: Option<&str>) -> Result<()> {
    let id = row["id"].as_str().ok_or("missing id")?;
    let external = body.is_some() && crate::leviathan_search::external(tx)?;
    if external { crate::leviathan_search::unindex_old(tx, id)?; }
    // Previous releases write this table positionally during rollback.
    tx.prepare_cached("INSERT OR REPLACE INTO nodes VALUES (?1,?2,?3,?4,'',?5,?6,?7)")?.execute(
        params![
            id,
            row["name"].as_str(),
            row["micro_summary"].as_str(),
            row["scope"].as_str().unwrap_or(""),
            row["status"].as_str(),
            serde_json::to_string(&row["children"])?,
            serde_json::to_string(row)?
        ],
    )?;
    tx.prepare_cached("DELETE FROM links WHERE source=?1")?.execute([id])?;
    // Duplicate references remain visible in record JSON. The legacy links schema
    // has one row per source/target, so retain its last authored position there.
    for (i, link) in row["see_also"]
        .as_array()
        .ok_or("invalid see_also")?
        .iter()
        .enumerate()
    {
        tx.prepare_cached("INSERT OR REPLACE INTO links VALUES (?1,?2,?3,?4)")?.execute(
            params![
                id,
                link["target"].as_str(),
                link["reason"].as_str(),
                i as i64
            ],
        )?;
    }
    if let Some(body) = body {
        if external {
            return crate::leviathan_search::set_compiled(tx, id, row["name"].as_str().ok_or("missing name")?, body);
        }
        crate::leviathan_search::maintain_one(
            tx,
            id,
            row["name"].as_str().ok_or("missing name")?,
            body,
        )?;
    }
    Ok(())
}
fn relations(tx: &Transaction<'_>, id: &str, row: Option<&Value>) -> Result<()> {
    tx.execute("DELETE FROM child_links WHERE source=?1", [id])?;
    tx.execute("DELETE FROM relationship_mismatches WHERE source=?1", [id])?;
    let Some(row) = row else { return Ok(()) };
    let prefix = format!("nodes/{id}/children/");
    let mut links = BTreeSet::new();
    let mut entries = tx.prepare("SELECT substr(path,length(?1)+1) FROM expected_sources WHERE path>=?1 AND path<?2 AND substr(signature,1,2)=x'0102'")?;
    for child in entries.query_map(params![prefix, format!("nodes/{id}/children0")], |r| r.get::<_, String>(0))? {
        let child = child?;
        tx.execute("INSERT INTO child_links VALUES (?1,?2)", params![id, child])?;
        links.insert(child);
    }
    let order = row["children"].as_array().ok_or("invalid children")?;
    let ordered: BTreeSet<_> = order
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    if ordered != links || order.len() != ordered.len() {
        tx.execute(
            "INSERT INTO relationship_mismatches VALUES (?1,?2)",
            params![id, "indexed children differ from authored relationship links"],
        )?;
    }
    Ok(())
}

fn refresh(
    connection: &mut Connection,
    root: &Path,
    snapshot: &Snapshot,
    donor: Option<(&Connection, &Path)>,
    accepted: Option<(&str, &str)>,
    node_links: bool,
    private: bool,
    packet: Option<fresh::Packet>,
    work: &mut Work,
) -> Result<bool> {
    work.refreshed = true;
    let force = !compatible(connection)?;
    // Completed derived data survives reboot. Explicit preparation/repair owns
    // global work; ordinary reads do not re-audit the forest on a new boot.
    let force_artifact_verification = meta(connection, "artifacts_ready")?.as_deref() != Some("1")
        || !crate::outlines::indexed_current(connection)?;
    let rebuild_links = node_links && (force || force_artifact_verification
        || meta(connection, "node_links_ready")?.as_deref() != Some("1"));
    // Only an empty database still in SQLite's default rollback mode can
    // build in place. Never take an existing generation out of WAL.
    let fresh_rollback = private && connection.query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))? == 0
        && connection.query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))? == "delete";
    if fresh_rollback && donor.is_none() && let Some(tree) = snapshot.clean_tree()
        && let Some(done) = fresh::refresh(connection, root, snapshot, tree, node_links, packet, work)? {
        return Ok(done);
    }
    setup(connection, fresh_rollback)?;
    // Before the first publication, these commits stage rebuildable data.
    // Sync the completed generation after its final source check.
    let checkpoint = if meta(connection, "version")?.is_none() {
        let pages = connection.pragma_query_value(None, "wal_autocheckpoint", |row| row.get::<_, i64>(0))?;
        connection.execute_batch("PRAGMA synchronous=NORMAL; PRAGMA wal_autocheckpoint=0;")?;
        Some(pages)
    } else {
        None
    };
    let accepted_version = snapshot.accepted_version(accepted);
    // Only the last fully published, clean Git source can back a partial
    // refresh. If staging already moved git_tree and then stopped, the prior
    // git_working identity will differ and the complete inventory is rebuilt.
    let indexed_working = if accepted_version.is_some() && !force && !force_artifact_verification && !rebuild_links {
        meta(connection, "git_working")?
    } else {
        None
    };
    let (version, scoped) = version(connection, snapshot, !force, accepted_version, indexed_working.as_deref(), work)?;
    let mut objects = Objects::new(&snapshot.repo);
    let source_diff = Instant::now();
    let present = ids(connection)?;
    // Compute the actual path diff once. Only affected owners are projected;
    // main remains the starting point and all unrelated rows stay in place.
    let mut changes = BTreeSet::new();
    let prior = if scoped { "prior_source_paths" } else { "sources" };
    let mut delta = connection.prepare(&format!(
        "SELECT e.path FROM expected_sources e LEFT JOIN sources s ON e.path=s.path
         WHERE s.path IS NULL OR e.signature<>s.signature OR e.content_hash IS NOT s.content_hash
         UNION SELECT p.path FROM {prior} p LEFT JOIN expected_sources e ON e.path=p.path WHERE e.path IS NULL",
    ))?;
    for path in delta.query_map([], |r| r.get::<_, String>(0))? {
        work.source_rows_changed += 1;
        let path = PathBuf::from(path?);
        let mut parts = path.components();
        if parts.next().is_some_and(|p| p.as_os_str() == "nodes")
            && let Some(id) = parts.next().and_then(|p| p.as_os_str().to_str())
            && crate::uuid(id) {
            changes.insert(id.to_owned());
        }
    }
    drop(delta);
    work.source_diff_us += source_diff.elapsed().as_micros();
    let link_changes = if node_links && !rebuild_links { changes.clone() } else { BTreeSet::new() };
    // A child's position belongs to that child, but changes its parent's view.
    include_parents(connection, &mut changes)?;
    if force {
        changes.extend(present.iter().cloned());
        changes.extend(connection.prepare("SELECT id FROM nodes")?.query_map([], |r| r.get::<_, String>(0))?.collect::<rusqlite::Result<BTreeSet<_>>>()?);
    }
    // Only this path projects every present node from its current Markdown.
    let mut positions = (force && !scoped && donor.is_none()).then(BTreeMap::new);
    for id in changes.iter().filter(|id| present.contains(*id)) {
        let path = format!("nodes/{id}/node.md");
        let hash: String = connection.query_row("SELECT content_hash FROM expected_sources WHERE path=?1", [&path], |r| r.get(0))?;
        let main = (!force).then(|| memo(connection, id, &hash)).flatten();
        let (mut row, body) = if let Some((row, _)) = main {
            work.nodes_main_reused += 1;
            (row, None)
        } else if let Some((row, body)) = donor.and_then(|(db, _)| memo(db, id, &hash)) {
            work.nodes_donor_reused += 1;
            (row, Some(body))
        } else {
            work.nodes_parsed += 1;
            let row = project(connection, &mut objects, id)?;
            let body = super::project_body(&row)?;
            (row, Some(body))
        };
        // A Markdown hash authorizes only its projected fields, never hierarchy.
        if let Some(positions) = &mut positions {
            let position = crate::source_error::context(
                row["position"].as_u64().ok_or_else(|| "missing or invalid display position".into()),
                Path::new(&path), None,
            )?;
            positions.insert(id.clone(), position);
            row["children"] = json!(child_members(connection, id)?);
        } else {
            row["children"] = json!(crate::source_error::context(bytes_for_order(connection, &mut objects, id, scoped), Path::new(&path), None)?);
        }
        connection.execute("INSERT INTO projected VALUES (?1,?2,?3)", params![id,serde_json::to_string(&row)?,body])?;
    }
    drop(objects);
    let generation = meta(connection, "generation")?.and_then(|s| s.parse::<u64>().ok()).unwrap_or(0).checked_add(1).ok_or("cache generation overflow")?.to_string();
    // Both markers commit together before any filesystem publication. A fresh
    // observer rejects even a completed same-version refresh during its query.
    {
        let tx = connection.transaction()?;
        put(&tx, "artifacts_ready", "0")?;
        put(&tx, "generation", &generation)?;
        tx.commit()?;
    }
    if let Some(pages) = checkpoint {
        connection.pragma_update(None, "synchronous", if fresh_rollback { "EXTRA" } else { "FULL" })?;
        connection.pragma_update(None, "wal_autocheckpoint", pages)?;
    }
    let writer = Instant::now();
    let result = (|| -> Result<bool> {
        let tx = connection.transaction()?;
        let before = if node_links && !rebuild_links {
            let started = Instant::now();
            let links = crate::node_links::affected(&tx, &link_changes)?;
            work.node_link_refresh_us += started.elapsed().as_micros();
            links
        } else { BTreeSet::new() };
        crate::leviathan_search::initialize_incremental(&tx)?;
        for id in &changes {
            if !present.contains(id) {
                crate::leviathan_search::remove_one(&tx, id)?;
                tx.execute("DELETE FROM nodes WHERE id=?1", [id])?;
                tx.execute("DELETE FROM links WHERE source=?1", [id])?;
                tx.execute("DELETE FROM body_links WHERE source=?1", [id])?;
                relations(&tx, id, None)?;
            } else {
                let (record, body): (String, Option<String>) = tx.query_row("SELECT record,body FROM projected WHERE id=?1", [id], |r| Ok((r.get(0)?,r.get(1)?)))?;
                let mut row: Value = serde_json::from_str(&record)?;
                if let Some(positions) = &positions {
                    let children: Vec<String> = serde_json::from_value(row["children"].take())?;
                    row["children"] = json!(crate::source_error::context(
                        crate::ordering::sort(children, |child| Ok(positions.get(child).copied())),
                        &PathBuf::from(format!("nodes/{id}/node.md")), None,
                    )?);
                }
                if body.is_some() {
                    let started = Instant::now();
                    crate::node_links::index_body(&tx, id, row["content"].as_str().ok_or("missing content")?)?;
                    work.node_link_extract_us += started.elapsed().as_micros();
                }
                write_record(&tx, &row, body.as_deref())?;
                relations(&tx, id, Some(&row))?;
            }
        }
        // A forced rebuild visits present and indexed nodes only. Search rows whose
        // node row is already gone would otherwise outlive every rebuild and repair.
        if force && crate::leviathan_search::external(&tx)? {
            // No old record text is available for an orphan. Reconstitute all
            // postings from the remaining current documents in this transaction.
            if tx.execute("DELETE FROM search_ids WHERE id NOT IN (SELECT id FROM nodes)", [])? != 0 {
                tx.execute_batch("INSERT INTO search_fts(search_fts) VALUES('rebuild')")?;
            }
        } else if force {
            tx.execute_batch("DELETE FROM search_fts WHERE rowid IN (SELECT rowid FROM search_ids WHERE id NOT IN (SELECT id FROM nodes));
                DELETE FROM search_ids WHERE id NOT IN (SELECT id FROM nodes);")?;
        }
        // Root shortcuts are authored data, independent of Markdown changes.
        tx.execute("DELETE FROM tree_roots WHERE id NOT IN (SELECT substr(path,7) FROM expected_sources WHERE path GLOB 'trees/*' AND typeof(signature)='blob' AND substr(signature,1,2)=x'0102')", [])?;
        tx.execute("INSERT OR IGNORE INTO tree_roots SELECT substr(path,7) FROM expected_sources WHERE path GLOB 'trees/*' AND typeof(signature)='blob' AND substr(signature,1,2)=x'0102'", [])?;
        // Only compact changed IDs survive preparation, and a forced whole-view
        // repair needs no per-owner dirty set. Release both before rendering.
        drop(positions);
        drop(present);
        if force || force_artifact_verification { changes.clear(); }
        // Project/render from the complete logical overlay. git_sources retains
        // only immutable baseline metadata in this same rebuildable SQLite cache.
        let outlines = Instant::now();
        work.outline_rows_written += crate::outlines::refresh_indexed_from(&tx, root, &changes, force || force_artifact_verification)?;
        work.outline_refresh_us += outlines.elapsed().as_micros();
        if node_links {
            let started = Instant::now();
            work.node_link_writes += if rebuild_links {
                crate::node_links::rebuild(&tx, root)?
            } else {
                let after = crate::node_links::affected(&tx, &link_changes)?;
                crate::node_links::update(root, &before, &after)?
            };
            work.node_link_refresh_us += started.elapsed().as_micros();
            put(&tx, "node_links_ready", "1")?;
        } else {
            put(&tx, "node_links_ready", "0")?;
        }
        // Git reconciles tracked, staged, untracked and deleted inputs, including
        // sparse omissions. Generated-output retirement cannot change this identity.
        if !snapshot.unchanged()? { return Ok(false) }
        let source_publish = Instant::now();
        tx.execute(if scoped {
            "DELETE FROM sources WHERE path IN (
                SELECT p.path FROM prior_source_paths p LEFT JOIN expected_sources e ON e.path=p.path
                WHERE e.path IS NULL
            )"
        } else {
            "DELETE FROM sources WHERE path NOT IN (SELECT path FROM expected_sources)"
        }, [])?;
        tx.execute("INSERT INTO sources SELECT path,signature,content_hash FROM expected_sources WHERE true ON CONFLICT(path) DO UPDATE SET signature=excluded.signature,content_hash=excluded.content_hash WHERE signature<>excluded.signature OR content_hash IS NOT excluded.content_hash", [])?;
        work.source_publish_us += source_publish.elapsed().as_micros();
        let count: i64 = tx.query_row("SELECT count(*) FROM sources", [], |r| r.get(0))?;
        put(&tx, "source_count", &count.to_string())?;
        put(&tx, "source_version_algorithm", crate::source_version::ALGORITHM)?;
        put(&tx, "processing", processing_identity())?;
        put(&tx, "git_working", &snapshot.identity)?;
        if let Some(head) = snapshot.clean_head() {
            put(&tx, "git_head", head)?;
        } else {
            tx.execute("DELETE FROM metadata WHERE key='git_head'", [])?;
        }
        let tx = if fresh_rollback {
            // No compatible schema, version or ready marker is visible until
            // the durable bulk transaction is complete and WAL is active.
            tx.commit()?;
            let mode: String = connection.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
            require(mode == "wal", "could not enable WAL before index publication")?;
            connection.pragma_update(None, "synchronous", "FULL")?;
            connection.transaction()?
        } else { tx };
        put(&tx, "schema", SCHEMA)?;
        put(&tx, "version", &version)?;
        put(&tx, "artifacts_ready", "1")?;
        tx.commit()?;
        Ok(true)
    })();
    work.sql_writer_held_us += writer.elapsed().as_micros();
    result
}

/// Explicit repair of lost/damaged generated outputs. Ordinary retrieval trusts
/// the completed generation instead of inspecting every unrelated output file.
pub(crate) fn repair(policy: &Policy, path: &Path) -> Result<(String, i64)> {
    let root = knowledge_root(path)?;
    {
        let directory = cache_directory(&root, true)?;
        let _lock = lock(&directory)?;
        let mut connection = open_cache(&directory, true)?;
        setup(&connection, false)?;
        let tx = connection.transaction()?;
        put(&tx, "artifacts_ready", "0")?;
        tx.execute("DELETE FROM metadata WHERE key IN ('schema','git_tree','git_head')", [])?;
        tx.commit()?;
    }
    prepare(policy, &root, None)
}

/// Explicit creation/update boundary. Reuse unchanged data when compatible;
/// processor/schema changes and lost caches may only rebuild at this boundary.
pub(crate) fn prepare(
    _policy: &Policy, path: &Path, donor: Option<&Path>,
) -> Result<(String, i64)> {
    with_source(path, donor, None, true, false, false, false, |tx, _| {
        Ok(tx.query_row("SELECT count(*) FROM nodes", [], |row| row.get(0))?)
    })
}

/// Complete logical working-version retrieval. Only refreshers hold the advisory lock;
/// unchanged queries use deferred read transactions and bounded SQLite caches.
pub(crate) fn with_current<T>(
    policy: &Policy,
    path: &Path,
    query: impl FnMut(&Transaction<'_>, &str) -> Result<T>,
) -> Result<(String, T)> {
    with_current_from(policy, path, None, query)
}

/// Read-only retrieval for `search`, `outline`, and `instructions` that honors
/// an opt-in `SIFTTEXT_ASSUME_CLEAN_MAIN=<40-hex-sha>` attestation when HEAD
/// matches and the prepared index is already current for that clean commit.
pub(crate) fn with_current_read_only<T>(
    _policy: &Policy,
    path: &Path,
    query: impl FnMut(&Transaction<'_>, &str) -> Result<T>,
) -> Result<(String, T)> {
    with_source(path, None, None, false, true, false, true, query)
}

pub(crate) fn with_current_from<T>(
    _policy: &Policy,
    path: &Path,
    prepared: Option<&Path>,
    query: impl FnMut(&Transaction<'_>, &str) -> Result<T>,
) -> Result<(String, T)> {
    with_source(path, prepared, None, false, true, false, false, query)
}

/// Reader advance needs completed derived state, not a query over mutable rows.
/// Reuse the final refresh barrier instead of opening a query and rediscovering
/// the same inputs twice afterward. A warm completion still captures Git once.
/// The accepted version is reusable only for an exact, clean Git tree.
pub(crate) fn refresh_current(
    path: &Path, prepared: Option<&Path>, accepted: Option<(&str, &str)>,
) -> Result<String> {
    Ok(with_source(path, prepared, accepted, false, false, false, false, |_, _| Ok(()))?.0)
}

pub(super) fn prepare_node_links(path: &Path) -> Result<()> {
    with_source(path, None, None, true, false, true, false, |_, _| Ok(()))?;
    Ok(())
}

pub(super) fn invalidate_node_links(path: &Path) -> Result<()> {
    let directory = cache_directory(path, true)?;
    let _lock = lock(&directory)?;
    let connection = open_cache(&directory, true)?;
    put(&connection, "node_links_ready", "0")
}

fn with_source<T>(
    path: &Path, prepared: Option<&Path>,
    accepted: Option<(&str, &str)>, prepare: bool, verify_query: bool,
    prepare_links: bool, allow_attested_clean: bool,
    mut query: impl FnMut(&Transaction<'_>, &str) -> Result<T>,
) -> Result<(String, T)> {
    let mut work = Work::default();
    let root = knowledge_root(path)?;
    require(prepare || root.join(".sifttext/index.sqlite").try_exists()?, &preparation_required(&root))?;
    // Resolve the verified packet before opening a database handle. This is
    // the only point at which the private output mount can change identity.
    let mut packet = if prepare_links && crate::node_links::sealed_workspace(&root) {
        require(prepare && prepared.is_none(), "sealed build requires an empty workspace")?;
        let packet = fresh::sealed_capture(&root)?;
        crate::node_links::workspace_operation("open-output")?;
        Some(packet)
    } else { None };
    let directory = cache_directory(&root, prepare)?;
    let directory_id = identity(&directory)?;
    let private = if prepare { private_build(&directory)? } else { None };
    let active = private.as_ref().map(|(_, stage)| stage.path()).unwrap_or(&directory);
    let _readonly_lock;
    let (mut connection, readonly) = match open_cache(active, prepare) {
        Ok(connection) => {
            _readonly_lock = None;
            (connection, false)
        }
        Err(error) if !prepare && readonly_open_error(error.as_ref()) => {
            _readonly_lock = lock_shared_readonly(active)?;
            (open_readonly_cache(active)?, true)
        }
        Err(error) => return Err(error),
    };
    let database = active.join("index.sqlite");
    let database_id = identity(&database)?;
    let donor = prepared.and_then(|p| donor(p).ok());
    let node_links = prepare_links || crate::node_links::enabled(&root)?;
    let mut attested_clean = (allow_attested_clean && !prepare)
        .then(attested_clean_main)
        .flatten();
    let mut checkpoint = if readonly {
        Checkpoint::Never
    } else if prepare || !verify_query {
        Checkpoint::Always
    } else {
        Checkpoint::IfMissing
    };
    for _ in 0..4 {
        let packet = if prepare_links && crate::node_links::sealed_workspace(&root) {
            require(private.is_some() && donor.is_none(), "sealed build needs an empty private index")?;
            Some(packet.take().ok_or("sealed checkout changed during its private build")?)
        } else { None };
        let step_checkpoint = if attested_clean.is_some() {
            checkpoint
        } else {
            std::mem::replace(&mut checkpoint, Checkpoint::Never)
        };
        let fast_snapshot = match attested_clean.as_deref() {
            Some(expected_head) => Snapshot::try_attested_head(&root, expected_head, &connection)?,
            None => None,
        };
        let snapshot = match fast_snapshot {
            Some(snapshot) => snapshot,
            None => match Snapshot::read(&root, step_checkpoint, attested_clean.as_deref()) {
                Ok(snapshot) => snapshot,
                Err(error) if super::Refusal::is_changed_source(error.as_ref()) => {
                    attested_clean = None;
                    continue;
                }
                Err(error) => return Err(error),
            },
        };
        if !snapshot.is_attested_clean() {
            checkpoint = Checkpoint::Never;
        }
        let mut refresh_lock = None;
        let tx = connection.transaction()?;
        require(prepare || (compatible(&tx)? && crate::outlines::indexed_current(&tx)?),
            &preparation_required(&root))?;
        let tx = if current(&tx, &snapshot, node_links)?.is_none() {
            if snapshot.is_attested_clean() {
                // Never refresh or stamp the index under an unverified clean
                // assumption; retry immediately with full Git status discovery.
                drop(tx);
                attested_clean = None;
                continue;
            }
            if readonly {
                return Err("knowledge index needs refresh in a writable environment".into());
            }
            drop(tx);
            let waiting = Instant::now();
            if private.is_none() { refresh_lock = Some(lock(&directory)?); }
            work.refresh_lock_wait_us += waiting.elapsed().as_micros();
            // Another refresher may have published while this caller waited.
            // Reuse our inputs: mutable bytes validate their native identities
            // when read, and the final barrier catches any intervening changes.
            if current(&connection, &snapshot, node_links)?.is_none() {
                if !refresh(&mut connection, &root, &snapshot,
                    donor.as_ref().map(|(c,p)| (c,p.as_path())), accepted, node_links, private.is_some(), packet, &mut work)? {
                    continue;
                }
            } else if !snapshot.unchanged()? {
                continue;
            }
            connection.transaction()?
        } else { tx };
        let Some((version, generation)) = current(&tx, &snapshot, node_links)? else { continue };
        let result = query(&tx, &version)?;
        tx.commit()?;
        // Real queries retain their post-query source barrier. Ensure-only
        // callers have no intervening query work; refresh already checked it.
        if verify_query && !snapshot.unchanged()? {
            attested_clean = None;
            continue;
        }
        let observer = if readonly {
            open_readonly_cache(active)?
        } else {
            open_cache(active, false)?
        };
        // A fresh connection observes another publisher's dirty generation;
        // the original read transaction cannot. No additional source scan.
        if current(&observer, &snapshot, node_links)? != Some((version.clone(), generation)) {
            continue;
        }
        for (p, expected) in [(&directory, directory_id), (&database, database_id)] {
            let actual = identity(p)?;
            require((actual.0, actual.1) == (expected.0, expected.1), "replaced cache identity")?;
            if readonly && p == &database {
                require(actual == expected, "cache modified during read-only query")?;
            }
        }
        if prepare {
            // SQLite keeps released pages until compaction. Do this on explicit
            // preparation only, and leave small gaps available for reuse.
            let pages: i64 = connection.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
            let size: i64 = connection.query_row("PRAGMA page_size", [], |r| r.get(0))?;
            if pages * size >= 16 * 1024 * 1024 {
                let compact = || -> Result<()> {
                    let _gate = if refresh_lock.is_none() && private.is_none() { Some(lock(&directory)?) } else { None };
                    connection.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
                    Ok(())
                };
                if let Err(error) = compact() {
                    eprintln!("Index compaction deferred for {}: {error}", root.display());
                }
            }
        }
        if private.is_some() {
            drop(observer);
            let (busy, logged, copied): (i64, i64, i64) = connection.query_row(
                "PRAGMA wal_checkpoint(TRUNCATE)", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            require(busy == 0 && logged == 0 && copied == 0, "private index checkpoint incomplete")?;
            connection.close().map_err(|(_, e)| e)?;
            require(no_sidecars(active)? && no_sidecars(&directory)?, "index has unpublished sidecars")?;
            let dest = directory.join("index.sqlite");
            tempfile::TempPath::try_from_path(database)?.persist_noclobber(dest).map_err(|e| e.error)?;
            File::open(&directory)?.sync_all()?;
        }
        drop(refresh_lock);
        return Ok((version, result));
    }
    Err(super::Refusal::changed_source().into())
}
