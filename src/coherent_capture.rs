//! Shared inventory-to-graph boundary and race-aware source captures.
use crate::{
    Entry, Result, Store,
    candidate_validation::{structural_context, structural_guard},
    markdown, require, source_error, uuid,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(crate) fn authored_path(p: &Path) -> bool {
    let parts: Vec<_> = p.components().collect();
    parts.first().is_some_and(|p| p.as_os_str() == "trees")
        || (parts.len() >= 2
            && parts[0].as_os_str() == "nodes"
            && (parts.len() == 2
                || ["node.md", "children.order", "children"]
                    .iter()
                    .any(|n| parts[2].as_os_str() == *n)))
}
pub(crate) type Metadata = BTreeMap<String, BTreeMap<String, String>>;

/// One Markdown grammar and intrinsic identity boundary for filesystem and Git.
pub(crate) fn node_markdown<'a>(bytes: &'a [u8], id: &str) -> Result<crate::Markdown<'a>> {
    let file = PathBuf::from(format!("nodes/{id}/node.md"));
    let parsed = source_error::context(
        (|| markdown(std::str::from_utf8(bytes)?))(), &file, None)?;
    let authored = &parsed.authored;
    structural_guard(authored.id == id, Some(id), Some(&authored.id),
        "src/lib.rs:Store.read_view/node_uuid_identity", "duplicate/mismatched node UUID")?;
    for (field, value) in [("name", &authored.name), ("micro_summary", &authored.micro_summary)] {
        source_error::context(require(!value.trim().is_empty(), "blank node name/micro-summary"),
            &file, Some(field))?;
    }
    for reference in &authored.see_also {
        source_error::context(require(uuid(&reference.target), "reference target is not a UUID"),
            &file, Some("see_also.target"))?;
        source_error::context(require(!reference.reason.trim().is_empty(), "blank relationship reason"),
            &file, Some("see_also.reason"))?;
    }
    Ok(parsed)
}

/// Group relationships once, then parse only the bytes held in the inventory.
/// Physical checks are still performed for every canonical node/link; sparse
/// inheritance changes a link's physical destination, never its authored target.
pub(crate) fn from_inventory_mode(
    path: PathBuf,
    inventory: BTreeMap<PathBuf, Entry>,
    dirs: BTreeMap<String, PathBuf>,
    compact: bool,
) -> Result<(Store, Metadata)> {
    let empty = |e: &Entry| e.file_identity().is_some_and(|(len, _)| len == 0);
    let mut members: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut roots = Vec::new();
    for (p, e) in &inventory {
        // Markers and real directories are structural inputs, not arbitrary assets.
        let parts: Vec<_> = p.components().collect();
        if p == Path::new("nodes/.keep") {
            source_error::context(
                require(
                    empty(e),
                    "nonempty node directory marker",
                ),
                p,
                None,
            )?;
            continue;
        }
        if p == Path::new("nodes")
            || p == Path::new("trees")
            || (parts.len() == 2 && parts[0].as_os_str() == "nodes")
            || (parts.len() == 3
                && parts[0].as_os_str() == "nodes"
                && parts[2].as_os_str() == "children")
        {
            require(matches!(e, Entry::Dir), "unsafe structural directory")?;
        }
        if p.parent() == Some(Path::new("trees"))
            || (parts.len() == 4
                && parts[0].as_os_str() == "nodes"
                && parts[2].as_os_str() == "children")
        {
            if p.file_name().is_some_and(|n| n == ".keep") {
                require(
                    empty(e),
                    if p.parent() == Some(Path::new("trees")) {
                        "nonempty root directory marker"
                    } else {
                        "nonempty relationship directory marker"
                    },
                )?;
            } else {
                require(
                    matches!(e, Entry::Link(_)),
                    "child/root entry must be a symlink",
                )?;
            }
        }
        if let Entry::Link(target) = e {
            let child = crate::name(p)?;
            let root = p.parent() == Some(Path::new("trees"));
            let parent = (!root)
                .then(|| parts.get(1).and_then(|p| p.as_os_str().to_str()))
                .flatten();
            structural_guard(
                uuid(&child),
                parent,
                Some(&child),
                if root {
                    "src/lib.rs:Store.read_view/root_membership"
                } else {
                    "src/lib.rs:Store.read_view/child_uuid"
                },
                if root {
                    "unknown root UUID"
                } else {
                    "child entry is not a UUID"
                },
            )?;
            structural_guard(
                dirs.contains_key(&child),
                parent,
                Some(&child),
                if root {
                    "src/lib.rs:Store.read_view/root_membership"
                } else {
                    "src/lib.rs:Store.read_view/child_membership"
                },
                if root {
                    "unknown root UUID"
                } else {
                    "unknown child UUID"
                },
            )?;
            let destination = &dirs[&child];
            crate::real_dir(destination)?;
            let expected = if parts.len() == 2 && parts[0].as_os_str() == "trees" {
                roots.push(child.clone());
                PathBuf::from(format!("../nodes/{child}"))
            } else {
                require(
                    parts.len() == 4
                        && parts[0].as_os_str() == "nodes"
                        && parts[2].as_os_str() == "children",
                    "unsafe relationship path",
                )?;
                let parent = parts[1].as_os_str().to_str().ok_or("non-UTF-8 parent")?;
                require(dirs.contains_key(parent), "unknown relationship parent")?;
                members
                    .entry(parent.to_owned())
                    .or_default()
                    .insert(child.clone());
                PathBuf::from(format!("../../{child}"))
            };
            structural_context(
                require(*target == expected, "unsafe child/root link target"),
                parent,
                Some(&child),
                "src/lib.rs:safe_link",
            )?;
            structural_context(
                crate::safe_link(&path.join(p), &expected, destination),
                parent,
                Some(&child),
                "src/lib.rs:safe_link",
            )?;
        }
    }
    let mut nodes = BTreeMap::new();
    let mut children = BTreeMap::new();
    let mut metadata = BTreeMap::new();
    let mut positioned = Vec::new();
    let mut positions = BTreeMap::new();
    for (id, dir) in &dirs {
        require(uuid(id), "node directory is not a canonical full UUID")?;
        crate::real_dir(dir)?;
        crate::optional_dir(&dir.join("children"))?;
        let bytes = |file: &str| -> Result<std::borrow::Cow<'_, [u8]>> {
            match inventory.get(&PathBuf::from(format!("nodes/{id}/{file}"))) {
                Some(e @ (Entry::File(_) | Entry::FileRef { .. })) => e.bytes(),
                _ => Err(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "No such file or directory (missing captured node file)",
                )
                .into()),
            }
        };
        let file = PathBuf::from(format!("nodes/{id}/node.md"));
        let node_bytes = source_error::context(bytes("node.md"), &file, None)?;
        let parsed = node_markdown(&node_bytes, id)?;
        let mut authored = parsed.authored;
        if compact {
            authored.content = String::new();
        }
        let position = parsed.fields.get("position").map(|raw| serde_json::from_str::<u64>(raw)).transpose()?;
        require(position.is_some(), "missing display position")?;
        positions.insert(id.clone(), position);
        positioned.push(id.clone());
        let order = members.remove(id).unwrap_or_default().into_iter().collect();
        metadata.insert(
            id.clone(),
            parsed
                .fields
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v.to_owned()))
                .collect(),
        );
        nodes.insert(id.clone(), authored);
        children.insert(id.clone(), order);
    }
    for id in positioned {
        let order = crate::ordering::sort(children.remove(&id).unwrap_or_default(),
            |child| Ok(positions.get(child).copied().flatten()))?;
        children.insert(id, order);
    }
    Ok((
        Store {
            path,
            nodes,
            children,
            roots,
            inventory,
        },
        metadata,
    ))
}

type Identity = (u64, u64, i64, i64);
fn identities(path: &Path) -> Result<BTreeMap<PathBuf, Identity>> {
    let mut out = BTreeMap::new();
    for dir in [path.to_path_buf(), path.join("nodes"), path.join("trees")] {
        let relative = dir.strip_prefix(path).unwrap_or(Path::new("."));
        let m = source_error::context(
            (|| {
                let m = fs::symlink_metadata(&dir)?;
                require(m.is_dir(), "unsafe store directory")?;
                Ok(m)
            })(),
            if relative.as_os_str().is_empty() {
                Path::new(".")
            } else {
                relative
            },
            None,
        )?;
        // Root/node ctime includes generated output; root-shortcut directory
        // ctime is authored membership (also detects create/delete ABA).
        let times = if dir == path.join("trees") {
            (m.ctime(), m.ctime_nsec())
        } else {
            (0, 0)
        };
        out.insert(dir, (m.dev(), m.ino(), times.0, times.1));
    }
    let paths = crate::node_entries(&path.join("nodes"))?;
    let marker = path.join("nodes/.keep");
    match fs::symlink_metadata(&marker) {
        Ok(m) => {
            out.insert(marker, (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => {
            return source_error::context(Err(error.into()), Path::new("nodes/.keep"), None);
        }
    }
    if paths.len() >= 64 {
        // Each complete physical sweep still settles before byte work starts or
        // its result is accepted. Only disjoint node subtrees run concurrently.
        let (startup, batches) = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            let mut startup = Ok(());
            for chunk in paths.chunks(paths.len().div_ceil(4)) {
                match std::thread::Builder::new().spawn_scoped(scope, move || {
                    let mut batch = BTreeMap::new();
                    node_identities(chunk, &mut batch)
                        .map(|()| batch)
                        .map_err(source_error::WorkerError::capture)
                }) {
                    Ok(handle) => handles.push(handle),
                    Err(error) => {
                        startup = Err(error);
                        break;
                    }
                }
            }
            let batches = handles
                .into_iter()
                .map(|handle| handle.join())
                .collect::<Vec<_>>();
            (startup, batches)
        });
        startup?;
        for batch in batches {
            let batch = batch
                .map_err(|_| "identity worker panicked")?
                .map_err(source_error::WorkerError::restore)?;
            out.extend(batch);
        }
    } else {
        node_identities(&paths, &mut out)?;
    }
    identity_walk(&path.join("trees"), &mut out)?;
    Ok(out)
}
fn identity_walk(p: &Path, out: &mut BTreeMap<PathBuf, Identity>) -> Result<()> {
    for entry in crate::entries(p)? {
        let m = fs::symlink_metadata(&entry)?;
        out.insert(entry.clone(), (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()));
        if m.is_dir() && entry.file_name().is_some_and(|n| n == "children") {
            identity_walk(&entry, out)?;
        }
    }
    Ok(())
}
fn node_identities(
    paths: &[PathBuf],
    out: &mut BTreeMap<PathBuf, Identity>,
) -> Result<()> {
    for dir in paths {
        let relative = PathBuf::from("nodes").join(crate::name(dir)?);
        let m = source_error::context(
            (|| {
                let m = fs::symlink_metadata(&dir)?;
                require(m.is_dir(), "unsafe node directory")?;
                Ok(m)
            })(),
            &relative,
            None,
        )?;
        out.insert(dir.clone(), (m.dev(), m.ino(), 0, 0));
        for file in ["node.md", "children"] {
            let p = dir.join(file);
            let m = match fs::symlink_metadata(&p) {
                Err(error) if file == "children" && error.kind() == std::io::ErrorKind::NotFound => continue,
                result => source_error::context(result.map_err(Into::into), &relative.join(file), None)?,
            };
            out.insert(p.clone(), (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()));
            if file == "children" {
                identity_walk(&p, out)?;
            }
        }
    }
    Ok(())
}

pub(crate) struct Capture {
    pub store: Store,
    pub metadata: Metadata,
    physical: BTreeMap<PathBuf, Identity>,
}
impl Capture {
    /// Candidate validation executes unchanged_all after its policy/field checks.
    /// Keep the initial identity/ABA guard, but defer its duplicate byte inventory
    /// to that mandatory final barrier. No other consumer may accept this alone.
    pub(crate) fn read_for_validation(path: &Path) -> Result<Self> {
        source_error::context(crate::real_dir(path), Path::new("."), None)?;
        let path = fs::canonicalize(path)?;
        let physical = identities(&path)?;
        let (store, metadata) = Store::capture_mode(&path, true)?;
        let capture = Self {
            store,
            metadata,
            physical,
        };
        require(
            identities(&capture.store.path)? == capture.physical,
            "changed source identity",
        )?;
        Ok(capture)
    }

    pub fn unchanged_all(&self) -> Result<()> {
        require(
            identities(&self.store.path)? == self.physical,
            "changed source identity",
        )?;
        let (now, _) = Store::inventory_mode(&self.store.path, true)?;
        require(
            identities(&self.store.path)? == self.physical,
            "changed source identity",
        )?;
        require(
            now == self.store.inventory,
            "changed store bytes",
        )
    }
}
