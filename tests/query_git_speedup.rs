//! End-to-end and unit verification for Git untracked-cache persistence,
//! indexed search cuts, and the opt-in `SIFTTEXT_ASSUME_CLEAN_MAIN` fast path.
use rusqlite::{Connection, OpenFlags};
use sifttext_file_graph::{
    Policy,
    index::git_index_has_untracked_cache,
    outlines::decode_lean,
    search::{Ranking, Request, local_search, search},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const ENTRY: &str = "5e565245-14fe-406c-977c-cf94a9be246b";
const TREE_A: &str = "11111111-1111-4111-8111-000000000001";
const A_CHILD_1: &str = "11111111-1111-4111-8111-000000000002";
const A_CHILD_2: &str = "11111111-1111-4111-8111-000000000003";
const A_LEAF_1: &str = "11111111-1111-4111-8111-000000000004";
const A_LEAF_2: &str = "11111111-1111-4111-8111-000000000005";
const TREE_B: &str = "22222222-2222-4222-8222-000000000001";
const B_CHILD_1: &str = "22222222-2222-4222-8222-000000000002";
const EXTRA_NODE: &str = "33333333-3333-4333-8333-000000000009";

fn clean_command(bin: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut cmd = Command::new(bin);
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") || key == "SIFTTEXT_ASSUME_CLEAN_MAIN" {
            cmd.env_remove(key);
        }
    }
    cmd
}

fn git(repo: &Path, args: &[&str]) -> String {
    let out = clean_command("git")
        .arg("-C")
        .arg(repo)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args([
            "-c",
            "user.name=Speedup Test",
            "-c",
            "user.email=speedup@example.invalid",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn sifttext_cmd(
    args: &[&str],
    env: &[(&str, &str)],
    stdin_bytes: Option<&[u8]>,
    path_override: Option<&str>,
) -> Output {
    let mut cmd = clean_command(env!("CARGO_BIN_EXE_sifttext"));
    cmd.args(args)
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .env("SIFTTEXT_NO_UPDATE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        cmd.env(k, v);
    }
    if let Some(path) = path_override {
        cmd.env("PATH", path);
    }
    if let Some(input) = stdin_bytes {
        cmd.stdin(Stdio::piped());
        let mut child = cmd.spawn().unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        child.wait_with_output().unwrap()
    } else {
        cmd.stdin(Stdio::null());
        cmd.output().unwrap()
    }
}

fn sifttext(args: &[&str], env: &[(&str, &str)]) -> Output {
    sifttext_cmd(args, env, None, None)
}

#[allow(clippy::too_many_arguments)]
fn write_node(
    home: &Path,
    id: &str,
    name: &str,
    summary: &str,
    position: u64,
    status: &str,
    deferred_reason: Option<&str>,
    warnings: Option<&str>,
    body: &str,
    children: &[&str],
) {
    let dir = home.join("nodes").join(id);
    fs::create_dir_all(dir.join("children")).unwrap();
    let mut front = format!(
        "---\nid: {id:?}\nname: {name:?}\nmicro_summary: {summary:?}\nstatus: {status:?}\nposition: {position}\nsee_also: []\n"
    );
    if let Some(reason) = deferred_reason {
        front.push_str(&format!("deferred_reason: {reason:?}\n"));
    }
    if let Some(warn) = warnings {
        front.push_str(&format!("warnings: {warn:?}\n"));
    }
    front.push_str("---\n");
    front.push_str(body);
    front.push('\n');
    fs::write(dir.join("node.md"), front).unwrap();
    for child in children {
        let link = dir.join("children").join(child);
        if fs::symlink_metadata(&link).is_err() {
            symlink(format!("../../{child}"), link).unwrap();
        }
    }
}

fn build_fixture_home(base: &Path, detached: bool) -> (PathBuf, String) {
    let home = base.join("home");
    fs::create_dir_all(home.join("trees")).unwrap();
    fs::create_dir_all(home.join("nodes")).unwrap();
    fs::create_dir_all(home.join(".sifttext")).unwrap();
    fs::write(
        home.join(".sifttext/config.json"),
        "{\n  \"order_format_version\": 1,\n  \"link_format_version\": 1,\n  \"node_links_format_version\": 1\n}\n",
    )
    .unwrap();

    write_node(
        &home,
        ENTRY,
        "Agent Entrypoint",
        "Starting instructions for test home",
        10,
        "resolved",
        None,
        None,
        "Read this entrypoint before starting work.",
        &[],
    );
    write_node(
        &home,
        TREE_A,
        "Firecracker Runtime",
        "Hosted Linux Firecracker VM runtime notes",
        20,
        "in_progress",
        None,
        Some("Root Firecracker warning: keep guest disk read-only."),
        "Firecracker microVM startup and Linux kernel tuning.",
        &[A_CHILD_1, A_CHILD_2],
    );
    write_node(
        &home,
        A_CHILD_1,
        "Guest Storage",
        "Virtio block and NVMe storage layout",
        10,
        "in_progress",
        None,
        Some("Intermediate storage warning: never mutate sealed work disk."),
        "Storage uses NVMe ext4 partitions instead of spinning hdd platters.",
        &[A_LEAF_1, A_LEAF_2],
    );
    write_node(
        &home,
        A_CHILD_2,
        "Legacy HDD Notes",
        "Deprecated spinning disk diagnostics",
        20,
        "deferred",
        Some("Replaced by NVMe storage."),
        None,
        "Legacy Firecracker hdd latency notes kept for history.",
        &[],
    );
    write_node(
        &home,
        A_LEAF_1,
        "Untracked Cache",
        "Git UNTR extension cuts Linux stat latency",
        10,
        "resolved",
        None,
        None,
        "Persisting Git untracked cache eliminates directory readdir overhead on Firecracker guests.",
        &[],
    );
    write_node(
        &home,
        A_LEAF_2,
        "Indexed Ancestor Walk",
        "SQLite child_links index avoids full nodes table scans",
        20,
        "resolved",
        None,
        None,
        "Walking child_links via child_links_target resolves search ancestors in microseconds.",
        &[],
    );
    write_node(
        &home,
        TREE_B,
        "SQLite Search Tuning",
        "FTS5 ranking and query plan discipline",
        30,
        "in_progress",
        None,
        None,
        "BM25 ranking with external content FTS5 tables and covering indexes.",
        &[B_CHILD_1],
    );
    write_node(
        &home,
        B_CHILD_1,
        "Attested Clean Main",
        "Zero-subprocess HEAD verification for read-only commands",
        10,
        "in_progress",
        None,
        None,
        "Firecracker guest runner attests clean main commit SHA for search and outline.",
        &[],
    );

    for root in [ENTRY, TREE_A, TREE_B] {
        symlink(format!("../nodes/{root}"), home.join("trees").join(root)).unwrap();
    }

    git(&home, &["init", "-b", "main"]);
    git(&home, &["add", "--all", "--", "nodes", "trees"]);
    git(&home, &["commit", "-m", "initial fixture"]);
    let head = git(&home, &["rev-parse", "HEAD"]);
    if detached {
        git(&home, &["checkout", "--detach", &head]);
    }
    let home = fs::canonicalize(&home).unwrap();
    let indexed = sifttext(&["index", home.to_str().unwrap()], &[]);
    assert!(
        indexed.status.success(),
        "sifttext index failed: {}",
        String::from_utf8_lossy(&indexed.stderr)
    );
    (home, head)
}

fn strip_instructions_timestamps(text: &str) -> String {
    text.lines()
        .filter(|line| {
            !line.starts_with("utc-time:") && !line.starts_with("system-local-time:")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn untracked_cache_parser_handles_v2_v3_v4_and_corrupt_inputs() {
    let temp = tempfile::tempdir().unwrap();
    for version in ["2", "3", "4"] {
        let repo = temp.path().join(format!("repo-v{version}"));
        fs::create_dir_all(repo.join("dir/sub")).unwrap();
        fs::write(repo.join("dir/a.txt"), "alpha\n").unwrap();
        fs::write(repo.join("dir/sub/b.txt"), "beta\n").unwrap();
        git(&repo, &["init", "-b", "main"]);
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-m", "init"]);
        git(&repo, &["update-index", "--index-version", version]);
        git(&repo, &["update-index", "--no-untracked-cache"]);

        let raw_before = fs::read(repo.join(".git/index")).unwrap();
        assert!(
            !git_index_has_untracked_cache(&raw_before),
            "index v{version} unexpectedly reported UNTR before priming"
        );

        let primed = clean_command("git")
            .arg("-C")
            .arg(&repo)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_OPTIONAL_LOCKS", "1")
            .args([
                "-c",
                "core.untrackedCache=true",
                "status",
                "--porcelain=v1",
                "-z",
                "--untracked-files=normal",
            ])
            .output()
            .unwrap();
        assert!(primed.status.success(), "{primed:?}");

        let raw_after = fs::read(repo.join(".git/index")).unwrap();
        assert!(
            git_index_has_untracked_cache(&raw_after),
            "index v{version} missing UNTR after priming"
        );

        git(&repo, &["update-index", "--no-untracked-cache"]);
        let raw_stripped = fs::read(repo.join(".git/index")).unwrap();
        assert!(
            !git_index_has_untracked_cache(&raw_stripped),
            "index v{version} still reported UNTR after stripping"
        );
    }

    // Malformed, empty, or unknown index versions fail conservatively to `true`
    // so Checkpoint::IfMissing never loops trying to rewrite unreadable indexes.
    assert!(git_index_has_untracked_cache(&[]));
    assert!(git_index_has_untracked_cache(b"NOPE000000000000000000000000000000"));
    assert!(git_index_has_untracked_cache(&[
        b'D', b'I', b'R', b'C', 0, 0, 0, 9, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        0, 0, 0, 0, 0, 0,
    ]));
    // Valid empty v2 index (0 entries, 20-byte checksum, no extensions) -> false.
    let mut empty_v2 = Vec::new();
    empty_v2.extend_from_slice(b"DIRC");
    empty_v2.extend_from_slice(&2u32.to_be_bytes());
    empty_v2.extend_from_slice(&0u32.to_be_bytes());
    empty_v2.extend_from_slice(&[0u8; 20]);
    assert!(!git_index_has_untracked_cache(&empty_v2));
}

#[test]
fn untracked_cache_persists_without_fsmonitor_and_preserves_git_config_and_dirty_visibility() {
    let temp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(temp.path()).unwrap();
    let (home, _head) = build_fixture_home(&base, true);
    let home_str = home.to_str().unwrap();

    // `sifttext index` persists UNTR without touching `.git/config` or needing fsmonitor.
    let config_before = fs::read(home.join(".git/config")).unwrap();
    let config_text = String::from_utf8_lossy(&config_before);
    assert!(
        !config_text.contains("untrackedCache") && !config_text.contains("fsmonitor"),
        "unexpected accelerator key in .git/config:\n{config_text}"
    );
    assert!(
        git_index_has_untracked_cache(&fs::read(home.join(".git/index")).unwrap()),
        "expected sifttext index to persist UNTR extension"
    );

    // Strip UNTR (simulating a sealed build or external checkout) and verify that
    // the first writable search re-primes UNTR once, while the second warm search
    // leaves `.git/index` untouched (steady-state GIT_OPTIONAL_LOCKS=0).
    git(&home, &["update-index", "--no-untracked-cache"]);
    assert!(!git_index_has_untracked_cache(
        &fs::read(home.join(".git/index")).unwrap()
    ));

    let first_search = sifttext(&["search", home_str, "Firecracker", "-y"], &[]);
    assert!(first_search.status.success(), "{first_search:?}");
    assert!(
        git_index_has_untracked_cache(&fs::read(home.join(".git/index")).unwrap()),
        "expected first writable search to re-prime missing UNTR extension"
    );
    assert_eq!(
        fs::read(home.join(".git/config")).unwrap(),
        config_before,
        "UNTR persistence must not modify .git/config"
    );

    let idx_meta_before = fs::symlink_metadata(home.join(".git/index")).unwrap();
    let second_search = sifttext(&["search", home_str, "Firecracker", "-y"], &[]);
    assert!(second_search.status.success(), "{second_search:?}");
    assert_eq!(second_search.stdout, first_search.stdout);
    let idx_meta_after = fs::symlink_metadata(home.join(".git/index")).unwrap();
    assert_eq!(
        (
            idx_meta_before.ino(),
            idx_meta_before.mtime(),
            idx_meta_before.mtime_nsec(),
        ),
        (
            idx_meta_after.ino(),
            idx_meta_after.mtime(),
            idx_meta_after.mtime_nsec(),
        ),
        "steady-state warm search with UNTR present must not rewrite .git/index"
    );

    // Untracked new node directory and modified committed node are discovered immediately.
    write_node(
        &home,
        EXTRA_NODE,
        "Ephemeral Quantum Probe",
        "Fresh untracked node created after UNTR prime",
        30,
        "in_progress",
        None,
        None,
        "Unique untracked sentinel xylophone987.",
        &[],
    );
    symlink(
        format!("../../{EXTRA_NODE}"),
        home.join("nodes")
            .join(TREE_B)
            .join("children")
            .join(EXTRA_NODE),
    )
    .unwrap();
    let leaf_path = home.join("nodes").join(A_LEAF_1).join("node.md");
    let orig_leaf = fs::read_to_string(&leaf_path).unwrap();
    fs::write(&leaf_path, format!("{orig_leaf}Modified sentinel quartz432.\n")).unwrap();

    let found_untracked = sifttext(&["search", home_str, "xylophone987", "-y"], &[]);
    assert!(found_untracked.status.success(), "{found_untracked:?}");
    let parsed_untracked = decode_lean(std::str::from_utf8(&found_untracked.stdout).unwrap()).unwrap();
    assert_eq!(parsed_untracked["total_matches"], 1);
    assert_eq!(parsed_untracked["rows"][0]["id"], EXTRA_NODE);

    let found_modified = sifttext(&["search", home_str, "quartz432", "-y"], &[]);
    assert!(found_modified.status.success(), "{found_modified:?}");
    let parsed_modified = decode_lean(std::str::from_utf8(&found_modified.stdout).unwrap()).unwrap();
    assert_eq!(parsed_modified["total_matches"], 1);
    assert_eq!(parsed_modified["rows"][0]["id"], A_LEAF_1);

    // Cleanup dirty changes restores exact clean search output.
    fs::write(&leaf_path, orig_leaf).unwrap();
    fs::remove_file(home.join("nodes").join(TREE_B).join("children").join(EXTRA_NODE)).unwrap();
    fs::remove_dir_all(home.join("nodes").join(EXTRA_NODE)).unwrap();
    let clean_again = sifttext(&["search", home_str, "Firecracker", "-y"], &[]);
    assert!(clean_again.status.success(), "{clean_again:?}");
    assert_eq!(clean_again.stdout, first_search.stdout);
}

#[test]
fn indexed_search_semantics_cover_multi_phrasing_under_not_empty_redacted_ancestors_and_boosts() {
    let temp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(temp.path()).unwrap();
    let (home, _head) = build_fixture_home(&base, true);
    let home_str = home.to_str().unwrap();

    // 1. Single phrasing + ancestor warning inheritance.
    let single = sifttext(&["search", home_str, "untracked cache", "-y"], &[]);
    assert!(single.status.success(), "{single:?}");
    let single_val = decode_lean(std::str::from_utf8(&single.stdout).unwrap()).unwrap();
    assert_eq!(single_val["total_matches"], 1);
    assert_eq!(single_val["rows"][0]["id"], A_LEAF_1);
    assert_eq!(
        single_val[format!("warnings_{TREE_A}")],
        "Root Firecracker warning: keep guest disk read-only."
    );
    assert_eq!(
        single_val[format!("warnings_{A_CHILD_1}")],
        "Intermediate storage warning: never mutate sealed work disk."
    );

    // 2. Multi-phrasing RRF union count (without full-corpus json_each).
    let multi = sifttext(
        &["search", home_str, "untracked cache", "bm25", "-y"],
        &[],
    );
    assert!(multi.status.success(), "{multi:?}");
    let multi_val = decode_lean(std::str::from_utf8(&multi.stdout).unwrap()).unwrap();
    assert_eq!(multi_val["total_matches"], 2);
    let multi_ids: BTreeSet<&str> = multi_val["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["id"].as_str().unwrap())
        .collect();
    assert_eq!(multi_ids, BTreeSet::from([A_LEAF_1, TREE_B]));

    // 3. `--under` full UUID and unambiguous prefix + ambiguous/missing prefix refusals.
    let under_full = sifttext(&["search", home_str, "Firecracker", TREE_A, "-y"], &[]);
    assert!(under_full.status.success(), "{under_full:?}");
    let under_flag = sifttext(
        &["search", home_str, "Firecracker", "--under", TREE_A, "-y"],
        &[],
    );
    assert!(under_flag.status.success(), "{under_flag:?}");
    assert_eq!(under_full.stdout, under_flag.stdout);
    let under_prefix = sifttext(
        &["search", home_str, "Firecracker", "--under", "22222222-2222-4222-8222-000000000001", "-y"],
        &[],
    );
    assert!(under_prefix.status.success(), "{under_prefix:?}");
    let under_b_val = decode_lean(std::str::from_utf8(&under_prefix.stdout).unwrap()).unwrap();
    assert_eq!(under_b_val["total_matches"], 1);
    assert_eq!(under_b_val["rows"][0]["id"], B_CHILD_1);

    // Unambiguous short prefix on ENTRY (`5e565245`) vs ambiguous (`22222222`) vs missing.
    let entry_prefix = sifttext(
        &["search", home_str, "entrypoint", "--under", "5e565245", "-y"],
        &[],
    );
    assert!(entry_prefix.status.success(), "{entry_prefix:?}");
    let entry_val = decode_lean(std::str::from_utf8(&entry_prefix.stdout).unwrap()).unwrap();
    assert_eq!(entry_val["total_matches"], 1);
    assert_eq!(entry_val["rows"][0]["id"], ENTRY);

    let ambig = sifttext(
        &["search", home_str, "Firecracker", "--under", "22222222", "-y"],
        &[],
    );
    assert!(!ambig.status.success(), "ambiguous --under prefix must fail: {ambig:?}");
    let missing = sifttext(
        &["search", home_str, "Firecracker", "--under", "deadbeef", "-y"],
        &[],
    );
    assert!(!missing.status.success(), "missing --under prefix must fail: {missing:?}");

    // 4. `NOT` exclusion (`-hdd` excludes A_CHILD_1 and A_CHILD_2).
    let policy = Policy::checked(Path::new(env!("CARGO_MANIFEST_DIR"))).unwrap();
    let excluded = sifttext(&["search", home_str, "Firecracker -hdd", "-y"], &[]);
    assert!(excluded.status.success(), "{excluded:?}");
    assert!(
        std::str::from_utf8(&excluded.stdout)
            .unwrap()
            .contains("total_matches:3\n")
    );
    let excluded_outcome = local_search(&policy, &home, "Firecracker -hdd", None).unwrap();
    assert_eq!(excluded_outcome.total_matches, 3);
    let excluded_ids: BTreeSet<&str> = excluded_outcome
        .hits
        .iter()
        .map(|hit| hit.id.as_str())
        .collect();
    assert_eq!(excluded_ids, BTreeSet::from([TREE_A, A_LEAF_1, B_CHILD_1]));

    // 5. Empty / stopword-only browse query returns full corpus count (8 nodes).
    let browse = sifttext(&["search", home_str, "the", "-y"], &[]);
    assert!(browse.status.success(), "{browse:?}");
    let browse_text = std::str::from_utf8(&browse.stdout).unwrap();
    assert!(
        browse_text.contains("total_matches:8\n"),
        "expected total_matches:8 in browse output:\n{browse_text}"
    );
    let browse_outcome = local_search(&policy, &home, "the", None).unwrap();
    assert_eq!(browse_outcome.total_matches, 8);
    assert_eq!(browse_outcome.hits.len(), 8);

    // 6. Direct library `search()` checks filtered `readable_ids` with redacted
    // intermediate ancestor AND explicit per-node `boosts` + pagination.
    let readable = BTreeSet::from([TREE_A.to_owned(), A_LEAF_1.to_owned(), B_CHILD_1.to_owned()]);
    let mut boosts = BTreeMap::new();
    boosts.insert(B_CHILD_1.to_owned(), 50.0);
    let ranking = Ranking {
        title_weight: 2.0,
        boosts,
    };
    let outcome = search(
        &policy,
        &Request {
            store: &home,
            base_store: None,
            query: "Firecracker",
            under_node_id: None,
            readable_ids: &readable,
            limit: 10,
            offset: 0,
            ranking: &ranking,
            pause_before_accept: None,
        },
    )
    .unwrap();
    assert_eq!(outcome.status, "current");
    assert_eq!(outcome.total_matches, 3);
    assert_eq!(
        outcome.hits[0].id, B_CHILD_1,
        "boosted node must rank first"
    );
    // In `rows`, A_CHILD_1 is NOT in `readable_ids`, so it is replaced by a
    // redacted placeholder at depth 1 while TREE_A (depth 0) and A_LEAF_1 (depth 2)
    // remain intact with zero leakage of A_CHILD_1's identity or warnings.
    let leaf_row = outcome
        .rows
        .iter()
        .find(|row| row.get("id").and_then(|v| v.as_str()) == Some(A_LEAF_1))
        .expect("missing A_LEAF_1 row");
    assert_eq!(leaf_row["depth"], 2);
    assert!(
        outcome
            .rows
            .iter()
            .any(|row| row["depth"] == 1 && row["unavailable"] == true),
        "expected unavailable placeholder row at depth 1: {:?}",
        outcome.rows
    );
    let serialized_rows = serde_json::to_string(&outcome.rows).unwrap();
    assert!(
        !serialized_rows.contains(A_CHILD_1)
            && !serialized_rows.contains("Guest Storage")
            && !serialized_rows.contains("Intermediate storage warning"),
        "unreadable ancestor leaked into search rows: {serialized_rows}"
    );
}

#[test]
fn attested_clean_main_fast_path_matches_exact_outputs_and_fails_closed() {
    let temp = tempfile::tempdir().unwrap();
    let base = fs::canonicalize(temp.path()).unwrap();

    // Create a poisoned PATH directory where `git` always fails with exit 99
    // (while keeping system tools like bash/sort/cut/fd reachable).
    let poison_bin = base.join("poison-bin");
    fs::create_dir_all(&poison_bin).unwrap();
    let fake_git = poison_bin.join("git");
    fs::write(&fake_git, "#!/bin/sh\necho poisoned-git-invoked >&2\nexit 99\n").unwrap();
    fs::set_permissions(&fake_git, fs::Permissions::from_mode(0o755)).unwrap();
    let poisoned_path = format!(
        "{}:{}",
        poison_bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // Part A: Detached HEAD + loose branch ref (`refs/heads/main`) both run with
    // ZERO git subprocesses when SIFTTEXT_ASSUME_CLEAN_MAIN=<HEAD>, and packed
    // refs fall back cleanly to `git rev-parse` while still skipping `git status`.
    for (label, detached) in [("detached", true), ("branch", false)] {
        let dir = base.join(label);
        fs::create_dir_all(&dir).unwrap();
        let (home, head) = build_fixture_home(&dir, detached);
        let home_str = home.to_str().unwrap();

        let env = [("SIFTTEXT_ASSUME_CLEAN_MAIN", head.as_str())];
        let outline_stdin = format!("{TREE_A}\n{TREE_B}\n");
        let cases: Vec<(&str, Vec<&str>, Option<&[u8]>)> = vec![
            ("search_1p", vec!["search", home_str, "Firecracker", "-y"], None),
            (
                "search_2p",
                vec!["search", home_str, "untracked cache", "covering indexes", "-y"],
                None,
            ),
            (
                "search_under",
                vec!["search", home_str, "Firecracker", TREE_A, "-y"],
                None,
            ),
            ("outline_shallow", vec!["outline", home_str, TREE_A], None),
            ("outline_full", vec!["outline", home_str, TREE_A, "full", "-y"], None),
            ("outline_asc", vec!["outline", home_str, A_LEAF_1, "asc"], None),
            (
                "outline_stdin",
                vec!["outline", home_str, "-"],
                Some(outline_stdin.as_bytes()),
            ),
            ("instructions", vec!["instructions", home_str], None),
        ];

        for (name, args, stdin_bytes) in &cases {
            let baseline = sifttext_cmd(args, &[], *stdin_bytes, None);
            assert!(
                baseline.status.success(),
                "{label}/{name} baseline failed: {}",
                String::from_utf8_lossy(&baseline.stderr)
            );
            // Prove zero `git` subprocesses on the direct fast path via poisoned PATH!
            let fast = sifttext_cmd(args, &env, *stdin_bytes, Some(&poisoned_path));
            assert!(
                fast.status.success(),
                "{label}/{name} attested fast path unexpectedly invoked git or failed: {}",
                String::from_utf8_lossy(&fast.stderr)
            );
            if *name == "instructions" {
                assert_eq!(
                    strip_instructions_timestamps(std::str::from_utf8(&fast.stdout).unwrap()),
                    strip_instructions_timestamps(std::str::from_utf8(&baseline.stdout).unwrap()),
                    "{label}/{name} output mismatch"
                );
            } else {
                assert_eq!(fast.stdout, baseline.stdout, "{label}/{name} output mismatch");
            }
        }

        // Packed-refs branch fallback: pack refs so `.git/refs/heads/main` disappears,
        // verify attested search still succeeds (via `git rev-parse`) with exact output.
        if !detached {
            git(&home, &["pack-refs", "--all", "--prune"]);
            assert!(!home.join(".git/refs/heads/main").exists());
            let baseline = sifttext(&["search", home_str, "Firecracker", "-y"], &[]);
            let packed_fast = sifttext(&["search", home_str, "Firecracker", "-y"], &env);
            assert!(packed_fast.status.success(), "{packed_fast:?}");
            assert_eq!(packed_fast.stdout, baseline.stdout);
        }
    }

    // Part B: Fail-closed boundaries.
    let fail_dir = base.join("fail-closed");
    fs::create_dir_all(&fail_dir).unwrap();
    let (home, head) = build_fixture_home(&fail_dir, true);
    let home_str = home.to_str().unwrap();

    // B1. Read-only `.sifttext` directory succeeds with matching attestation.
    let cache_dir = home.join(".sifttext");
    let db_path = cache_dir.join("index.sqlite");
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o444)).unwrap();
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o555)).unwrap();
    let ro_out = sifttext_cmd(
        &["search", home_str, "Firecracker", "-y"],
        &[("SIFTTEXT_ASSUME_CLEAN_MAIN", head.as_str())],
        None,
        Some(&poisoned_path),
    );
    fs::set_permissions(&cache_dir, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&db_path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(
        ro_out.status.success(),
        "read-only attested query failed: {}",
        String::from_utf8_lossy(&ro_out.stderr)
    );

    // B2. Linked draft worktree sharing <MAIN_HEAD> MUST ignore attestation and
    // detect uncommitted edits!
    let draft = fail_dir.join("draft-wt");
    git(&home, &["worktree", "add", "--detach", draft.to_str().unwrap(), &head]);
    let draft = fs::canonicalize(&draft).unwrap();
    assert!(draft.join(".git").is_file(), "expected linked worktree .git file");
    let draft_str = draft.to_str().unwrap();
    assert!(sifttext(&["index", draft_str], &[]).status.success());
    let draft_leaf = draft.join("nodes").join(A_LEAF_1).join("node.md");
    let orig_draft_leaf = fs::read_to_string(&draft_leaf).unwrap();
    fs::write(
        &draft_leaf,
        format!("{orig_draft_leaf}Linked draft sentinel obsidian777.\n"),
    )
    .unwrap();
    let draft_search = sifttext(
        &["search", draft_str, "obsidian777", "-y"],
        &[("SIFTTEXT_ASSUME_CLEAN_MAIN", head.as_str())],
    );
    assert!(draft_search.status.success(), "{draft_search:?}");
    let draft_val = decode_lean(std::str::from_utf8(&draft_search.stdout).unwrap()).unwrap();
    assert_eq!(
        draft_val["total_matches"], 1,
        "linked draft worktree must never skip git status under main attestation"
    );
    git(&home, &["worktree", "remove", "--force", draft_str]);

    // B3. Invalid / mismatched env values fall back to full `git status` and see dirty edits.
    let main_leaf = home.join("nodes").join(A_LEAF_1).join("node.md");
    let orig_main_leaf = fs::read_to_string(&main_leaf).unwrap();
    fs::write(
        &main_leaf,
        format!("{orig_main_leaf}Dirty main sentinel amethyst555.\n"),
    )
    .unwrap();
    let uppercase = head.to_ascii_uppercase();
    let short = &head[..39];
    let wrong = "0000000000000000000000000000000000000000";
    for bad in ["", short, uppercase.as_str(), wrong, "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz"] {
        let out = sifttext(
            &["search", home_str, "amethyst555", "-y"],
            &[("SIFTTEXT_ASSUME_CLEAN_MAIN", bad)],
        );
        assert!(out.status.success(), "bad env {bad:?} failed: {out:?}");
        let val = decode_lean(std::str::from_utf8(&out.stdout).unwrap()).unwrap();
        assert_eq!(
            val["total_matches"], 1,
            "invalid/mismatched env {bad:?} must fall back to git status"
        );
    }

    // B4. Index was just refreshed dirty (`git_working != sha256(git_tree)`,
    // `git_head` deleted). Passing the *matching* SHA now MUST fall back to
    // full `git status` and STILL see the dirty edit!
    let dirty_with_matching_env = sifttext(
        &["search", home_str, "amethyst555", "-y"],
        &[("SIFTTEXT_ASSUME_CLEAN_MAIN", head.as_str())],
    );
    assert!(dirty_with_matching_env.status.success(), "{dirty_with_matching_env:?}");
    let dirty_val =
        decode_lean(std::str::from_utf8(&dirty_with_matching_env.stdout).unwrap()).unwrap();
    assert_eq!(
        dirty_val["total_matches"], 1,
        "dirty index must not trust matching SIFTTEXT_ASSUME_CLEAN_MAIN"
    );

    // B5. Non-read-only `sifttext index` ignores SIFTTEXT_ASSUME_CLEAN_MAIN,
    // detects dirty edit, and omits `metadata.git_head`.
    let idx_dirty = sifttext(
        &["index", home_str],
        &[("SIFTTEXT_ASSUME_CLEAN_MAIN", head.as_str())],
    );
    assert!(idx_dirty.status.success(), "{idx_dirty:?}");
    {
        let conn = Connection::open_with_flags(&db_path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let git_head: Option<String> = conn
            .query_row("SELECT value FROM metadata WHERE key='git_head'", [], |r| r.get(0))
            .ok();
        assert!(
            git_head.is_none(),
            "dirty index must not record metadata.git_head: {git_head:?}"
        );
    }

    // B6. Stale index (new commit checked out without re-indexing) + matching
    // env var + concurrent dirty edit MUST fall back to full `git status`
    // (never stamp the stale index clean under the attestation!).
    fs::write(&main_leaf, &orig_main_leaf).unwrap();
    assert!(sifttext(&["index", home_str], &[]).status.success());
    let b_child_path = home.join("nodes").join(B_CHILD_1).join("node.md");
    let orig_b_child = fs::read_to_string(&b_child_path).unwrap();
    fs::write(&b_child_path, format!("{orig_b_child}Committed v2 sentinel emerald888.\n")).unwrap();
    git(&home, &["add", "nodes"]);
    git(&home, &["commit", "-m", "second commit"]);
    let head2 = git(&home, &["rev-parse", "HEAD"]);
    assert_ne!(head2, head);
    // Also introduce an uncommitted edit on top of head2 BEFORE querying.
    fs::write(&main_leaf, format!("{orig_main_leaf}Dirty on v2 sentinel topaz999.\n")).unwrap();

    let stale_out = sifttext(
        &["search", home_str, "topaz999", "-y"],
        &[("SIFTTEXT_ASSUME_CLEAN_MAIN", head2.as_str())],
    );
    assert!(stale_out.status.success(), "{stale_out:?}");
    let stale_val = decode_lean(std::str::from_utf8(&stale_out.stdout).unwrap()).unwrap();
    assert_eq!(
        stale_val["total_matches"], 1,
        "stale index under matching attestation must fall back to full git status and see dirty edits"
    );
    let v2_out = sifttext(
        &["search", home_str, "emerald888", "-y"],
        &[("SIFTTEXT_ASSUME_CLEAN_MAIN", head2.as_str())],
    );
    assert!(v2_out.status.success(), "{v2_out:?}");
    let v2_val = decode_lean(std::str::from_utf8(&v2_out.stdout).unwrap()).unwrap();
    assert_eq!(v2_val["total_matches"], 1);
}
