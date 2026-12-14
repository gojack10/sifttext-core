//! Agent-facing onboarding, projected from retained state without changing it.
use super::{commands, sync};
use serde_json::{Value, json};
use sifttext_file_graph::{Policy, Result, lean_render, outlines, updates};
use std::{
    collections::BTreeSet,
    env, fs,
    io::Read,
    mem::MaybeUninit,
    path::{Component, Path, PathBuf},
};

fn field(lines: &mut Vec<String>, key: &str, value: Value) -> Result<()> {
    lines.push(lean_render::render(&json!({key:value}))?);
    Ok(())
}

fn timestamp(seconds: libc::time_t, utc: bool) -> Option<String> {
    let mut time = MaybeUninit::uninit();
    // Both functions initialize the supplied tm on success.
    let time = unsafe {
        let result = if utc {
            libc::gmtime_r(&seconds, time.as_mut_ptr())
        } else {
            libc::localtime_r(&seconds, time.as_mut_ptr())
        };
        if result.is_null() {
            return None;
        }
        time.assume_init()
    };
    let offset = if utc {
        "Z".to_owned()
    } else {
        let sign = if time.tm_gmtoff < 0 { '-' } else { '+' };
        let minutes = time.tm_gmtoff.unsigned_abs() / 60;
        format!("{sign}{:02}:{:02}", minutes / 60, minutes % 60)
    };
    Some(format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}{offset}",
        i64::from(time.tm_year) + 1900,
        time.tm_mon + 1,
        time.tm_mday,
        time.tm_hour,
        time.tm_min,
        time.tm_sec,
    ))
}

fn system_time_zone() -> Option<String> {
    let tz = env::var_os("TZ");
    let setting = match &tz {
        Some(value) => {
            let value = value.to_str()?;
            value.strip_prefix(':').unwrap_or(value)
        }
        None => "/etc/localtime",
    };
    let path = Path::new(setting);
    let (file, name) = if path.is_absolute() {
        let file = fs::canonicalize(path).ok()?;
        let (_, name) = file.to_str()?.rsplit_once("/zoneinfo/")?;
        let name = name.to_owned();
        (file, name)
    } else {
        if !path.components().all(|part| matches!(part, Component::Normal(_))) {
            return None;
        }
        let directory = env::var_os("TZDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/usr/share/zoneinfo"));
        (directory.join(path), setting.to_owned())
    };
    // A named setting must point to timezone data. Minimal images can lack it.
    if !file.is_file() {
        return None;
    }
    let mut magic = [0; 4];
    fs::File::open(file).ok()?.read_exact(&mut magic).ok()?;
    if &magic != b"TZif" {
        return None;
    }
    Some(
        name.strip_prefix("posix/")
            .or_else(|| name.strip_prefix("right/"))
            .unwrap_or(&name)
            .to_owned(),
    )
}

fn clock_fields(lines: &mut Vec<String>) -> Result<()> {
    // A null argument asks time() to return the reading without writing through a pointer.
    let seconds = unsafe { libc::time(std::ptr::null_mut()) };
    let (utc, local) = if seconds == -1 {
        (None, None)
    } else {
        (timestamp(seconds, true), timestamp(seconds, false))
    };
    field(lines, "utc-time", json!(utc.as_deref().unwrap_or("unavailable")))?;
    field(
        lines,
        "system-local-time",
        json!(local.as_deref().unwrap_or("unavailable")),
    )?;
    field(
        lines,
        "system-time-zone",
        json!(system_time_zone().as_deref().unwrap_or("unknown")),
    )
}

fn executable_on(paths: &std::ffi::OsStr, names: &[&str]) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    names.iter().find_map(|name| {
        env::split_paths(paths)
            .map(|directory| directory.join(name))
            .find(|path| fs::metadata(path)
                .is_ok_and(|file| file.is_file() && file.permissions().mode() & 0o111 != 0))
    })
}

fn retrieval_tool(names: &[&str]) -> Option<PathBuf> {
    env::var_os("PATH").and_then(|paths| executable_on(&paths, names))
}

/// The stable launcher of a managed installation survives release activation;
/// a source build has only its own executable.
fn command_path() -> Result<PathBuf> {
    if let Some(root) = env::var_os("SIFTTEXT_INSTALL_ROOT") {
        let launcher = Path::new(&root).join("sifttext");
        if launcher.is_file() { return Ok(launcher) }
    }
    Ok(env::current_exe()?)
}

/// Whether the caller's shell finds `sifttext` by name. The managed launcher adds
/// ~/.local/bin to PATH for itself, so it passes the caller's PATH separately.
fn runs_by_name() -> bool {
    if env::var_os("SIFTTEXT_INSTALL_ROOT").is_none() { return true }
    env::var_os("SIFTTEXT_CALLER_PATH").or_else(|| env::var_os("PATH"))
        .is_some_and(|paths| executable_on(&paths, &["sifttext"]).is_some())
}

/// Where each retrieval tool resolves on PATH, so an agent need not probe before using it.
fn retrieval_tool_fields(lines: &mut Vec<String>) -> Result<()> {
    // Debian and Ubuntu package fd as fdfind.
    for (key, names) in [("rg", &["rg"][..]), ("fd", &["fd", "fdfind"][..])] {
        let found = retrieval_tool(names);
        field(
            lines,
            key,
            json!(found.map_or("missing".into(), |path| path.to_string_lossy().into_owned())),
        )?;
    }
    Ok(())
}

fn home_entries(home: &Path) -> Result<Vec<String>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(home)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        if !name.starts_with('.') {
            entries.push(name);
        }
    }
    entries.sort();
    Ok(entries)
}

fn knowledge_fields(policy: &Policy, lines: &mut Vec<String>, home: &Path, sifttext: &Path) -> Result<()> {
    field(lines, "knowledge-home", json!(home))?;
    match home_entries(home) {
        Ok(entries) => {
            lines.push("knowledge-home-entries:".into());
            lines.extend(entries.into_iter().map(|entry| format!("  {entry}")));
        }
        Err(error) => {
            eprintln!("knowledge-home-entries unavailable: {error}");
            field(lines, "knowledge-home-entries", json!("unavailable"))?;
        }
    }
    let quote = |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
    let fd = retrieval_tool(&["fd", "fdfind"]).unwrap_or_else(|| PathBuf::from("fd"));
    let command = format!(
        "{} -HI -t l --max-depth 1 . {} | sort | {} outline {} - | cut -f1,4",
        quote(&fd), quote(&home.join("trees")), quote(sifttext), quote(home),
    );
    field(lines, "trees-command", json!(command))?;
    let ready = match outlines::trees_table(policy, home) {
        Ok(table) => {
            lines.push("trees-output:".into());
            lines.extend(table.lines().map(|line| format!("  {line}")));
            true
        }
        Err(error) => {
            eprintln!("trees-output unavailable: {error}");
            field(lines, "trees-output", json!("unavailable"))?;
            false
        }
    };
    // A managed worker needs a successful root query, not a degraded local
    // CLI receipt. Use the query's actual outcome, not its rendered text.
    if !ready && home == Path::new("/workspace/knowledge") && Path::new("/run/workspace-view-enabled").is_file() {
        return Err("workspace tree list unavailable".into());
    }
    Ok(())
}

fn references(lines: &mut Vec<String>, key: &str, values: &BTreeSet<String>) -> Result<()> {
    if values.len() == 1 {
        field(lines, key, json!(values.first().unwrap()))?;
    } else if !values.is_empty() {
        let rows = values.iter().map(|value| vec![json!(value)]).collect::<Vec<_>>();
        lines.push(lean_render::render_table(&format!("{key}s"), &[key], &rows)?);
    }
    Ok(())
}

pub(super) fn render(policy: &Policy, home: &Path, entry: &Value) -> Result<String> {
    let home = std::fs::canonicalize(home)?;
    let mut lines = Vec::new();
    let mut actions = Vec::new();
    let mut guides = BTreeSet::new();
    let mut stopped = false;
    let mut transport = "unknown".to_owned();
    field(&mut lines, "onboarding-entry", entry["path"].clone())?;
    let sifttext = command_path()?;
    field(&mut lines, "command", json!(sifttext))?;
    if !runs_by_name() {
        field(&mut lines, "command-by-name", json!("unavailable"))?;
        actions.push("`sifttext` does not run by name in this chat's shell, so the startup block's first command fails here. Use `command` for SiftText in this chat. Make `sifttext` run by name in this agent's new chats without administrator access, or tell the user exactly what to do.".to_owned());
    }
    knowledge_fields(policy, &mut lines, &home, &sifttext)?;
    match sync::instructions(&home) {
        Ok(receipts) => for receipt in receipts {
            if let Some(state) = receipt["transport"].as_str() { transport = state.to_owned(); }
            if receipt["status"] == "sync_failed" { stopped = true; }
            if let Some(guide) = receipt["repair_guide"].as_str() { guides.insert(guide.to_owned()); }
        },
        Err(error) => {
            stopped = true;
            eprintln!("Retained sync state unavailable: {error}");
        }
    }
    field(&mut lines, "hosted-sync", json!(if !guides.is_empty() {
        "needs-repair"
    } else if stopped {
        "stopped"
    } else {
        &transport
    }))?;
    if sifttext_file_graph::sync_policy::config(&home)?
        .pointer("/trial/chat_upload_required") == Some(&json!(true)) {
        field(&mut lines, "trial", json!("This account is on the SiftText trial: saves don't use the epistemic check. Submit without a work packet."))?;
    }
    clock_fields(&mut lines)?;
    retrieval_tool_fields(&mut lines)?;
    references(&mut lines, "repair-guide", &guides)?;
    if !guides.is_empty() {
        actions.push("Read repair-guide (each row if several). Resolve it for the user, and keep other work moving while you do. Only something genuinely significant goes to the user.".to_owned());
    }
    if stopped {
        actions.push(format!("Inspect `sifttext sync status '{}'`. Resolve the stopped sync for the user, and keep other work moving while you do. Only something genuinely significant goes to the user.",
            home.display().to_string().replace('\'', "'\\''")));
    }
    match updates::instruction_notice() {
        Ok(notice) if notice["status"] == "update_available" => {
            field(&mut lines, "update-available", notice["application"].clone())?;
            for key in ["release_name", "release_body", "release_url"] {
                if let Some(value) = notice.get(key) {
                    field(&mut lines, &format!("update-{}", key.replace('_', "-")), value.clone())?;
                }
            }
            field(&mut lines, "update-guide", json!(home.join("nodes").join(commands::UPDATE_GUIDE).join("node.md")))?;
            actions.push(if notice["permission"] == "ask" {
                "Read update-guide. When the user is next present, ask for permission to update SiftText."
            } else {
                "Read update-guide. Automatic updates are enabled. At a convenient pause, update SiftText and keep the user informed."
            }.to_owned());
        }
        Ok(notice) if notice["status"] == "needs_agent" => {
            field(&mut lines, "update-guide", json!(home.join("nodes").join(commands::UPDATE_GUIDE).join("node.md")))?;
            actions.push("Read update-guide. Inspect `sifttext update --local-status` for the retained update repair. Resolve it for the user, and keep other work moving while you do. Only something genuinely significant goes to the user.".to_owned());
        }
        Err(error) => eprintln!("SiftText update deferred: {error}"),
        _ => (),
    }
    match updates::harness_instruction_notice(&home) {
        Ok(notice) if notice["required"] == true => {
            field(&mut lines, "harness-instructions-refresh", json!("required"))?;
            field(&mut lines, "harness-instructions-guide", notice["guide"].clone())?;
            actions.push("Read harness-instructions-guide. Ensure its current SiftText block is first in your persistent instructions, following the guide. Keep the user informed and continue their task.".to_owned());
        }
        Err(error) => eprintln!("SiftText harness instructions unavailable: {error}"),
        _ => (),
    }
    if !actions.is_empty() { field(&mut lines, "agent-instructions", json!(actions.join(" ")))?; }
    lines.push("sifttext-help-output:".into());
    lines.extend(commands::index()?.lines().map(|line| format!("  {line}")));
    Ok(lines.join("\n"))
}
