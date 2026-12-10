//! Mac-side cloud ChatGPT Work pickup worker invoked during `sifttext sync tick`.
//!
//! Polls queued cloud thread IDs from SiftText's `/sync/v1/cloud-threads` queue,
//! fetches each native thread from OpenAI using local credentials on this Mac,
//! re-checks on subsequent 15-second ticks while any turn is `inProgress`,
//! converts finished threads to deterministic Codex rollout JSONL, upserts the
//! local `0600` thread file, uploads changed transcripts via SiftText's CLI
//! upload path (`/api/checks/trial-chats`), and hands off to the server to
//! trigger the hosted Drafter.
//!
//! OpenAI credentials stay strictly in memory / local files on this Mac.
//! Pickup failures are recorded as non-secret diagnostics and never block
//! ordinary Git knowledge sync.

use super::{Exchange, State, Store, atomic};
use serde_json::{Value, json};
use sifttext_file_graph::{
    Result, account, hosted_checks,
    openai_cloud_thread::{self, FetchError},
};
use std::{
    fs,
    os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
    path::PathBuf,
};

const MAX_THREADS_PER_TICK: usize = 5;

fn threads_dir(store: &Store) -> Result<PathBuf> {
    let dir = store.root.join("cloud-threads");
    if !dir.try_exists()? {
        fs::DirBuilder::new().mode(0o700).create(&dir)?;
    }
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir()
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.mode() & 0o777 != 0o700
    {
        return Err("unsafe cloud-threads cache directory (requires owned 0700 directory)".into());
    }
    Ok(dir)
}

fn upsert_local_rollout(store: &Store, thread_id: &str, bytes: &[u8]) -> Result<PathBuf> {
    let dir = threads_dir(store)?;
    let dest = dir.join(format!("{thread_id}.jsonl"));
    atomic(&dest, bytes)?;
    fs::set_permissions(&dest, fs::Permissions::from_mode(0o600))?;
    Ok(dest)
}

fn report_thread(exchange: &mut Exchange, thread_id: &str, body: &Value) {
    let path = format!("/sync/v1/cloud-threads/{thread_id}/report");
    let _ = exchange.request_optional_with_headers(&path, Some(body), &[]);
}

/// Poll and process queued cloud ChatGPT Work threads for this synced home.
/// Returns `Ok(true)` if a hosted Drafter job already completed and synced a new
/// commit during this tick so the caller can immediately pull it.
pub(super) fn tick(store: &Store, state: &mut State, exchange: &mut Exchange) -> Result<bool> {
    let mut checks_access = account::SyncAccess::checks_for_sync(&exchange.auth).ok();
    let account_auth = checks_access
        .as_ref()
        .and_then(|c| c.token().ok())
        .map(|tok| format!("Bearer {tok}"));
    let poll_headers: Vec<(&str, &str)> = account_auth
        .as_deref()
        .map(|val| vec![("X-SiftText-Account-Authorization", val)])
        .unwrap_or_default();

    let Some(polled) = exchange.request_optional_with_headers(
        "/sync/v1/cloud-threads",
        None,
        &poll_headers,
    )?
    else {
        // Older sync server without cloud pickup route: silent no-op.
        return Ok(false);
    };

    let pending = polled["pending"].as_array().cloned().unwrap_or_default();
    let drafting_count = polled["drafting"].as_array().map_or(0, Vec::len);

    if pending.is_empty() {
        state.cloud_pickup = Some(json!({
            "status": if drafting_count > 0 { "drafting" } else { "idle" },
            "pending": 0,
            "drafting": drafting_count,
        }));
        store.save(state)?;
        return Ok(false);
    }

    let sign_in = match openai_cloud_thread::load_sign_in() {
        Ok(sign_in) => sign_in,
        Err(err) => {
            let msg = err.to_string();
            for item in pending.iter().take(MAX_THREADS_PER_TICK) {
                let Some(tid) = item["thread_id"].as_str() else {
                    continue;
                };
                if !openai_cloud_thread::valid_thread_id(tid) {
                    continue;
                }
                if item["status"].as_str() != Some("credentials_unavailable") {
                    report_thread(
                        exchange,
                        tid,
                        &json!({
                            "status": "credentials_unavailable",
                            "in_progress": false,
                            "error": msg,
                        }),
                    );
                }
            }
            state.cloud_pickup = Some(json!({
                "status": "credentials_unavailable",
                "pending": pending.len(),
                "drafting": drafting_count,
                "error": msg,
            }));
            store.save(state)?;
            return Ok(false);
        }
    };

    let mut processed = 0usize;
    let mut waiting = 0usize;
    let mut skipped = 0usize;
    let mut started = 0usize;
    let mut needs_resync = false;
    let mut last_error: Option<String> = None;

    for item in pending.iter().take(MAX_THREADS_PER_TICK) {
        let Some(thread_id) = item["thread_id"].as_str() else {
            continue;
        };
        if !openai_cloud_thread::valid_thread_id(thread_id) {
            continue;
        }
        processed += 1;

        let fetched = match openai_cloud_thread::fetch_thread_with(&sign_in, thread_id) {
            Ok(fetched) => fetched,
            Err(FetchError::CredentialsExpired(msg)) => {
                report_thread(
                    exchange,
                    thread_id,
                    &json!({
                        "status": "credentials_unavailable",
                        "in_progress": false,
                        "error": msg,
                    }),
                );
                last_error = Some(msg);
                break;
            }
            Err(FetchError::NotFound(msg)) | Err(FetchError::Transient(msg)) | Err(FetchError::CredentialsMissing(msg)) => {
                report_thread(
                    exchange,
                    thread_id,
                    &json!({
                        "status": "fetch_error",
                        "in_progress": false,
                        "error": msg,
                    }),
                );
                last_error = Some(msg);
                continue;
            }
        };

        if fetched.in_progress {
            waiting += 1;
            report_thread(
                exchange,
                thread_id,
                &json!({
                    "status": "waiting_turn_complete",
                    "in_progress": true,
                    "turn_count": fetched.turn_count,
                    "item_count": fetched.item_count,
                    "title": fetched.title,
                }),
            );
            continue;
        }

        let sha = sifttext_file_graph::sha256(&fetched.rollout_jsonl);
        if let Err(err) = upsert_local_rollout(store, thread_id, &fetched.rollout_jsonl) {
            last_error = Some(format!("local cloud-thread cache failed: {err}"));
            continue;
        }

        let Some(checks) = checks_access.as_mut() else {
            let msg = "SiftText account login required for cloud chat upload. Run `sifttext login`.";
            report_thread(
                exchange,
                thread_id,
                &json!({
                    "status": "fetch_error",
                    "in_progress": false,
                    "error": msg,
                }),
            );
            last_error = Some(msg.to_owned());
            continue;
        };

        let server_last_sha = item["last_uploaded_sha256"].as_str();
        if server_last_sha != Some(sha.as_str()) {
            if let Err(err) = hosted_checks::upload_trial_chat_with(checks, &fetched.rollout_jsonl) {
                let msg = format!("chat upload failed: {err}");
                report_thread(
                    exchange,
                    thread_id,
                    &json!({
                        "status": "fetch_error",
                        "in_progress": false,
                        "error": msg,
                    }),
                );
                last_error = Some(msg);
                continue;
            }
        }

        let fresh_account_auth = match checks.token() {
            Ok(tok) => format!("Bearer {tok}"),
            Err(err) => {
                last_error = Some(format!("missing SiftText account token: {err}"));
                continue;
            }
        };
        let upload_body = json!({
            "chat_sha256": sha,
            "bytes": fetched.rollout_jsonl.len(),
            "turn_count": fetched.turn_count,
            "item_count": fetched.item_count,
            "title": fetched.title,
            "thread_updated_at": fetched.updated_at,
            "in_progress": false,
        });
        let upload_path = format!("/sync/v1/cloud-threads/{thread_id}/uploaded");
        match exchange.request_optional_with_headers(
            &upload_path,
            Some(&upload_body),
            &[("X-SiftText-Account-Authorization", &fresh_account_auth)],
        ) {
            Ok(Some(resp)) => match resp["status"].as_str() {
                Some("unchanged_skipped") => skipped += 1,
                Some("drafting") => started += 1,
                Some("completed") => {
                    started += 1;
                    if resp["synced"] == true {
                        needs_resync = true;
                    }
                }
                Some("waiting_turn_complete") => waiting += 1,
                Some("drafter_busy_deferred") => {}
                _ => {
                    if let Some(err) = resp["error"].as_str() {
                        last_error = Some(err.to_owned());
                    }
                }
            },
            Ok(None) => {}
            Err(err) => {
                last_error = Some(format!("cloud pickup handoff failed: {err}"));
            }
        }
    }

    state.cloud_pickup = Some(json!({
        "status": if last_error.is_some() { "warning" } else if waiting > 0 { "waiting_turn_complete" } else if started > 0 || drafting_count > 0 { "drafting" } else { "idle" },
        "pending": pending.len(),
        "drafting": drafting_count,
        "processed": processed,
        "waiting": waiting,
        "skipped": skipped,
        "started": started,
        "error": last_error,
    }));
    store.save(state)?;
    Ok(needs_resync)
}
