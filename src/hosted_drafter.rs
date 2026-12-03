//! Client for the hosted Drafter service (`/api/drafter/jobs`) using unified credits.
use crate::{
    Policy, Result,
    account::SyncAccess,
    checked_publication, local, require,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    io::Write,
    path::{Component, Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

const ROOT: &str = "/api/drafter/jobs";
const BUNDLE_LIMIT: usize = 32 * 1024 * 1024;
const MAX_POLL_SECONDS: u64 = 960;

fn git_cmd(repo: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    for (k, _) in std::env::vars_os() {
        if k.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(k);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .arg("-C")
        .arg(repo)
        .args([
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.attributesFile=/dev/null",
            "-c",
            "commit.gpgSign=false",
        ])
        .args(args);
    cmd
}

fn git_stdout(repo: &Path, args: &[&str]) -> Result<String> {
    let out = git_cmd(repo, args).output()?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!("git {} failed: {}", args.first().copied().unwrap_or(""), stderr.trim()).into());
    }
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn oid(value: &str) -> Result<&str> {
    require(
        value.len() == 40 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid 40-character Git object ID",
    )?;
    Ok(value)
}

pub fn accepted_head(home: &Path) -> Result<String> {
    let head = git_stdout(home, &["rev-parse", "refs/heads/main"])?;
    oid(&head)?;
    Ok(head)
}

pub fn create_base_bundle(home: &Path) -> Result<(String, String)> {
    let base = accepted_head(home)?;
    let bundle = tempfile::Builder::new().prefix("sifttext-draft-base-").tempfile()?;
    let path = bundle.path().to_str().ok_or("non-UTF-8 bundle path")?;
    git_stdout(home, &["bundle", "create", path, "refs/heads/main"])?;
    let bytes = fs::read(bundle.path())?;
    require(
        !bytes.is_empty() && bytes.len() <= BUNDLE_LIMIT,
        "knowledge bundle exceeds 32 MiB direct-upload limit; enable `sifttext sync` to draft large histories",
    )?;
    Ok((base, STANDARD.encode(&bytes)))
}

fn poll_job(access: &mut SyncAccess, job_id: &str) -> Result<Value> {
    let start = Instant::now();
    let mut last_stage = String::new();
    loop {
        let (status, mut value) = access.request("GET", &format!("{ROOT}/{job_id}"), None)?;
        if status == 202 {
            let stage = value["stage"].as_str().unwrap_or("running");
            if stage != last_stage {
                let mut err = std::io::stderr().lock();
                let _ = writeln!(err, "Hosted Drafter ({job_id}): {stage}...");
                let _ = err.flush();
                last_stage = stage.to_owned();
            }
            if start.elapsed() > Duration::from_secs(MAX_POLL_SECONDS) {
                return Err(format!(
                    "Hosted Drafter is still running. Retrieve later with: sifttext draft-result {job_id}"
                )
                .into());
            }
            let wait = value["retry_after"].as_u64().unwrap_or(3).clamp(1, 10);
            thread::sleep(Duration::from_secs(wait));
            continue;
        }
        value["http_status"] = json!(status);
        return Ok(value);
    }
}

pub fn submit_and_poll(
    home: &Path,
    chat_bytes: &[u8],
    request_text: Option<&str>,
    dry_run: bool,
    use_synced_tree: bool,
) -> Result<Value> {
    let upload = crate::hosted_checks::upload_trial_chat(chat_bytes)?;
    let chat_sha256 = upload["sha256"]
        .as_str()
        .ok_or("missing sha256 from chat upload receipt")?
        .to_owned();

    let mut access = SyncAccess::checks()?;
    let mut extra_headers: Vec<(&str, String)> = Vec::new();
    let body = if use_synced_tree {
        let workspace_resource = format!("{}/mcp", crate::account::WORKSPACE_ORIGIN);
        let ws = SyncAccess::open(&workspace_resource)?;
        let ws_token = ws.token()?.to_owned();
        extra_headers.push((
            "X-SiftText-Workspace-Authorization",
            format!("Bearer {ws_token}"),
        ));
        json!({
            "chat_sha256": chat_sha256,
            "request": request_text.unwrap_or(""),
            "dry_run": dry_run,
            "use_synced_tree": true,
            "push_to_sync": !dry_run,
        })
    } else {
        let (base_commit, bundle_b64) = create_base_bundle(home)?;
        json!({
            "chat_sha256": chat_sha256,
            "request": request_text.unwrap_or(""),
            "dry_run": dry_run,
            "use_synced_tree": false,
            "push_to_sync": false,
            "base_commit": base_commit,
            "base_bundle_b64": bundle_b64,
        })
    };

    let key = format!("draft_{}", crate::account::random()?);
    let header_refs: Vec<(&str, &str)> = extra_headers
        .iter()
        .map(|(k, v)| (*k, v.as_str()))
        .collect();
    let (status, mut value) =
        access.request_with_headers("POST", ROOT, Some(&body), Some(&key), &header_refs)?;

    if status == 402 {
        value["http_status"] = json!(402);
        return Ok(value);
    }
    if status == 202 {
        let job_id = value["request_id"]
            .as_str()
            .ok_or("hosted Drafter returned 202 without request_id")?
            .to_owned();
        {
            let mut err = std::io::stderr().lock();
            let _ = writeln!(err, "Job: {job_id} (retrieve anytime: sifttext draft-result {job_id})");
            let _ = err.flush();
        }
        return poll_job(&mut access, &job_id);
    }
    value["http_status"] = json!(status);
    Ok(value)
}

pub fn retrieve(job_id: &str) -> Result<Value> {
    let mut access = SyncAccess::checks()?;
    let (status, mut value) = access.request("GET", &format!("{ROOT}/{job_id}"), None)?;
    if status == 202 {
        return poll_job(&mut access, job_id);
    }
    value["http_status"] = json!(status);
    Ok(value)
}

pub fn delete(job_id: &str) -> Result<()> {
    let mut access = SyncAccess::checks()?;
    let (status, value) = access.request("DELETE", &format!("{ROOT}/{job_id}"), None)?;
    require(
        status == 204,
        &format!(
            "Could not delete hosted Drafter job (HTTP {status}): {}",
            value["detail"].as_str().unwrap_or("unknown error")
        ),
    )?;
    Ok(())
}

/// Apply the incremental Git bundle returned by the hosted Drafter via Core's checked
/// `local::submit_received` path, then optionally retain/link the local chat artifact.
pub fn apply_bundle_and_artifacts(
    policy: &Policy,
    home: &Path,
    chat_file: Option<&Path>,
    response: &Value,
) -> Result<Value> {
    let commit = oid(
        response["commit"]
            .as_str()
            .ok_or("hosted Drafter response missing commit")?,
    )?;
    let local_head = accepted_head(home)?;
    let mut applied_commit = local_head.clone();

    if local_head != commit {
        let encoded = response["bundle_b64"]
            .as_str()
            .ok_or("hosted Drafter response missing bundle_b64 for local import")?;
        let bundle_bytes = STANDARD
            .decode(encoded)
            .map_err(|_| "invalid base64 in hosted Drafter bundle")?;
        require(
            !bundle_bytes.is_empty() && bundle_bytes.len() <= BUNDLE_LIMIT,
            "hosted Drafter bundle exceeds 32 MiB limit",
        )?;

        let mut bundle = tempfile::Builder::new().prefix("sifttext-draft-in-").tempfile()?;
        bundle.write_all(&bundle_bytes)?;
        let bundle_path = bundle.path().to_str().ok_or("non-UTF-8 bundle path")?;

        git_stdout(home, &["bundle", "verify", bundle_path])?;
        let heads = git_stdout(home, &["bundle", "list-heads", bundle_path])?;
        let expected_head = format!("{commit} refs/heads/main");
        require(
            heads.lines().any(|line| line.trim() == expected_head),
            "hosted Drafter bundle does not advertise expected commit on refs/heads/main",
        )?;
        let temp_ref = format!("refs/sifttext/hosted-drafter/{commit}");
        git_stdout(home, &["fetch", "--no-tags", bundle_path, &format!("refs/heads/main:{temp_ref}")])?;
        let ancestor = git_cmd(home, &["merge-base", "--is-ancestor", &local_head, commit]).status()?;
        if !ancestor.success() {
            let _ = git_stdout(home, &["update-ref", "-d", &temp_ref]);
            return Err(format!(
                "local knowledge home moved to {local_head}, which is not an ancestor of drafted commit {commit}; sync or reconcile before retrying"
            )
            .into());
        }

        let wt_info = local::import_worktree(policy, home)?;
        let wt_path = PathBuf::from(
            wt_info["worktree"]
                .as_str()
                .ok_or("import_worktree missing worktree path")?,
        );
        git_stdout(&wt_path, &["reset", "--hard", commit])?;

        let receipt = local::submit_received(
            policy,
            &checked_publication::Request {
                repo: home.to_path_buf(),
                accepted_ref: "refs/heads/main".into(),
                draft: Some(wt_path),
                commit: Some(commit.to_owned()),
                base: Some(local_head.clone()),
                explicit: BTreeSet::new(),
                pause_before_publish: None,
                pause_after_publish: None,
            },
        )?;
        let _ = git_stdout(home, &["update-ref", "-d", &temp_ref]);
        applied_commit = receipt["accepted"]
            .as_str()
            .unwrap_or(commit)
            .to_owned();
    }

    let artifacts_retained = retain_local_artifacts(home, chat_file, response)?;
    Ok(json!({
        "applied_commit": applied_commit,
        "artifacts_retained": artifacts_retained,
    }))
}

pub fn retain_local_artifacts(home: &Path, chat_file: Option<&Path>, response: &Value) -> Result<usize> {
    let Some(chat) = chat_file else { return Ok(0); };
    if !chat.is_file() {
        return Ok(0);
    }
    let Some(plan) = response["artifact_plan"].as_array() else { return Ok(0); };
    let mut primary: Option<PathBuf> = None;
    let mut count = 0usize;
    for item in plan {
        let Some(owner) = item["owner"].as_str() else { continue; };
        let Some(dest_rel) = item["destination"].as_str() else { continue; };
        if !crate::uuid(owner) || !dest_rel.starts_with("artifacts/") {
            continue;
        }
        let rel = Path::new(dest_rel);
        if rel.is_absolute()
            || rel.components().any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            continue;
        }
        let owner_dir = home.join("nodes").join(owner);
        if !owner_dir.is_dir() {
            continue;
        }
        let dest = owner_dir.join(rel);
        if dest.exists() || dest.symlink_metadata().is_ok() {
            continue;
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Some(ref primary_path) = primary {
            let link_target = relative_path(dest.parent().unwrap_or(&owner_dir), primary_path);
            #[cfg(unix)]
            std::os::unix::fs::symlink(&link_target, &dest)?;
            #[cfg(not(unix))]
            fs::copy(primary_path, &dest)?;
        } else {
            fs::copy(chat, &dest)?;
            primary = Some(dest);
        }
        count += 1;
    }
    Ok(count)
}

fn relative_path(from_dir: &Path, to_file: &Path) -> PathBuf {
    let from_parts: Vec<_> = from_dir.components().collect();
    let to_parts: Vec<_> = to_file.components().collect();
    let common = from_parts
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from_parts.len() {
        out.push("..");
    }
    for part in &to_parts[common..] {
        out.push(part.as_os_str());
    }
    out
}

pub fn render_summary(response: &Value, applied: Option<&Value>, dry_run: bool) -> String {
    let mut lines = Vec::new();
    let status = response["status"].as_str().unwrap_or("unknown");
    let http_status = response["http_status"].as_u64().unwrap_or(200);
    if http_status == 402 {
        lines.push(format!(
            "Hosted Drafter refused (insufficient credits): {}",
            response["detail"].as_str().unwrap_or("Buy credits or wait for renewal.")
        ));
        if let Some(total) = response["balance"]["total"].as_f64() {
            lines.push(format!("Balance: {total:.2} credits. Top up with: sifttext credits --buy-10"));
        }
        return lines.join("\n");
    }
    if status != "completed" {
        lines.push(format!(
            "Hosted Drafter failed ({}): {}",
            response["error"].as_str().unwrap_or(status),
            response["detail"].as_str().unwrap_or("No Drafter credits were consumed.")
        ));
        if let Some(total) = response["balance"]["total"].as_f64() {
            lines.push(format!("Balance: {total:.2} credits"));
        }
        return lines.join("\n");
    }
    if dry_run {
        lines.push("Hosted Drafter dry run: PASS (local tree unchanged).".into());
    } else if let Some(commit) = applied
        .and_then(|a| a["applied_commit"].as_str())
        .or_else(|| response["commit"].as_str())
    {
        lines.push(format!("Hosted Drafter saved: {commit}"));
    } else {
        lines.push("Hosted Drafter completed.".into());
    }
    if let Some(msg) = response["summary"]["commit_message"].as_str() {
        if let Some(first) = msg.lines().next() {
            lines.push(format!("Commit: {first}"));
        }
    }
    if let (Some(new_n), Some(ed_n)) = (
        response["summary"]["new_nodes"].as_u64(),
        response["summary"]["edited_nodes"].as_u64(),
    ) {
        lines.push(format!("Nodes: +{new_n} new, ~{ed_n} edited"));
    }
    if let Some(url) = response["review_url"].as_str() {
        lines.push(format!("Review: {url}"));
    }
    let drafter_credits = response["credits_used"].as_f64().unwrap_or(0.0);
    let check_credits = response["check_credits_used"].as_f64().unwrap_or(0.0);
    let total_balance = response["balance"]["total"].as_f64();
    match total_balance {
        Some(bal) if check_credits > 0.0 => lines.push(format!(
            "Credits: used {drafter_credits:.2} (Drafter) + {check_credits:.2} (check), balance {bal:.2}"
        )),
        Some(bal) => lines.push(format!(
            "Credits: used {drafter_credits:.2}, balance {bal:.2}"
        )),
        None => lines.push(format!("Credits: used {drafter_credits:.2}")),
    }
    lines.join("\n")
}
