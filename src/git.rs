//! Shared isolated Git command builder and bounded Unix subprocess runner.
use crate::{Result, require};
use std::{
    io::{Read, Write},
    os::{
        fd::{AsRawFd, RawFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::{Command, ExitStatus, Output, Stdio},
    time::{Duration, Instant},
};

pub const DEFAULT_OUTPUT_CAP: usize = 16 * 1024 * 1024;
pub const SYNC_OUTPUT_CAP: usize = 64 * 1024 * 1024;

pub fn budget() -> Result<Duration> {
    let milliseconds = match std::env::var("SIFTTEXT_GIT_TIMEOUT_MS") {
        Ok(value) => value.parse::<u64>().map_err(|_| "invalid Git helper timeout")?,
        Err(std::env::VarError::NotPresent) => 30_000,
        Err(_) => return Err("invalid Git helper timeout".into()),
    };
    require((100..=1_000_000).contains(&milliseconds), "invalid Git helper timeout")?;
    Ok(Duration::from_millis(milliseconds))
}

// Keep only a fixed operation label, never argv, paths or helper output.
#[derive(Debug)]
struct HelperError {
    operation: &'static str,
    source: Box<dyn std::error::Error>,
}

impl std::fmt::Display for HelperError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Git helper {}: {}", self.operation, self.source)
    }
}

impl std::error::Error for HelperError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

pub fn failure_operation(error: &(dyn std::error::Error + 'static)) -> Option<&'static str> {
    error
        .downcast_ref::<HelperError>()
        .map(|error| error.operation)
        .or_else(|| error.source().and_then(failure_operation))
}

fn operation_label(operation: &str) -> &'static str {
    match operation {
        "cat-file" => "cat-file",
        "checkout" => "checkout",
        "commit-tree" => "commit-tree",
        "diff" => "diff",
        "diff-files" => "diff-files",
        "diff-index" => "diff-index",
        "for-each-ref" => "for-each-ref",
        "hash-object" => "hash-object",
        "log" => "log",
        "ls-files" => "ls-files",
        "ls-tree" => "ls-tree",
        "merge" => "merge",
        "merge-base" => "merge-base",
        "read-tree" => "read-tree",
        "reset" => "reset",
        "rev-parse" => "rev-parse",
        "show" => "show",
        "status" => "status",
        "symbolic-ref" => "symbolic-ref",
        "update-index" => "update-index",
        "update-ref" => "update-ref",
        "worktree" => "worktree",
        "write-tree" => "write-tree",
        _ => "other",
    }
}

fn command_operation(cmd: &Command) -> &'static str {
    let mut args = cmd.get_args();
    while let Some(arg) = args.next() {
        if arg == "-C" || arg == "-c" || arg == "--git-dir" || arg == "--work-tree" {
            args.next();
        } else if !arg.as_encoded_bytes().starts_with(b"-") {
            return operation_label(arg.to_str().unwrap_or(""));
        }
    }
    "other"
}

pub fn require_success(operation: &str, status: ExitStatus) -> Result<()> {
    if status.success() {
        Ok(())
    } else {
        Err(Box::new(HelperError {
            operation: operation_label(operation),
            source: format!("Git operation rejected ({status})").into(),
        }))
    }
}

/// Build an isolated `git -C <repo>` command without inherited hooks, filters,
/// ambient config, fsmonitor, or automatic maintenance.
pub fn command(repo: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().starts_with(b"GIT_") {
            cmd.env_remove(key);
        }
    }
    cmd.env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_NO_REPLACE_OBJECTS", "1")
        .env("GIT_GRAFT_FILE", "/dev/null")
        .env("GIT_ATTR_NOSYSTEM", "1")
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(repo)
        .args(crate::GIT_CONFIG_FENCES)
        .args([
            "-c",
            "init.templateDir=",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "commit.gpgSign=false",
            "-c",
            "merge.autoStash=false",
            "-c",
            "rerere.enabled=false",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ])
        .args(args);
    cmd
}

pub fn run(repo: &Path, args: &[&str]) -> Result<Output> {
    run_command(command(repo, args))
}

pub fn output(repo: &Path, args: &[&str]) -> Result<String> {
    let out = run(repo, args)?;
    require_success(args.first().copied().unwrap_or(""), out.status)?;
    Ok(std::str::from_utf8(&out.stdout)?.trim().to_owned())
}

pub fn run_command(cmd: Command) -> Result<Output> {
    let operation = command_operation(&cmd);
    run_bounded(cmd, None, budget()?, DEFAULT_OUTPUT_CAP).map_err(|source| {
        Box::new(HelperError { operation, source }) as Box<dyn std::error::Error>
    })
}

pub fn run_command_with_input(cmd: Command, input: &[u8], cap: usize) -> Result<Output> {
    let operation = command_operation(&cmd);
    run_bounded(cmd, Some(input), budget()?, cap).map_err(|source| {
        Box::new(HelperError { operation, source }) as Box<dyn std::error::Error>
    })
}

fn set_nonblocking(fd: RawFd) -> std::io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn drain_pipe<R: Read>(
    slot: &mut Option<R>,
    buf: &mut Vec<u8>,
    chunk: &mut [u8],
    total_read: &mut usize,
    cap: usize,
) -> Result<()> {
    let Some(pipe) = slot.as_mut() else {
        return Ok(());
    };
    loop {
        match pipe.read(chunk) {
            Ok(0) => {
                *slot = None;
                return Ok(());
            }
            Ok(n) => {
                *total_read = total_read.saturating_add(n);
                if *total_read > cap {
                    return Err("Git output resource limit".into());
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(()),
            Err(e) => return Err(format!("Git pipe read failed: {e}").into()),
        }
    }
}

/// Run a child command in its own process group with bounded output and wall-clock timeout.
/// Kills the process group and waits for OS confirmation if it hangs or exceeds `cap`.
pub fn run_bounded(
    mut cmd: Command,
    input: Option<&[u8]>,
    budget: Duration,
    cap: usize,
) -> Result<Output> {
    let input = input.filter(|bytes| !bytes.is_empty());
    let mut child = cmd
        .process_group(0)
        .stdin(if input.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let group = child.id() as libc::pid_t;
    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let start = Instant::now();

    let result = (|| -> Result<Output> {
        if let Some(ref f) = stdin {
            set_nonblocking(f.as_raw_fd())?;
        }
        if let Some(ref f) = stdout {
            set_nonblocking(f.as_raw_fd())?;
        }
        if let Some(ref f) = stderr {
            set_nonblocking(f.as_raw_fd())?;
        }

        let mut written = 0usize;
        let mut total_read = 0usize;
        let mut out_buf = Vec::new();
        let mut err_buf = Vec::new();
        let mut chunk = [0u8; 8192];

        while stdin.is_some() || stdout.is_some() || stderr.is_some() {
            let remaining = budget.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err("Git helper timeout".into());
            }
            let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
            let mut fds = [libc::pollfd { fd: -1, events: 0, revents: 0 }; 3];
            let mut tags = [0u8; 3];
            let mut count = 0usize;
            if let Some(ref f) = stdin {
                fds[count] = libc::pollfd {
                    fd: f.as_raw_fd(),
                    events: libc::POLLOUT,
                    revents: 0,
                };
                tags[count] = 0;
                count += 1;
            }
            if let Some(ref f) = stdout {
                fds[count] = libc::pollfd {
                    fd: f.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                tags[count] = 1;
                count += 1;
            }
            if let Some(ref f) = stderr {
                fds[count] = libc::pollfd {
                    fd: f.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                tags[count] = 2;
                count += 1;
            }

            let ready = unsafe { libc::poll(fds.as_mut_ptr(), count as libc::nfds_t, timeout_ms) };
            if ready < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(format!("Git pipe poll failed: {err}").into());
            }
            if ready == 0 {
                return Err("Git helper timeout".into());
            }

            for i in 0..count {
                let revents = fds[i].revents;
                if revents == 0 {
                    continue;
                }
                match tags[i] {
                    0 => {
                        if revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                            stdin = None;
                        } else if let (Some(f), Some(data)) = (stdin.as_mut(), input) {
                            loop {
                                match f.write(&data[written..]) {
                                    Ok(0) => {
                                        stdin = None;
                                        break;
                                    }
                                    Ok(n) => {
                                        written += n;
                                        if written >= data.len() {
                                            stdin = None;
                                            break;
                                        }
                                    }
                                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                                    Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {
                                        stdin = None;
                                        break;
                                    }
                                    Err(e) => return Err(format!("Git pipe write failed: {e}").into()),
                                }
                            }
                        }
                    }
                    1 => drain_pipe(&mut stdout, &mut out_buf, &mut chunk, &mut total_read, cap)?,
                    2 => drain_pipe(&mut stderr, &mut err_buf, &mut chunk, &mut total_read, cap)?,
                    _ => unreachable!(),
                }
            }
            if stdout.is_none() && stderr.is_none() {
                stdin = None;
            }
        }

        if let Some(status) = child.try_wait().map_err(|_| "Git wait failed")? {
            return Ok(Output { status, stdout: out_buf, stderr: err_buf });
        }
        // EOF on stdout/stderr can arrive microseconds before exit(2) completes.
        std::thread::yield_now();
        let mut wait_ms = 1u64;
        loop {
            if let Some(status) = child.try_wait().map_err(|_| "Git wait failed")? {
                return Ok(Output { status, stdout: out_buf, stderr: err_buf });
            }
            let remaining = budget.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err("Git helper timeout".into());
            }
            std::thread::sleep(remaining.min(Duration::from_millis(wait_ms)));
            wait_ms = (wait_ms * 2).min(10);
        }
    })();

    drop(stdin);
    drop(stdout);
    drop(stderr);
    if result.is_err() {
        unsafe {
            libc::kill(-group, libc::SIGKILL);
        }
        let _ = child.wait();
    }
    result
}
