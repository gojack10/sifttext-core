//! Integration attribution follows the submitted commit's selected policy.
use std::{io, process::Command};

/// `metadata` comes from sanitized Git's
/// `log -1 --format=%an%x00%ae%x00%(trailers:key=Co-authored-by) <submitted>`.
/// The caller retains its guarded transport, parent/tree checks and environment fence.
pub(crate) fn integration_commit(command: &mut Command, metadata: &str) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid submission attribution",
        )
    };
    let fields: Vec<_> = metadata.split('\0').collect();
    let [name, email, trailers] = fields.as_slice() else {
        return Err(invalid());
    };
    for identity in [name, email] {
        if identity.trim().is_empty() || identity.chars().any(char::is_control) {
            return Err(invalid());
        }
    }
    let mut message = "checked-publication: combine retained draft".to_owned();
    for line in trailers.lines().filter(|line| !line.is_empty()) {
        let Some((key, credit)) = line.split_once(':') else {
            return Err(invalid());
        };
        if !key.eq_ignore_ascii_case("Co-authored-by")
            || credit.trim().is_empty()
            || line.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        if !message.contains('\n') {
            message.push('\n');
        }
        message.push('\n');
        message.push_str(line);
    }
    command
        .env("GIT_AUTHOR_NAME", name)
        .env("GIT_AUTHOR_EMAIL", email)
        .env("GIT_COMMITTER_NAME", name)
        .env("GIT_COMMITTER_EMAIL", email)
        .arg("-m")
        .arg(message);
    Ok(())
}
