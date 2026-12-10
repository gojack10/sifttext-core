use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use sifttext_file_graph::openai_cloud_thread::{
    self, CredentialSource, FetchError, is_turn_in_progress, iso_from_ms, iso_from_secs,
    to_codex_rollout_jsonl, valid_thread_id,
};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    sync::{Arc, Mutex},
    thread,
};

#[test]
fn thread_id_and_timestamps_and_in_progress() {
    assert!(valid_thread_id("6afbbf82-c470-8191-827f-fa39d37e800a"));
    assert!(valid_thread_id("thread_12345678"));
    assert!(!valid_thread_id("short"));
    assert!(!valid_thread_id("../etc/passwd"));
    assert!(!valid_thread_id("has space 123456"));

    assert_eq!(iso_from_secs(0), "1970-01-01T00:00:00Z");
    assert_eq!(iso_from_secs(1794883459), "2026-11-17T02:44:19Z");
    assert_eq!(iso_from_ms(1794883460692), "2026-11-17T02:44:20.692Z");

    assert!(is_turn_in_progress(Some("inProgress")));
    assert!(is_turn_in_progress(Some("in_progress")));
    assert!(!is_turn_in_progress(Some("completed")));
    assert!(!is_turn_in_progress(None));
}

#[test]
fn deterministic_codex_rollout_conversion_covers_all_item_types() {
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
            "startedAtMs": 1794883465500_i64,
            "completedAtMs": 1794883465700_i64,
            "item": {
                "type": "fileChange",
                "id": "fc-1",
                "status": "completed",
                "changes": [{"path": "README.md", "kind": "update"}]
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
    assert_eq!(bytes_a, bytes_b, "rollout JSONL must be byte-deterministic");

    let rows: Vec<Value> = std::str::from_utf8(&bytes_a)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(rows[0]["type"], "session_meta");
    assert_eq!(rows[1]["payload"]["role"], "user");
    assert_eq!(rows[2]["payload"]["type"], "reasoning");
    assert_eq!(rows[2]["payload"]["summary"][0]["text"], "**Checking pickup queue**");
    assert_eq!(rows[3]["payload"]["name"], "shell_command");
    assert_eq!(rows[4]["payload"]["output"], "hi\n");
    assert_eq!(rows[5]["payload"]["name"], "sifttext.save_cloud_chat");
    assert_eq!(rows[6]["payload"]["output"], "{\"status\":\"queued\"}");
    assert_eq!(rows[7]["payload"]["name"], "file_change");
    assert_eq!(rows[8]["payload"]["output"], "completed");
    assert_eq!(rows[9]["payload"]["role"], "assistant");
    assert_eq!(rows[9]["payload"]["content"][0]["text"], "Queued your chat for pickup.");
}

#[test]
fn loopback_fetch_handles_pagination_in_progress_and_credentials() {
    let tmp = tempfile::tempdir().unwrap();
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
    let payload = URL_SAFE_NO_PAD.encode(
        r#"{"exp":4102444800,"https://api.openai.com/auth":{"chatgpt_account_id":"acct_test_1"}}"#,
    );
    let fake_jwt = format!("{header}.{payload}.sig");
    let auth_file = tmp.path().join("auth.json");
    fs::write(
        &auth_file,
        serde_json::to_vec(&json!({"tokens": {"access_token": fake_jwt, "refresh_token": "rt_never_print"}})).unwrap(),
    )
    .unwrap();
    fs::set_permissions(&auth_file, fs::Permissions::from_mode(0o600)).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen_auth = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_auth);

    let handle = thread::spawn(move || {
        // Expect 4 requests: thread meta, turns, items page 1, items page 2.
        for _ in 0..4 {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            let n = stream.read(&mut buf).unwrap();
            let req = String::from_utf8_lossy(&buf[..n]).into_owned();
            let first_line = req.lines().next().unwrap_or("");
            let path = first_line.split_whitespace().nth(1).unwrap_or("");
            if let Some(auth_line) = req.lines().find(|l| l.to_ascii_lowercase().starts_with("authorization:")) {
                seen_clone.lock().unwrap().push(auth_line.to_owned());
            }
            let body = if path == "/v1/threads/thread-loopback-001" {
                json!({"thread": {"id": "thread-loopback-001", "name": "Loopback Chat", "createdAt": 1794883459, "updatedAt": 1794883500}})
            } else if path.starts_with("/v2/threads/thread-loopback-001/turns") {
                json!({"data": [{"id": "t1", "status": "inProgress"}], "nextCursor": null})
            } else if path.contains("cursor=p2") {
                json!({"data": [{"turnId": "t1", "startedAtMs": 1794883462000_i64, "item": {"type": "agentMessage", "id": "a1", "text": "Working on it"}}], "nextCursor": null})
            } else {
                json!({"data": [{"turnId": "t1", "startedAtMs": 1794883460000_i64, "item": {"type": "userMessage", "id": "u1", "content": [{"type": "text", "text": "Hi"}]}}], "nextCursor": "p2"})
            };
            let raw = serde_json::to_vec(&body).unwrap();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                raw.len()
            );
            stream.write_all(resp.as_bytes()).unwrap();
            stream.write_all(&raw).unwrap();
        }
    });

    // SAFETY: single-threaded test binary for these env vars.
    unsafe {
        std::env::set_var("SIFTTEXT_OPENAI_AUTH_FILE", &auth_file);
        std::env::set_var("SIFTTEXT_OPENAI_CLOUD_ORIGIN", format!("http://127.0.0.1:{port}"));
    }

    let sign_in = openai_cloud_thread::load_sign_in().unwrap();
    assert_eq!(sign_in.source, CredentialSource::SiftTextOwned(auth_file.clone()));
    let debug = format!("{sign_in:?}");
    assert!(!debug.contains(&fake_jwt));
    assert!(!debug.contains("rt_never_print"));

    let fetched = openai_cloud_thread::fetch_thread_with(&sign_in, "thread-loopback-001").unwrap();
    handle.join().unwrap();

    assert!(fetched.in_progress);
    assert_eq!(fetched.turn_count, 1);
    assert_eq!(fetched.item_count, 2);
    assert_eq!(fetched.title.as_deref(), Some("Loopback Chat"));
    assert_eq!(seen_auth.lock().unwrap().len(), 4);

    // Invalid thread ID fails fast without network call.
    assert!(matches!(
        openai_cloud_thread::fetch_thread_with(&sign_in, "../bad"),
        Err(FetchError::NotFound(_))
    ));
}
