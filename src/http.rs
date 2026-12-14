//! Shared `curl` HTTP transport using stdin config so credentials never appear in argv.
use std::{
    fmt,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

#[derive(Debug)]
pub(crate) enum HttpError {
    Config(String),
    MissingCurl(String),
    Transport(String),
    Protocol(String),
    Io(std::io::Error),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg)
            | Self::MissingCurl(msg)
            | Self::Transport(msg)
            | Self::Protocol(msg) => f.write_str(msg),
            Self::Io(err) => err.fmt(f),
        }
    }
}

impl std::error::Error for HttpError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for HttpError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

pub(crate) type HttpResult<T> = std::result::Result<T, HttpError>;

pub(crate) struct Request<'a> {
    pub url: &'a str,
    pub method: Option<&'a str>,
    pub unix_socket: Option<&'a Path>,
    pub headers: Vec<String>,
    pub user_agent: Option<&'a str>,
    pub body: Option<(&'a str, &'a str)>,
    pub inline_body_limit: usize,
    pub connect_timeout_secs: u64,
    pub max_time_secs: Option<f64>,
    pub stall_seconds: Option<u64>,
    pub max_filesize: u64,
    pub proto: &'a str,
    pub follow_https_redirects: bool,
}

pub(crate) struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

pub(crate) fn config_string(value: &str) -> HttpResult<String> {
    if value.chars().any(char::is_control) {
        return Err(HttpError::Config("invalid control character in HTTP request".into()));
    }
    Ok(format!(
        "\"{}\"",
        value.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

fn curl_error_detail(output: &Output) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    stderr
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix("curl: ("))
        .map_or_else(|| format!("curl {}", output.status), |line| format!("curl ({line}"))
}

fn build_config(
    req: &Request<'_>,
    destination: Option<&Path>,
    dump_headers: Option<&Path>,
) -> HttpResult<(String, Option<tempfile::NamedTempFile>)> {
    let mut config = format!("url = {}\n", config_string(req.url)?);
    if let Some(method) = req.method {
        config.push_str(&format!("request = {}\n", config_string(method)?));
    }
    if let Some(socket) = req.unix_socket {
        let socket = socket
            .to_str()
            .ok_or_else(|| HttpError::Config("invalid account socket path".into()))?;
        config.push_str(&format!("unix-socket = {}\nproxy = \"\"\n", config_string(socket)?));
    }
    for header in &req.headers {
        config.push_str(&format!("header = {}\n", config_string(header)?));
    }
    if let Some(agent) = req.user_agent {
        config.push_str(&format!("user-agent = {}\n", config_string(agent)?));
    }
    if let Some(path) = destination {
        let path = path
            .to_str()
            .ok_or_else(|| HttpError::Config("invalid download path".into()))?;
        config.push_str(&format!("output = {}\n", config_string(path)?));
    }
    if let Some(path) = dump_headers {
        let path = path
            .to_str()
            .ok_or_else(|| HttpError::Config("invalid download path".into()))?;
        config.push_str(&format!("dump-header = {}\n", config_string(path)?));
    }
    let mut request_body = None;
    if let Some((content_type, data)) = req.body {
        config.push_str(&format!(
            "header = {}\n",
            config_string(&format!("Content-Type: {content_type}"))?
        ));
        if content_type == "application/octet-stream" || data.len() > req.inline_body_limit {
            let mut file = tempfile::Builder::new().prefix("sifttext-http-").tempfile()?;
            file.write_all(data.as_bytes())?;
            let path = file
                .path()
                .to_str()
                .ok_or_else(|| HttpError::Config("invalid HTTP body path".into()))?;
            config.push_str(&format!("data-binary = {}\n", config_string(&format!("@{path}"))?));
            request_body = Some(file);
        } else {
            config.push_str(&format!("data = {}\n", config_string(data)?));
        }
    }
    Ok((config, request_body))
}

fn run_curl(
    req: &Request<'_>,
    config: &str,
    write_out: Option<&str>,
    missing_curl_msg: &str,
) -> HttpResult<Output> {
    let connect_timeout = req.connect_timeout_secs.to_string();
    let max_filesize = req.max_filesize.to_string();
    let mut command = Command::new("curl");
    command.args([
        "-q",
        "--silent",
        "--show-error",
        "--connect-timeout",
        &connect_timeout,
        "--max-filesize",
        &max_filesize,
        "--proto",
        req.proto,
    ]);
    if req.follow_https_redirects {
        command.args(["--fail", "--location", "--proto-redir", "=https"]);
    }
    if let Some(max_time) = req.max_time_secs {
        let formatted = if max_time.fract() == 0.0 {
            format!("{}", max_time as u64)
        } else {
            format!("{max_time:.1}")
        };
        command.args(["--max-time", &formatted]);
    }
    if let Some(stall) = req.stall_seconds {
        command.args(["--speed-limit", "1", "--speed-time", &stall.to_string()]);
    }
    if let Some(write_out) = write_out {
        command.args(["--write-out", write_out]);
    }
    let mut child = command
        .args(["--config", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|_| HttpError::MissingCurl(missing_curl_msg.to_owned()))?;
    let sent = child
        .stdin
        .take()
        .ok_or_else(|| HttpError::Protocol("missing HTTP input".into()))?
        .write_all(config.as_bytes());
    let output = child.wait_with_output()?;
    sent?;
    if !output.status.success() {
        return Err(HttpError::Transport(curl_error_detail(&output)));
    }
    Ok(output)
}

/// Send an HTTP request and return the status code and raw response body.
pub(crate) fn send(req: &Request<'_>, missing_curl_msg: &str) -> HttpResult<Response> {
    let (config, _request_body) = build_config(req, None, None)?;
    let output = run_curl(req, &config, Some("\n%{http_code}"), missing_curl_msg)?;
    let mut body = output.stdout;
    let end = body
        .iter()
        .rposition(|&byte| byte == b'\n')
        .ok_or_else(|| HttpError::Protocol("missing HTTP status".into()))?;
    let status: u16 = std::str::from_utf8(&body[end + 1..])
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .ok_or_else(|| HttpError::Protocol("invalid HTTP status".into()))?;
    body.truncate(end);
    Ok(Response { status, body })
}

/// Stream a response body to `destination`, optionally returning the raw response headers.
pub(crate) fn download(
    req: &Request<'_>,
    destination: &Path,
    capture_headers: bool,
    missing_curl_msg: &str,
) -> HttpResult<(u16, String)> {
    let header_file = capture_headers
        .then(|| tempfile::Builder::new().prefix("sifttext-http-").tempfile())
        .transpose()?;
    let (config, _request_body) =
        build_config(req, Some(destination), header_file.as_ref().map(|f| f.path()))?;
    let write_out = capture_headers.then_some("%{http_code}");
    let output = run_curl(req, &config, write_out, missing_curl_msg)?;
    let status = if capture_headers {
        std::str::from_utf8(&output.stdout)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .ok_or_else(|| HttpError::Protocol("invalid HTTP status".into()))?
    } else {
        200
    };
    let headers = match header_file {
        Some(file) => std::fs::read_to_string(file.path())?,
        None => String::new(),
    };
    Ok((status, headers))
}
