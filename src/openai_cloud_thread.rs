//! Fetch a ChatGPT Work cloud thread from OpenAI's Codex cloud backend using
//! local OpenAI credentials on this computer and convert it to the Codex
//! rollout JSONL format the hosted Drafter parses.
//!
//! Credential boundary:
//! - OpenAI tokens stay strictly on this computer in memory and local `0600`
//!   files. They are never logged, printed, committed, or sent to SiftText.
//! - Resolution order:
//!   1. `$SIFTTEXT_OPENAI_AUTH_FILE` (explicit local path, e.g. for tests)
//!   2. `~/.config/sifttext/openai/auth.json` (SiftText-owned local OpenAI login, `0600`)
//!   3. `$CODEX_HOME/auth.json` or `~/.codex/auth.json` (existing ChatGPT/Codex login, read-only)
//! - Existing ChatGPT/Codex login files are read-only and never refreshed here so
//!   SiftText never rotates a refresh token out from under the ChatGPT desktop app.

use crate::{Result, require};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use std::{
    fmt,
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

pub const DEFAULT_ORIGIN: &str = "https://codex-cloud-backend.chatgpt.com";
const CLOUD_ORIGINATORS: &[&str] = &["codex_work_web", "codex_work_mobile"];
/// Cap single HTTP replies to match the 128 MiB trial-chat upload ceiling.
const REPLY_LIMIT: &str = "134217728";
const MAX_TURN_PAGES: usize = 100;
const MAX_ITEM_PAGES: usize = 200;

const NOT_SIGNED_IN: &str = "No local OpenAI/ChatGPT login was found on this computer. Sign in to the ChatGPT desktop app or run `codex login` (or configure ~/.config/sifttext/openai/auth.json), then retry.";
const SIGN_IN_EXPIRED: &str = "The local OpenAI/ChatGPT login on this computer has expired (HTTP 401). Open the ChatGPT desktop app or run `codex login` to refresh it, then retry.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialSource {
    SiftTextOwned(PathBuf),
    CodexFile(PathBuf),
}

pub struct SignIn {
    access_token: String,
    account_id: String,
    #[allow(dead_code)]
    refresh_token: Option<String>,
    pub source: CredentialSource,
}

impl fmt::Debug for SignIn {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignIn")
            .field("access_token", &"<redacted>")
            .field("account_id", &"<redacted>")
            .field("has_refresh_token", &self.refresh_token.is_some())
            .field("source", &self.source)
            .finish()
    }
}

#[derive(Debug)]
pub enum FetchError {
    CredentialsMissing(String),
    CredentialsExpired(String),
    NotFound(String),
    Transient(String),
}

impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CredentialsMissing(msg)
            | Self::CredentialsExpired(msg)
            | Self::NotFound(msg)
            | Self::Transient(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for FetchError {}

/// A fetched cloud thread together with deterministic Drafter-parseable Codex rollout JSONL.
pub struct FetchedThread {
    pub thread_id: String,
    pub title: Option<String>,
    pub originator: Option<String>,
    pub updated_at: Option<i64>,
    pub turn_count: usize,
    pub item_count: usize,
    pub in_progress: bool,
    pub rollout_jsonl: Vec<u8>,
}

pub fn valid_thread_id(id: &str) -> bool {
    (8..=128).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

pub fn origin() -> std::result::Result<String, FetchError> {
    let raw = std::env::var("SIFTTEXT_OPENAI_CLOUD_ORIGIN")
        .unwrap_or_else(|_| DEFAULT_ORIGIN.to_owned());
    let trimmed = raw.trim_end_matches('/').to_owned();
    let loopback = trimmed
        .strip_prefix("http://127.0.0.1:")
        .and_then(|port| port.parse::<u16>().ok())
        .is_some_and(|port| port != 0);
    if trimmed != DEFAULT_ORIGIN && !loopback {
        return Err(FetchError::Transient(
            "OpenAI cloud origin must be official codex-cloud-backend or explicit loopback port"
                .into(),
        ));
    }
    Ok(trimmed)
}

pub fn sifttext_openai_auth_path() -> Result<PathBuf> {
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    Ok(home.join(".config/sifttext/openai/auth.json"))
}

pub fn codex_auth_path() -> Result<PathBuf> {
    if let Some(codex_home) = std::env::var_os("CODEX_HOME") {
        return Ok(PathBuf::from(codex_home).join("auth.json"));
    }
    let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME is not set")?);
    Ok(home.join(".codex/auth.json"))
}

/// Persist a SiftText-owned local OpenAI login in `~/.config/sifttext/openai/auth.json` (`0600`).
pub fn save_sifttext_login(auth: &Value) -> Result<PathBuf> {
    let home = fs::canonicalize(std::env::var_os("HOME").ok_or("HOME is not set")?)?;
    let mut dir = home;
    for component in [".config", "sifttext", "openai"] {
        dir.push(component);
        if !dir.try_exists()? {
            fs::DirBuilder::new().mode(0o700).create(&dir)?;
        }
        let meta = fs::symlink_metadata(&dir)?;
        require(
            meta.is_dir()
                && meta.uid() == unsafe { libc::geteuid() }
                && meta.mode() & 0o022 == 0,
            "unsafe SiftText OpenAI auth directory",
        )?;
    }
    let meta = fs::symlink_metadata(&dir)?;
    require(
        meta.mode() & 0o777 == 0o700,
        "SiftText OpenAI auth directory must have mode 0700",
    )?;
    let path = dir.join("auth.json");
    let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(0o600))?;
    serde_json::to_writer(&mut temp, auth)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    temp.persist(&path)
        .map_err(|_| "could not save SiftText OpenAI auth file")?;
    File::open(&dir)?.sync_all()?;
    Ok(path)
}

fn read_secure_json(path: &Path, require_0600: bool) -> std::result::Result<Value, FetchError> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| FetchError::CredentialsMissing(NOT_SIGNED_IN.into()))?;
    let meta = file
        .metadata()
        .map_err(|_| FetchError::CredentialsMissing(NOT_SIGNED_IN.into()))?;
    if !meta.is_file() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(FetchError::CredentialsMissing(
            "Local OpenAI auth file must be a regular file owned by the current user.".into(),
        ));
    }
    if require_0600 && (meta.mode() & 0o077 != 0) {
        return Err(FetchError::CredentialsMissing(
            "SiftText OpenAI auth file must not be accessible to group or other users (mode 0600)."
                .into(),
        ));
    }
    let mut bytes = Vec::new();
    (&mut file)
        .take(262_145)
        .read_to_end(&mut bytes)
        .map_err(|_| FetchError::CredentialsMissing(NOT_SIGNED_IN.into()))?;
    if bytes.len() > 262_144 {
        return Err(FetchError::CredentialsMissing(
            "Local OpenAI auth file is unexpectedly large.".into(),
        ));
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| FetchError::CredentialsMissing("Local OpenAI auth file is not valid JSON.".into()))
}

fn jwt_payload(token: &str) -> Option<Value> {
    let segment = token.split('.').nth(1)?;
    let decoded = URL_SAFE_NO_PAD.decode(segment).ok()?;
    serde_json::from_slice(&decoded).ok()
}

fn parse_auth_json(value: &Value, source: CredentialSource) -> std::result::Result<SignIn, FetchError> {
    let tokens = value.get("tokens").filter(|v| v.is_object()).unwrap_or(value);
    let access_token = tokens["access_token"]
        .as_str()
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
        .ok_or_else(|| {
            FetchError::CredentialsMissing(
                "Local OpenAI auth file holds no ChatGPT access token. Sign in with ChatGPT (not an API key)."
                    .into(),
            )
        })?
        .to_owned();
    let refresh_token = tokens["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let claims = jwt_payload(&access_token);
    if let Some(exp) = claims.as_ref().and_then(|c| c["exp"].as_u64()) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if exp <= now {
            return Err(FetchError::CredentialsExpired(SIGN_IN_EXPIRED.into()));
        }
    }

    let account_id = tokens["account_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            claims
                .as_ref()
                .and_then(|c| c["https://api.openai.com/auth"]["chatgpt_account_id"].as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| {
            tokens["id_token"]
                .as_str()
                .and_then(jwt_payload)
                .and_then(|c| {
                    c["https://api.openai.com/auth"]["chatgpt_account_id"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
        })
        .ok_or_else(|| {
            FetchError::CredentialsMissing(
                "Local OpenAI auth file holds no ChatGPT account_id. Sign in with ChatGPT (not an API key)."
                    .into(),
            )
        })?;

    if account_id.chars().any(char::is_control) {
        return Err(FetchError::CredentialsMissing(
            "Local OpenAI auth file contains an invalid account_id.".into(),
        ));
    }

    Ok(SignIn {
        access_token,
        account_id,
        refresh_token,
        source,
    })
}

/// Load local OpenAI credentials strictly from disk (SiftText-owned login first,
/// then existing ChatGPT/Codex auth.json). Never modifies the Codex file.
pub fn load_sign_in() -> std::result::Result<SignIn, FetchError> {
    if let Some(explicit) = std::env::var_os("SIFTTEXT_OPENAI_AUTH_FILE") {
        let path = PathBuf::from(explicit);
        let value = read_secure_json(&path, false)?;
        return parse_auth_json(&value, CredentialSource::SiftTextOwned(path));
    }

    if let Ok(sifttext_path) = sifttext_openai_auth_path()
        && sifttext_path.exists()
    {
        let value = read_secure_json(&sifttext_path, true)?;
        return parse_auth_json(&value, CredentialSource::SiftTextOwned(sifttext_path));
    }

    let codex_path =
        codex_auth_path().map_err(|_| FetchError::CredentialsMissing(NOT_SIGNED_IN.into()))?;
    if !codex_path.exists() {
        return Err(FetchError::CredentialsMissing(NOT_SIGNED_IN.into()));
    }
    let value = read_secure_json(&codex_path, false)?;
    parse_auth_json(&value, CredentialSource::CodexFile(codex_path))
}

fn quoted(value: &str) -> std::result::Result<String, FetchError> {
    if value.chars().any(char::is_control) {
        return Err(FetchError::Transient(
            "invalid control character in OpenAI cloud request".into(),
        ));
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

fn get(sign_in: &SignIn, path_and_query: &str) -> std::result::Result<Value, FetchError> {
    let base = origin()?;
    let url = format!("{base}{path_and_query}");
    let proto = if base.starts_with("http://127.0.0.1:") {
        "=http"
    } else {
        "=https"
    };
    let config = format!(
        "url = {}\nheader = {}\nheader = {}\nheader = \"X-OpenAI-Product-Sku: codex\"\nheader = \"Accept: application/json\"\nuser-agent = \"curl/8.7.1\"\n",
        quoted(&url)?,
        quoted(&format!("Authorization: Bearer {}", sign_in.access_token))?,
        quoted(&format!("ChatGPT-Account-Id: {}", sign_in.account_id))?,
    );
    let mut child = Command::new("curl")
        .args([
            "-q",
            "--silent",
            "--show-error",
            "--connect-timeout",
            "10",
            "--max-time",
            "90",
            "--max-filesize",
            REPLY_LIMIT,
            "--proto",
            proto,
            "--write-out",
            "\n%{http_code}",
            "--config",
            "-",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| {
            FetchError::Transient(
                "fetching OpenAI cloud threads requires curl (an installer prerequisite)".into(),
            )
        })?;
    let sent = child
        .stdin
        .take()
        .ok_or_else(|| FetchError::Transient("missing curl stdin".into()))?
        .write_all(config.as_bytes());
    let output = child
        .wait_with_output()
        .map_err(|e| FetchError::Transient(format!("curl execution failed: {e}")))?;
    sent.map_err(|e| FetchError::Transient(format!("failed sending request config: {e}")))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr
            .lines()
            .rev()
            .find_map(|line| line.strip_prefix("curl: ("))
            .map_or_else(
                || format!("curl {}", output.status),
                |line| format!("curl ({line}"),
            );
        return Err(FetchError::Transient(format!(
            "OpenAI cloud backend could not be reached ({detail})"
        )));
    }
    let mut reply = output.stdout;
    let end = reply
        .iter()
        .rposition(|&byte| byte == b'\n')
        .ok_or_else(|| FetchError::Transient("missing HTTP status from OpenAI cloud backend".into()))?;
    let status: u16 = std::str::from_utf8(&reply[end + 1..])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| FetchError::Transient("invalid HTTP status from OpenAI cloud backend".into()))?;
    reply.truncate(end);
    match status {
        200 => serde_json::from_slice(&reply).map_err(|_| {
            FetchError::Transient("OpenAI cloud backend returned non-JSON response".into())
        }),
        401 | 403 => Err(FetchError::CredentialsExpired(SIGN_IN_EXPIRED.into())),
        404 => Err(FetchError::NotFound(
            "Cloud thread was not found under the local ChatGPT account.".into(),
        )),
        _ => Err(FetchError::Transient(format!(
            "OpenAI cloud backend answered HTTP {status}"
        ))),
    }
}

fn paged(
    sign_in: &SignIn,
    base_path: &str,
    params: &[(&str, &str)],
    max_pages: usize,
) -> std::result::Result<Vec<Value>, FetchError> {
    let mut rows = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..max_pages {
        let mut qs = String::new();
        for (k, v) in params {
            if !qs.is_empty() {
                qs.push('&');
            }
            qs.push_str(&percent_encode(k));
            qs.push('=');
            qs.push_str(&percent_encode(v));
        }
        if let Some(c) = &cursor {
            if !qs.is_empty() {
                qs.push('&');
            }
            qs.push_str("cursor=");
            qs.push_str(&percent_encode(c));
        }
        let full_path = if qs.is_empty() {
            base_path.to_owned()
        } else {
            format!("{base_path}?{qs}")
        };
        let page = get(sign_in, &full_path)?;
        if let Some(data) = page.get("data").and_then(Value::as_array) {
            rows.extend(data.iter().cloned());
        }
        let next = page
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if next.is_none() || next == cursor {
            break;
        }
        cursor = next;
    }
    Ok(rows)
}

pub fn list_threads(include_all: bool) -> std::result::Result<Vec<Value>, FetchError> {
    let sign_in = load_sign_in()?;
    let originators_json = serde_json::to_string(CLOUD_ORIGINATORS).unwrap_or_default();
    let mut params: Vec<(&str, &str)> = vec![("limit", "100"), ("sortKey", "updated_at")];
    if !include_all {
        params.push(("originators", &originators_json));
    }
    paged(&sign_in, "/v1/threads", &params, 20)
}

pub fn is_turn_in_progress(status: Option<&str>) -> bool {
    let Some(s) = status else {
        return false;
    };
    matches!(
        s.to_ascii_lowercase().as_str(),
        "inprogress" | "in_progress" | "running" | "queued" | "pending"
    )
}

/// Convert Unix epoch seconds to `(year, month, day, hour, minute, second)` in UTC.
/// Uses Howard Hinnant's civil-from-days algorithm so formatting requires no extra crates.
fn unix_to_utc(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u32;
    let hour = secs_of_day / 3600;
    let minute = (secs_of_day % 3600) / 60;
    let second = secs_of_day % 60;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32, hour, minute, second)
}

pub fn iso_from_secs(secs: i64) -> String {
    let (y, mo, d, h, mi, s) = unix_to_utc(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

pub fn iso_from_ms(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let rem_ms = ms.rem_euclid(1000);
    let (y, mo, d, h, mi, s) = unix_to_utc(secs);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}.{rem_ms:03}Z")
}

fn entry_timestamp(entry: &Value, item: &Value, completed: bool, fallback: &str) -> String {
    let key = if completed {
        "completedAtMs"
    } else {
        "startedAtMs"
    };
    let alt = if completed {
        "startedAtMs"
    } else {
        "completedAtMs"
    };
    for candidate in [
        item.get(key).and_then(Value::as_i64),
        entry.get(key).and_then(Value::as_i64),
        item.get(alt).and_then(Value::as_i64),
        entry.get(alt).and_then(Value::as_i64),
    ] {
        if let Some(ms) = candidate {
            return iso_from_ms(ms);
        }
    }
    fallback.to_owned()
}

fn format_mcp_output(item: &Value) -> String {
    if let Some(err) = item.get("error").filter(|v| !v.is_null()) {
        return match err {
            Value::String(s) => format!("ERROR: {s}"),
            other => format!("ERROR: {}", serde_json::to_string(other).unwrap_or_default()),
        };
    }
    let Some(res) = item.get("result").filter(|v| !v.is_null()) else {
        return String::new();
    };
    if let Some(s) = res.as_str() {
        return s.to_owned();
    }
    if let Some(blocks) = res.get("content").and_then(Value::as_array) {
        let mut parts = Vec::new();
        for b in blocks {
            if let Some(t) = b.get("text").and_then(Value::as_str) {
                parts.push(t.to_owned());
            } else {
                parts.push(serde_json::to_string(b).unwrap_or_default());
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if let Some(sc) = res.get("structuredContent").filter(|v| !v.is_null()) {
        return serde_json::to_string(sc).unwrap_or_default();
    }
    serde_json::to_string(res).unwrap_or_default()
}

fn normalize_user_content(content: &Value) -> Value {
    match content {
        Value::String(s) => json!([{"type": "input_text", "text": s}]),
        Value::Array(blocks) => {
            let mut out = Vec::with_capacity(blocks.len());
            for b in blocks {
                if let Some(obj) = b.as_object() {
                    let btype = obj.get("type").and_then(Value::as_str).unwrap_or("text");
                    match btype {
                        "text" | "input_text" | "output_text" => {
                            if let Some(text) = obj.get("text").and_then(Value::as_str) {
                                out.push(json!({"type": "input_text", "text": text}));
                            }
                        }
                        "image" | "input_image" => {
                            out.push(b.clone());
                        }
                        _ => {
                            out.push(b.clone());
                        }
                    }
                } else if let Some(s) = b.as_str() {
                    out.push(json!({"type": "input_text", "text": s}));
                }
            }
            Value::Array(out)
        }
        other => json!([{"type": "input_text", "text": serde_json::to_string(other).unwrap_or_default()}]),
    }
}

/// Deterministically convert an OpenAI cloud thread + turns + items into the
/// Codex rollout JSONL format (`session_meta` + `response_item` lines) that
/// `drafter.py` detects as `fmt == "codex"`.
pub fn to_codex_rollout_jsonl(
    thread: &Value,
    turns: &[Value],
    items: &[Value],
) -> Result<Vec<u8>> {
    let created_ts = thread
        .get("createdAt")
        .and_then(Value::as_i64)
        .map(iso_from_secs)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_owned());
    let updated_ts = thread
        .get("updatedAt")
        .and_then(Value::as_i64)
        .map(iso_from_secs);

    let mut out = Vec::new();
    let write_line = |buf: &mut Vec<u8>, row: &Value| -> Result<()> {
        serde_json::to_writer(&mut *buf, row)?;
        buf.push(b'\n');
        Ok(())
    };

    let session_meta = json!({
        "timestamp": created_ts,
        "type": "session_meta",
        "payload": {
            "id": thread["id"],
            "timestamp": created_ts,
            "updated_at": updated_ts,
            "cwd": thread["cwd"].as_str().unwrap_or(""),
            "originator": thread["originator"].as_str().unwrap_or("chatgpt_cloud_work"),
            "cli_version": thread["cliVersion"].as_str().unwrap_or(""),
            "source": "chatgpt_cloud_work",
            "model": thread["model"],
            "model_provider": thread["modelProvider"],
            "name": thread["name"],
            "turn_count": turns.len(),
            "item_count": items.len(),
        }
    });
    write_line(&mut out, &session_meta)?;

    for entry in items {
        let item = entry.get("item").filter(|v| v.is_object()).unwrap_or(entry);
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
        let item_id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let started_ts = entry_timestamp(entry, item, false, &created_ts);
        let completed_ts = entry_timestamp(entry, item, true, &started_ts);

        match item_type {
            "userMessage" => {
                let content = normalize_user_content(&item["content"]);
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": started_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": "user",
                            "id": item_id,
                            "content": content,
                        }
                    }),
                )?;
            }
            "agentMessage" => {
                let content = if let Some(text) = item.get("text").and_then(Value::as_str) {
                    json!([{"type": "output_text", "text": text}])
                } else if let Some(blocks) = item.get("content").and_then(Value::as_array) {
                    Value::Array(blocks.clone())
                } else {
                    json!([])
                };
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": completed_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": "assistant",
                            "id": item_id,
                            "phase": item.get("phase").cloned().unwrap_or(Value::Null),
                            "content": content,
                        }
                    }),
                )?;
            }
            "reasoning" => {
                let mut summary_blocks = Vec::new();
                if let Some(arr) = item.get("summary").and_then(Value::as_array) {
                    for s in arr {
                        if let Some(text) = s.as_str() {
                            if !text.is_empty() {
                                summary_blocks.push(json!({"type": "summary_text", "text": text}));
                            }
                        } else if s.get("text").and_then(Value::as_str).is_some() {
                            summary_blocks.push(s.clone());
                        }
                    }
                }
                if !summary_blocks.is_empty() {
                    write_line(
                        &mut out,
                        &json!({
                            "timestamp": started_ts,
                            "type": "response_item",
                            "payload": {
                                "type": "reasoning",
                                "id": item_id,
                                "summary": summary_blocks,
                            }
                        }),
                    )?;
                }
            }
            "commandExecution" => {
                let call_id = if item_id.is_empty() { "exec" } else { item_id };
                let args = json!({
                    "command": item["command"].as_str().unwrap_or(""),
                    "cwd": item["cwd"].as_str().unwrap_or(""),
                });
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": started_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "call_id": call_id,
                            "name": "shell_command",
                            "arguments": serde_json::to_string(&args)?,
                        }
                    }),
                )?;
                let raw_out = item
                    .get("aggregatedOutput")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let exit_code = item.get("exitCode").and_then(Value::as_i64);
                let output_text = match exit_code {
                    Some(code) if code != 0 => {
                        if raw_out.is_empty() {
                            format!("[exit_code={code}]")
                        } else {
                            format!("[exit_code={code}]\n{raw_out}")
                        }
                    }
                    _ => raw_out.to_owned(),
                };
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": completed_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call_output",
                            "call_id": call_id,
                            "name": "shell_command",
                            "output": output_text,
                        }
                    }),
                )?;
            }
            "mcpToolCall" => {
                let call_id = if item_id.is_empty() { "mcp" } else { item_id };
                let tool = item.get("tool").and_then(Value::as_str).unwrap_or("mcp_tool");
                let args_str = match item.get("arguments") {
                    Some(Value::String(s)) => s.clone(),
                    Some(v) => serde_json::to_string(v)?,
                    None => "{}".to_owned(),
                };
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": started_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "call_id": call_id,
                            "name": tool,
                            "arguments": args_str,
                        }
                    }),
                )?;
                let output_text = format_mcp_output(item);
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": completed_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call_output",
                            "call_id": call_id,
                            "name": tool,
                            "output": output_text,
                        }
                    }),
                )?;
            }
            "fileChange" => {
                let call_id = if item_id.is_empty() { "file_change" } else { item_id };
                let changes = item
                    .get("changes")
                    .or_else(|| item.get("files"))
                    .unwrap_or(item);
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": started_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "call_id": call_id,
                            "name": "file_change",
                            "arguments": serde_json::to_string(changes)?,
                        }
                    }),
                )?;
                if let Some(status) = item.get("status").and_then(Value::as_str) {
                    write_line(
                        &mut out,
                        &json!({
                            "timestamp": completed_ts,
                            "type": "response_item",
                            "payload": {
                                "type": "function_call_output",
                                "call_id": call_id,
                                "name": "file_change",
                                "output": status,
                            }
                        }),
                    )?;
                }
            }
            "webSearch" => {
                let action = item.get("action").cloned().unwrap_or_else(|| item.clone());
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": started_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "web_search_call",
                            "id": item_id,
                            "action": action,
                        }
                    }),
                )?;
            }
            "imageView" => {
                let call_id = if item_id.is_empty() { "image_view" } else { item_id };
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": started_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "call_id": call_id,
                            "name": "view_image",
                            "arguments": serde_json::to_string(item)?,
                        }
                    }),
                )?;
            }
            "functionCall" => {
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": started_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "call_id": item.get("callId").or_else(|| item.get("call_id")).and_then(Value::as_str).unwrap_or(item_id),
                            "name": item["name"].as_str().unwrap_or("function_call"),
                            "arguments": item["arguments"].as_str().map(str::to_owned).unwrap_or_else(|| serde_json::to_string(&item["arguments"]).unwrap_or_default()),
                        }
                    }),
                )?;
            }
            "functionCallOutput" => {
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": completed_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call_output",
                            "call_id": item.get("callId").or_else(|| item.get("call_id")).and_then(Value::as_str).unwrap_or(item_id),
                            "name": item.get("name").and_then(Value::as_str).unwrap_or(""),
                            "output": item.get("output").cloned().unwrap_or(Value::String(String::new())),
                        }
                    }),
                )?;
            }
            other => {
                let name = if other.is_empty() { "cloud_item" } else { other };
                write_line(
                    &mut out,
                    &json!({
                        "timestamp": started_ts,
                        "type": "response_item",
                        "payload": {
                            "type": "function_call",
                            "call_id": item_id,
                            "name": name,
                            "arguments": serde_json::to_string(item)?,
                        }
                    }),
                )?;
            }
        }
    }

    Ok(out)
}

pub fn fetch_thread_with(
    sign_in: &SignIn,
    thread_id: &str,
) -> std::result::Result<FetchedThread, FetchError> {
    if !valid_thread_id(thread_id) {
        return Err(FetchError::NotFound("Invalid cloud thread ID.".into()));
    }
    let meta = get(sign_in, &format!("/v1/threads/{thread_id}"))?;
    let mut thread = meta
        .get("thread")
        .filter(|v| v.is_object())
        .cloned()
        .unwrap_or(meta);
    if let Some(obj) = thread.as_object_mut() {
        obj.remove("turns");
    }

    let turns = paged(
        sign_in,
        &format!("/v2/threads/{thread_id}/turns"),
        &[("limit", "100"), ("sortDirection", "asc")],
        MAX_TURN_PAGES,
    )?;
    let items = paged(
        sign_in,
        &format!("/v2/threads/{thread_id}/items"),
        &[("limit", "200")],
        MAX_ITEM_PAGES,
    )?;

    let in_progress = is_turn_in_progress(thread.get("status").and_then(Value::as_str))
        || turns
            .iter()
            .any(|t| is_turn_in_progress(t.get("status").and_then(Value::as_str)));

    let rollout_jsonl = to_codex_rollout_jsonl(&thread, &turns, &items)
        .map_err(|e| FetchError::Transient(format!("failed converting thread to rollout JSONL: {e}")))?;

    let title = thread
        .get("name")
        .or_else(|| thread.get("preview"))
        .and_then(Value::as_str)
        .map(|s| s.chars().take(120).collect::<String>());
    let originator = thread
        .get("originator")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let updated_at = thread.get("updatedAt").and_then(Value::as_i64);

    Ok(FetchedThread {
        thread_id: thread_id.to_owned(),
        title,
        originator,
        updated_at,
        turn_count: turns.len(),
        item_count: items.len(),
        in_progress,
        rollout_jsonl,
    })
}

pub fn fetch_thread(thread_id: &str) -> std::result::Result<FetchedThread, FetchError> {
    let sign_in = load_sign_in()?;
    fetch_thread_with(&sign_in, thread_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thread_id_validation() {
        assert!(valid_thread_id("6afbbf82-c470-8191-827f-fa39d37e800a"));
        assert!(valid_thread_id("thread_12345678"));
        assert!(!valid_thread_id("short"));
        assert!(!valid_thread_id("../etc/passwd"));
        assert!(!valid_thread_id("has space 123456"));
    }

    #[test]
    fn iso_formatting_matches_utc() {
        assert_eq!(iso_from_secs(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_from_secs(1794883459), "2026-11-17T02:44:19Z");
        assert_eq!(iso_from_ms(1794883460692), "2026-11-17T02:44:20.692Z");
    }

    #[test]
    fn in_progress_detection() {
        assert!(is_turn_in_progress(Some("inProgress")));
        assert!(is_turn_in_progress(Some("in_progress")));
        assert!(!is_turn_in_progress(Some("completed")));
        assert!(!is_turn_in_progress(Some("failed")));
        assert!(!is_turn_in_progress(None));
    }

    #[test]
    fn deterministic_codex_rollout_conversion() {
        let thread = json!({
            "id": "6afbbf82-c470-8191-827f-fa39d37e800a",
            "name": "Pickup test",
            "originator": "codex_work_web",
            "cwd": "/workspace/scratch/abc",
            "model": "gpt-6-astra",
            "modelProvider": "openai",
            "cliVersion": "0.167.0",
            "createdAt": 1794883459,
            "updatedAt": 1794883557,
        });
        let turns = vec![json!({"id": "t1", "status": "completed"})];
        let items = vec![
            json!({
                "turnId": "t1",
                "startedAtMs": 1794883460692_i64,
                "completedAtMs": 1794883460692_i64,
                "item": {
                    "type": "userMessage",
                    "id": "u1",
                    "content": [{"type": "text", "text": "Hello from cloud Work"}]
                }
            }),
            json!({
                "turnId": "t1",
                "startedAtMs": 1794883461000_i64,
                "completedAtMs": 1794883462000_i64,
                "item": {
                    "type": "reasoning",
                    "id": "rs_1",
                    "summary": ["**Checking pickup queue**"]
                }
            }),
            json!({
                "turnId": "t1",
                "startedAtMs": 1794883463000_i64,
                "completedAtMs": 1794883463500_i64,
                "item": {
                    "type": "commandExecution",
                    "id": "exec-1",
                    "command": "echo hi",
                    "cwd": "/workspace",
                    "aggregatedOutput": "hi\n",
                    "exitCode": 0
                }
            }),
            json!({
                "turnId": "t1",
                "startedAtMs": 1794883464000_i64,
                "completedAtMs": 1794883465000_i64,
                "item": {
                    "type": "mcpToolCall",
                    "id": "mcp-1",
                    "tool": "sifttext.save_cloud_chat",
                    "arguments": {"thread_id": "6afbbf82-c470-8191-827f-fa39d37e800a"},
                    "result": {"content": [{"type": "text", "text": "{\"status\":\"queued\"}"}]}
                }
            }),
            json!({
                "turnId": "t1",
                "startedAtMs": 1794883466000_i64,
                "completedAtMs": 1794883466500_i64,
                "item": {
                    "type": "agentMessage",
                    "id": "msg_1",
                    "text": "Queued your chat for pickup.",
                    "phase": "final"
                }
            }),
        ];

        let bytes_a = to_codex_rollout_jsonl(&thread, &turns, &items).unwrap();
        let bytes_b = to_codex_rollout_jsonl(&thread, &turns, &items).unwrap();
        assert_eq!(bytes_a, bytes_b, "rollout JSONL conversion must be byte-deterministic");

        let rows: Vec<Value> = std::str::from_utf8(&bytes_a)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows[0]["type"], "session_meta");
        assert_eq!(rows[0]["payload"]["id"], "6afbbf82-c470-8191-827f-fa39d37e800a");
        assert_eq!(rows[1]["payload"]["type"], "message");
        assert_eq!(rows[1]["payload"]["role"], "user");
        assert_eq!(rows[2]["payload"]["type"], "reasoning");
        assert_eq!(rows[2]["payload"]["summary"][0]["text"], "**Checking pickup queue**");
        assert_eq!(rows[3]["payload"]["type"], "function_call");
        assert_eq!(rows[3]["payload"]["name"], "shell_command");
        assert_eq!(rows[4]["payload"]["type"], "function_call_output");
        assert_eq!(rows[4]["payload"]["output"], "hi\n");
        assert_eq!(rows[5]["payload"]["type"], "function_call");
        assert_eq!(rows[5]["payload"]["name"], "sifttext.save_cloud_chat");
        assert_eq!(rows[6]["payload"]["type"], "function_call_output");
        assert_eq!(rows[6]["payload"]["output"], "{\"status\":\"queued\"}");
        assert_eq!(rows[7]["payload"]["type"], "message");
        assert_eq!(rows[7]["payload"]["role"], "assistant");
        assert_eq!(rows[7]["payload"]["content"][0]["text"], "Queued your chat for pickup.");
    }

    #[test]
    fn jwt_account_id_fallback_and_debug_redaction() {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(
            r#"{"exp":4102444800,"https://api.openai.com/auth":{"chatgpt_account_id":"acct_12345"}}"#,
        );
        let fake_jwt = format!("{header}.{payload}.sig");
        let auth = json!({"access_token": fake_jwt, "refresh_token": "rt_secret"});
        let sign_in = parse_auth_json(
            &auth,
            CredentialSource::SiftTextOwned(PathBuf::from("/tmp/fake")),
        )
        .unwrap();
        assert_eq!(sign_in.account_id, "acct_12345");
        let debug = format!("{sign_in:?}");
        assert!(!debug.contains(&fake_jwt));
        assert!(!debug.contains("rt_secret"));
        assert!(!debug.contains("acct_12345"));
    }
}
