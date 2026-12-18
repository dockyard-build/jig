//! Running an agent: in a tmux session when tmux is installed, else as a detached process.
//! Either way the command runs under `sh -c <wrap()> sh <argv…>`, which records its exit code.
//! jig owns these processes and only ever signals a pid it can prove is still the one it started.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context as _, Result, anyhow, bail};

use super::launch::on_path;
use crate::brand;
use crate::output::JigError;

/// argv arrives as positional parameters and the exit file through the environment, so nothing
/// the task says is ever parsed by a shell.
pub fn wrap() -> String {
    format!(r#""$@"; echo $? > "${}""#, exit_env())
}

fn exit_env() -> String {
    format!("{}EXIT_FILE", brand::ENV_PREFIX)
}

#[derive(Debug, Clone, Default)]
pub struct Started {
    pub session: Option<String>,
    pub pid: Option<u32>,
    pub pid_id: Option<String>,
}

pub fn tmux_available() -> bool {
    on_path("tmux")
}

/// `sh -c <wrap()> sh <argv…>`.
fn wrapped(argv: &[String]) -> Vec<String> {
    let mut v: Vec<String> = ["sh", "-c", &wrap(), "sh"].map(String::from).into();
    v.extend(argv.iter().cloned());
    v
}

/// tmux splits its own command line at an argument ending in `;`; `\;` keeps a literal one.
pub fn tmux_escape(arg: &str) -> String {
    match arg.strip_suffix(';') {
        Some(rest) => format!("{rest}\\;"),
        None => arg.to_string(),
    }
}

/// tmux format-expands some strings (`#(cmd)` runs a command, `%` is strftime): make `s` literal.
fn format_literal(s: &str) -> String {
    s.replace('#', "##").replace('%', "%%")
}

/// Run tmux from `cwd` (a new session starts in the client's directory).
fn tmux_in(cwd: Option<&Path>, args: &[String]) -> Result<String> {
    let mut cmd = Command::new("tmux");
    cmd.args(args.iter().map(|a| tmux_escape(a)))
        .stdin(Stdio::null());
    if let Some(d) = cwd {
        cmd.current_dir(d);
    }
    let out = cmd.output().context("failed to run `tmux`")?;
    if !out.status.success() {
        bail!(
            "`tmux {}` failed: {}",
            args.first().map_or("", String::as_str),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn tmux(args: &[&str]) -> Result<String> {
    tmux_in(
        None,
        &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
    )
}

/// `=name` makes tmux match the session exactly (never `jig-x-fix-2` for `jig-x-fix`).
fn target(session: &str) -> String {
    format!("={session}")
}

/// The tmux argv for a new session (before `;` escaping). With more than one argument after
/// `--`, tmux (2.0+) execs them directly, so each element reaches the agent unchanged. The
/// environment goes through `env K=V…` rather than `-e` (which needs tmux 3.2), and the
/// directory through the client's cwd rather than `-c` (which tmux format-expands).
pub fn tmux_new_args(session: &str, env: &[(String, String)], argv: &[String]) -> Vec<String> {
    let mut a: Vec<String> = ["new-session", "-d", "-s", session, "--", "env"]
        .map(String::from)
        .into();
    a.extend(env.iter().map(|(k, v)| format!("{k}={v}")));
    a.extend(wrapped(argv));
    a
}

/// Start `argv` in `cwd`; output is appended to `log`, the exit code lands in `exit`.
pub fn start(
    session: &str,
    cwd: &Path,
    argv: &[String],
    env: &[(String, String)],
    log: &Path,
    exit: &Path,
) -> Result<Started> {
    if let Some(d) = log.parent() {
        std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    if !cwd.is_dir() {
        return Err(JigError::new(
            "worktree_missing",
            format!("worktree directory missing: {}", cwd.display()),
        )
        .into());
    }
    let _ = std::fs::remove_file(exit);
    let mut env = env.to_vec();
    env.push((exit_env(), exit.to_string_lossy().into_owned()));
    if tmux_available() {
        tmux_in(Some(cwd), &tmux_new_args(session, &env, argv))?;
        let t = target(session);
        // Limit: output before pipe-pane attaches isn't logged; the session keeps it.
        let pipe = format!(
            "cat >> {}",
            shlex::try_quote(&log.to_string_lossy()).map_err(|e| anyhow!("{e}"))?
        );
        tmux(&["pipe-pane", "-t", &t, "-o", &format_literal(&pipe)])?;
        let pid = tmux(&["display", "-p", "-t", &t, "#{pane_pid}"])
            .ok()
            .and_then(|s| s.parse().ok());
        return Ok(Started {
            session: Some(session.into()),
            pid,
            pid_id: pid.and_then(settled_identity),
        });
    }
    detached(cwd, argv, &env, log)
}

/// The identity once the process runs the wrapper: a fresh child briefly shows as its parent
/// (tmux), `env`, or `(sh)` mid-exec. None if it doesn't settle within a second; jig then never
/// signals that pid (a tmux agent is still stopped through its session).
fn settled_identity(pid: u32) -> Option<String> {
    for _ in 0..20 {
        // `ps` shows the five-word start time, then the command.
        let id = identity(pid)?; // gone already: nothing to stop
        if id.split_whitespace().skip(5).take(2).eq(["sh", "-c"]) {
            return Some(id);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    None
}

#[cfg(unix)]
fn detached(cwd: &Path, argv: &[String], env: &[(String, String)], log: &Path) -> Result<Started> {
    use std::os::unix::process::CommandExt;
    let open = || {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log)
            .with_context(|| format!("opening {}", log.display()))
    };
    let w = wrapped(argv);
    let child = Command::new(&w[0])
        .args(&w[1..])
        .current_dir(cwd)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(open()?)
        .stderr(open()?)
        .process_group(0)
        .spawn()
        .context("failed to start the agent")?;
    let pid = child.id();
    Ok(Started {
        session: None,
        pid: Some(pid),
        pid_id: settled_identity(pid),
    })
}

#[cfg(not(unix))]
fn detached(_: &Path, _: &[String], _: &[(String, String)], _: &Path) -> Result<Started> {
    Err(JigError::new("unsupported_platform", "agents need tmux or a Unix system").into())
}

/// `ps` start time and command of a live, non-zombie `pid`; None when it is gone.
pub fn identity(pid: u32) -> Option<String> {
    let out = Command::new("ps")
        .args([
            "-ww", // full command whatever COLUMNS says
            "-o",
            "stat=",
            "-o",
            "lstart=",
            "-o",
            "command=",
            "-p",
            &pid.to_string(),
        ])
        .env("LC_ALL", "C")
        .output()
        .ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let (stat, rest) = s.split_once(char::is_whitespace)?;
    (!stat.starts_with('Z')).then(|| rest.trim().to_string())
}

/// Is `pid` still the process recorded as `pid_id`?
pub fn ours(pid: Option<u32>, pid_id: Option<&str>) -> bool {
    match (pid, pid_id) {
        (Some(p), Some(id)) if p > 1 && p != std::process::id() => {
            identity(p).as_deref() == Some(id)
        }
        _ => false,
    }
}

pub fn session_alive(session: &str) -> bool {
    tmux_available() && tmux(&["has-session", "-t", &target(session)]).is_ok()
}

#[cfg(unix)]
fn signal_group(pid: u32, sig: i32) {
    // The runtime made the agent a process-group (or session) leader; fall back to the pid.
    // SAFETY: kill(2) has no memory-safety preconditions.
    unsafe {
        if libc::kill(-(pid as i32), sig) != 0 {
            libc::kill(pid as i32, sig);
        }
    }
}

/// Stop the agent; true if something was running. Re-checks the pid's identity before every
/// signal, so a pid reused by another process is never touched.
pub fn stop(session: Option<&str>, pid: Option<u32>, pid_id: Option<&str>) -> Result<bool> {
    let mut was = false;
    if let Some(s) = session
        && session_alive(s)
    {
        was = true;
        let _ = tmux(&["kill-session", "-t", &target(s)]);
    }
    #[cfg(unix)]
    for (sig, tries) in [(libc::SIGTERM, 30), (libc::SIGKILL, 10)] {
        if !ours(pid, pid_id) {
            return Ok(was);
        }
        was = true;
        signal_group(pid.expect("ours() checked"), sig);
        for _ in 0..tries {
            std::thread::sleep(std::time::Duration::from_millis(100));
            if !ours(pid, pid_id) {
                return Ok(was);
            }
        }
    }
    if ours(pid, pid_id) {
        return Err(JigError::new(
            "kill_failed",
            format!("pid {} is still running", pid.unwrap_or(0)),
        )
        .into());
    }
    Ok(was)
}

/// The exit code the wrapper recorded, if the agent has exited.
pub fn exit_code(exit: &Path) -> Option<i32> {
    std::fs::read_to_string(exit).ok()?.trim().parse().ok()
}

/// Replace this process with `tmux attach` (or `switch-client` inside tmux).
pub fn attach(session: &str) -> Result<()> {
    let verb = if std::env::var_os("TMUX").is_some() {
        "switch-client"
    } else {
        "attach"
    };
    let mut cmd = Command::new("tmux");
    cmd.args([verb, "-t", &target(session)]);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = cmd.exec();
        Err(anyhow!("failed to run `tmux`: {e}"))
    }
    #[cfg(not(unix))]
    {
        let s = cmd.status()?;
        if !s.success() {
            bail!("tmux {verb} failed");
        }
        Ok(())
    }
}

/// The last `n` lines of the log.
pub fn tail(log: &Path, n: usize) -> Result<String> {
    let s = match std::fs::read(log) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", log.display())),
    };
    let lines: Vec<&str> = s.lines().collect();
    let mut out = lines[lines.len().saturating_sub(n)..].join("\n");
    if !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

/// Print what is appended to the log from byte `from` on, until interrupted.
pub fn follow(log: &PathBuf, mut from: u64) -> Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    loop {
        if let Ok(mut f) = std::fs::File::open(log) {
            let len = f.metadata()?.len();
            if len < from {
                from = 0; // truncated
            }
            f.seek(SeekFrom::Start(from))?;
            let mut buf = Vec::new();
            f.read_to_end(&mut buf)?;
            from += buf.len() as u64;
            let mut out = std::io::stdout().lock();
            out.write_all(&buf)?;
            out.flush()?;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tmux_args_keep_each_element() {
        let task = "it's \"$(rm -rf /)\" `x`\nnext";
        let a = tmux_new_args(
            "jig-r-n",
            &[("PORT".into(), "4000".into())],
            &["claude".into(), task.into()],
        );
        assert_eq!(
            a,
            [
                "new-session",
                "-d",
                "-s",
                "jig-r-n",
                "--",
                "env",
                "PORT=4000",
                "sh",
                "-c",
                &wrap(),
                "sh",
                "claude",
                task
            ]
        );
    }

    #[test]
    fn escapes_for_tmux() {
        assert_eq!(tmux_escape("a;"), "a\\;");
        assert_eq!(tmux_escape("a\\;"), "a\\\\;");
        assert_eq!(tmux_escape("a;b"), "a;b");
        assert_eq!(format_literal("#(x) %H"), "##(x) %%H");
    }

    #[test]
    fn our_own_pid_is_never_ours() {
        let me = std::process::id();
        assert!(!ours(Some(me), identity(me).as_deref()));
        assert!(!ours(Some(1), Some("x")));
        assert!(!ours(None, Some("x")));
    }
}
