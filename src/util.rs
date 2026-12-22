use std::borrow::Cow;
use std::io::{ErrorKind, Read};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

/// Logs are rotated past this size, keeping one old file (`<name>.1`).
pub const LOG_MAX: u64 = 5 << 20;

/// Append one line to the log at `path`, first moving it to `<path>.1` if it is past
/// [`LOG_MAX`].
pub fn append_log(path: &std::path::Path, line: &str) -> Result<()> {
    use std::io::Write;
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        std::fs::rename(path, old)?;
    }
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{line}").with_context(|| format!("writing {}", path.display()))
}

/// Run a child process with inherited stdio; error if it can't start or exits non-zero.
pub fn run_cmd(cmd: &mut Command) -> Result<()> {
    let prog = cmd.get_program().to_string_lossy().into_owned();
    let status = cmd.status().map_err(|e| match e.kind() {
        ErrorKind::NotFound => {
            anyhow!("`{prog}` not found, install it and make sure it is on your PATH")
        }
        _ => anyhow::Error::new(e).context(format!("failed to run `{prog}`")),
    })?;
    if !status.success() {
        bail!("`{prog}` failed ({status})");
    }
    Ok(())
}

/// Like [`run_cmd`], but the child's stdout goes to our stderr so stdout stays ours.
pub fn run_cmd_err(cmd: &mut Command) -> Result<()> {
    cmd.stdout(Stdio::from(std::io::stderr()));
    run_cmd(cmd)
}

/// Run `cmd` with stdin and stderr closed and return its stdout, or None if it can't start or
/// takes longer than `limit` (then it is killed). For quick probes like `--jig-describe`.
pub fn stdout_within(cmd: &mut Command, limit: Duration) -> Option<String> {
    output_within(cmd, limit).map(|(_, out)| out)
}

/// Like [`stdout_within`], plus whether the command exited zero.
pub fn output_within(cmd: &mut Command, limit: Duration) -> Option<(bool, String)> {
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut out = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let body = rx.recv_timeout(limit);
    if body.is_err() {
        let _ = child.kill();
    }
    let ok = child.wait().is_ok_and(|s| s.success());
    body.ok().map(|b| (ok, b))
}

/// Parse `500ms`, `10s`, `2m`, `1h` (a bare number means seconds). Used as a clap value_parser.
pub fn parse_duration(s: &str) -> Result<std::time::Duration, String> {
    let split = s
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let n: f64 = num
        .parse()
        .map_err(|_| format!("invalid duration `{s}` (try 10s, 500ms, 2m)"))?;
    let secs = match unit {
        "ms" => n / 1000.0,
        "" | "s" => n,
        "m" => n * 60.0,
        "h" => n * 3600.0,
        _ => {
            return Err(format!(
                "unknown unit `{unit}` in `{s}` (use ms, s, m or h)"
            ));
        }
    };
    std::time::Duration::try_from_secs_f64(secs)
        .ok()
        .filter(|d| !d.is_zero())
        .ok_or_else(|| format!("duration `{s}` must be positive"))
}

/// `s` with control characters (C0 except tab, DEL, C1, so also ESC) replaced by U+FFFD, for
/// printing text from elsewhere (PR titles, paths, process names) on a terminal.
pub fn printable(s: &str) -> Cow<'_, str> {
    let bad = |c: char| c.is_control() && c != '\t';
    if !s.chars().any(bad) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(
        s.chars()
            .map(|c| if bad(c) { '\u{FFFD}' } else { c })
            .collect(),
    )
}

/// Prepend https:// when the URL has no scheme.
pub fn with_scheme(url: &str) -> String {
    if url.contains("://") {
        url.to_string()
    } else {
        format!("https://{url}")
    }
}

pub fn human_bytes(n: f64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut n = n;
    let mut i = 0;
    while n >= 1024.0 && i < UNITS.len() - 1 {
        n /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n:.0} {}", UNITS[i])
    } else {
        format!("{n:.1} {}", UNITS[i])
    }
}

/// Write `text` or `json` to `path` (JSON when the extension is .json), replacing any existing file.
pub fn write_report(
    path: &std::path::Path,
    text: &str,
    json: &impl serde::Serialize,
) -> Result<()> {
    let body = if path.extension().is_some_and(|e| e == "json") {
        serde_json::to_string_pretty(json)? + "\n"
    } else {
        text.to_string()
    };
    std::fs::write(path, body).with_context(|| format!("writing {}", path.display()))?;
    eprintln!("Report saved to {}", path.display());
    Ok(())
}

/// A `git` command that ignores GIT_DIR, GIT_WORK_TREE and GIT_INDEX_FILE from our environment
/// (set when we run inside a git hook), so it acts on the repo at its cwd.
pub fn git_cmd() -> Command {
    let mut c = Command::new("git");
    c.env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE");
    c
}

/// Run `git` in `cwd` and return trimmed stdout; the error carries git's stderr.
pub fn git(args: &[&str], cwd: &std::path::Path) -> Result<String> {
    let out = git_cmd()
        .args(args)
        .current_dir(cwd)
        .output()
        .map_err(|e| match e.kind() {
            ErrorKind::NotFound => {
                anyhow!("`git` not found, install it and make sure it is on your PATH")
            }
            _ => anyhow::Error::new(e).context("failed to run `git`"),
        })?;
    if !out.status.success() {
        bail!(
            "`git {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    #[test]
    fn printable_replaces_control_characters() {
        use super::printable;
        assert!(matches!(
            printable("plain\ttab é"),
            std::borrow::Cow::Borrowed(_)
        ));
        assert_eq!(
            printable("a\x1b[31mb\nc\x7fd\u{9b}e\x00"),
            "a\u{FFFD}[31mb\u{FFFD}c\u{FFFD}d\u{FFFD}e\u{FFFD}"
        );
    }

    #[test]
    fn parses_durations() {
        assert_eq!(super::parse_duration("10s"), Ok(Duration::from_secs(10)));
        assert_eq!(
            super::parse_duration("500ms"),
            Ok(Duration::from_millis(500))
        );
        assert_eq!(super::parse_duration("2m"), Ok(Duration::from_secs(120)));
        assert_eq!(
            super::parse_duration("1.5"),
            Ok(Duration::from_millis(1500))
        );
        assert!(super::parse_duration("0s").is_err());
        assert!(super::parse_duration("ten").is_err());
        assert!(super::parse_duration("5d").is_err());
    }
}

/// `https://user:token@host/…` → `https://host/…`, so credentials never land in a commit message.
pub fn redact(s: &str) -> String {
    let Some(i) = s.find("://").map(|i| i + 3) else {
        return s.to_string();
    };
    let auth_end = s[i..].find('/').map_or(s.len(), |e| i + e);
    match s[i..auth_end].rfind('@') {
        Some(at) => format!("{}{}", &s[..i], &s[i + at + 1..]),
        None => s.to_string(),
    }
}

#[cfg(test)]
mod redact_tests {
    use super::redact;

    #[test]
    fn redacts_credentials() {
        assert_eq!(redact("https://u:t@h/o/r.git"), "https://h/o/r.git");
        assert_eq!(redact("https://h/o@x/r"), "https://h/o@x/r");
        assert_eq!(redact("git@h:o/r.git"), "git@h:o/r.git");
        assert_eq!(redact("gh:o/r"), "gh:o/r");
    }
}
