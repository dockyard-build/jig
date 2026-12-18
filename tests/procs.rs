#![cfg(unix)]
//! Stopping dev processes: pid-reuse safety, `jig wt done`, and reclaim stopping a worktree's
//! dev server before removing it. Only processes these tests spawn are ever signalled.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as Std;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use jig::procs;
use serde_json::Value;

const OLD: &str = "2020-01-01T00:00:00Z";

/// A process this test started, stopped when dropped (even if the test fails) — only while
/// its pid still names that process (start time checked), never a bare pid.
struct Spawned(procs::Proc);

impl Drop for Spawned {
    fn drop(&mut self) {
        let _ = procs::terminate(&self.0, false);
    }
}

/// A child of this test, killed and reaped when dropped.
struct Reaped(std::process::Child);

impl Drop for Reaped {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn alive(pid: u32) -> bool {
    procs::snapshot().iter().any(|p| p.pid == pid)
}

fn wait_gone(pid: u32) -> bool {
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if !alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

struct Fx {
    tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Fx {
    fn new() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("work");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(base.join("bin")).unwrap();
        fs::write(base.join("gitconfig"), "").unwrap();
        fs::write(
            base.join("config.toml"),
            format!("[sys]\nscan_roots = [{:?}]\n", root.to_str().unwrap()),
        )
        .unwrap();
        // A fake dev tool: `node N` waits N seconds. On macOS it is `sleep` under another name
        // (a copy would be killed by code signing, a symlink is not); multi-call coreutils on
        // Linux refuse to run under another name, so there a bash script waits on a fifo.
        #[cfg(target_os = "macos")]
        std::os::unix::fs::symlink("/bin/sleep", base.join("node")).unwrap();
        #[cfg(not(target_os = "macos"))]
        {
            let fifo = std::ffi::CString::new(base.join("node.fifo").to_str().unwrap()).unwrap();
            // SAFETY: a valid NUL-terminated path.
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
            let node = base.join("node");
            fs::write(&node, "#!/bin/bash\nread -t \"$1\" <> \"$0.fifo\"\n").unwrap();
            fs::set_permissions(&node, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let fx = Fx { tmp, root };
        fx.fake("gh", "echo '[]'");
        fx.fake("lsof", r#"printf 'p1\nfcwd\nn%s\n' "$PWD""#);
        fx
    }

    fn base(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    fn fake(&self, name: &str, body: &str) {
        let p = self.base().join("bin").join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = Std::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", self.base().join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_AUTHOR_DATE", OLD)
            .env("GIT_COMMITTER_DATE", OLD)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `work/app`, pushed to a bare remote, with `.next` and `node_modules` ignored.
    fn repo(&self) -> PathBuf {
        let r = self.root.join("app");
        fs::create_dir_all(&r).unwrap();
        self.git(&r, &["init", "-q", "-b", "main"]);
        fs::write(r.join(".gitignore"), ".next\nnode_modules\n").unwrap();
        fs::write(r.join("index.js"), "x").unwrap();
        self.git(&r, &["add", "-A"]);
        self.git(&r, &["commit", "-q", "-m", "init"]);
        let bare = self.base().join("app.git");
        fs::create_dir_all(&bare).unwrap();
        self.git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        self.git(&r, &["remote", "add", "origin", bare.to_str().unwrap()]);
        self.git(&r, &["push", "-q", "-u", "origin", "main"]);
        self.git(&r, &["remote", "set-head", "origin", "main"]);
        r
    }

    fn jig_in(&self, dir: &Path) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        let base = self.base();
        c.current_dir(dir)
            .env("JIG_STATE_DIR", base.join("state"))
            .env("JIG_CONFIG", base.join("config.toml"))
            .env("JIG_DATA_DIR", base.join("data"))
            .env("GIT_CONFIG_GLOBAL", base.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("JIG_FAKE_FREE_BYTES", "1000000")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", base.join("bin").display()),
            )
            .env_remove("JIG_CD_FILE");
        c
    }

    /// A worktree made by `jig wt new`, with a `.next` build folder in it.
    fn wt(&self, repo: &Path, name: &str) -> PathBuf {
        let out = self
            .jig_in(repo)
            .args(["wt", "new", name, "--no-setup"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let wt = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim())
            .canonicalize()
            .unwrap();
        fs::create_dir_all(wt.join(".next/cache")).unwrap();
        fs::write(wt.join(".next/cache/x"), "built").unwrap();
        wt
    }

    /// The fake `node` running in `dir`, orphaned (so it is reaped as soon as it exits).
    fn node_in(&self, dir: &Path) -> Spawned {
        self.spawn_in(dir, &self.base().join("node"))
    }

    /// `program 300` running in `dir`, orphaned.
    fn spawn_in(&self, dir: &Path, program: &Path) -> Spawned {
        let out = Std::new("/bin/sh")
            .args(["-c", r#""$0" 300 >/dev/null 2>&1 & echo $!"#])
            .arg(program)
            .current_dir(dir)
            .output()
            .unwrap();
        let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(p) = procs::snapshot()
                .into_iter()
                .find(|p| p.pid == pid && p.cwd.as_deref() == Some(dir))
            {
                return Spawned(p);
            }
            assert!(
                Instant::now() < until,
                "{program:?} never showed up in {dir:?}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

#[test]
fn terminate_skips_reused_pid() {
    let mut child = Reaped(Std::new("/bin/sleep").arg("300").spawn().unwrap());
    let pid = child.0.id();
    let rec = procs::snapshot()
        .into_iter()
        .find(|p| p.pid == pid)
        .expect("sleep is listed");
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    // Same pid, a start time that never belonged to it: a reused pid looks exactly like this.
    let stale = procs::Proc {
        start: rec.start.saturating_sub(5),
        ..rec.clone()
    };
    let live = Reaped(Std::new("/bin/sleep").arg("300").spawn().unwrap());
    let reused = procs::Proc {
        pid: live.0.id(),
        ..stale.clone()
    };
    assert!(!procs::terminate(&rec, false).unwrap(), "already gone");
    assert!(!procs::terminate(&reused, false).unwrap(), "pid reused");
    assert!(
        alive(live.0.id()),
        "the process now holding the pid was signalled"
    );
}

#[test]
fn wt_done_stops_dev_process_and_cleans_build() {
    let fx = Fx::new();
    let repo = fx.repo();
    let wt = fx.wt(&repo, "feat");
    // C5: the registry says who made it.
    let reg = fs::read_to_string(fx.base().join("state/worktrees.json")).unwrap();
    assert!(reg.contains(r#""created_by": "jig""#), "{reg}");
    let node = fx.node_in(&wt);

    let out = fx
        .jig_in(&wt)
        .args(["--json", "wt", "done"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(wait_gone(node.0.pid), "the dev process is still running");
    assert_eq!(v["stopped"][0]["pid"], node.0.pid, "{v:#}");
    assert_eq!(v["removed"], true, "{v:#}");
    assert!(!wt.exists(), "worktree directory still there");
    assert!(!fx.git(&repo, &["worktree", "list"]).contains("feat"));
    assert_eq!(fx.git(&repo, &["branch", "--list", "feat"]), "");
    assert!(repo.join("index.js").exists());
}

#[test]
fn wt_done_keeps_dirty_worktree_and_exits_1() {
    let fx = Fx::new();
    let repo = fx.repo();
    let wt = fx.wt(&repo, "wip");
    fs::write(wt.join("notes.txt"), "unsaved").unwrap();
    let node = fx.node_in(&wt);
    // Not dev tooling: `wt done` leaves it alone.
    let other = fx.spawn_in(&wt, Path::new("/bin/sleep"));

    let out = fx
        .jig_in(&repo)
        .args(["wt", "done", "wip"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("uncommitted"), "{stdout}");
    assert!(wait_gone(node.0.pid), "the dev process is still running");
    assert!(alive(other.0.pid), "a non-dev process was stopped");
    assert!(!wt.join(".next").exists(), "build output kept");
    assert!(wt.join("notes.txt").exists());
    assert!(fx.git(&repo, &["worktree", "list"]).contains("wip"));

    // --dry-run touches nothing, --json is one document.
    fs::create_dir_all(wt.join(".next")).unwrap();
    let out = fx
        .jig_in(&repo)
        .args(["--json", "wt", "done", "wip", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["unsaved"].as_str().unwrap().contains("uncommitted"));
    assert!(wt.join(".next").exists());
}

#[test]
fn wt_done_spares_the_agents_own_mcp_servers() {
    let fx = Fx::new();
    let repo = fx.repo();
    let wt = fx.wt(&repo, "agentic");
    fs::write(wt.join("notes.txt"), "unsaved").unwrap();
    // A fake `claude` (bash under that name, orphaned so no app above it shields its children)
    // with a `node` child it started directly, as an agent starts its MCP servers.
    let script = fx.base().join("agent.sh");
    fs::write(
        &script,
        "\"$1\" 300 >/dev/null 2>&1 &\necho $! > \"$2\"\nwait\n",
    )
    .unwrap();
    let pidfile = fx.base().join("mcp.pid");
    let out = Std::new("/bin/bash")
        .args([
            "-c",
            r#"exec -a claude /bin/bash "$0" "$1" "$2" >/dev/null 2>&1 & echo $!"#,
        ])
        .arg(&script)
        .arg(fx.base().join("node"))
        .arg(&pidfile)
        .current_dir(&wt)
        .output()
        .unwrap();
    let agent_pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
    let until = Instant::now() + Duration::from_secs(5);
    let (agent, mcp) = loop {
        let pid = fs::read_to_string(&pidfile)
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let all = procs::snapshot();
        let find = |n| all.iter().find(|p| p.pid == n).cloned();
        if let (Some(a), Some(m)) = (find(agent_pid), pid.and_then(find)) {
            break (Spawned(a), Spawned(m));
        }
        assert!(Instant::now() < until, "the fake agent never showed up");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(mcp.0.ppid, agent.0.pid);
    let dev = fx.node_in(&wt);

    let out = fx
        .jig_in(&repo)
        .args(["wt", "done", "agentic"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "dirty: kept");
    assert!(wait_gone(dev.0.pid), "the dev process is still running");
    assert!(alive(mcp.0.pid), "the agent's MCP server was stopped");
}

#[test]
fn wt_done_remove_takes_a_clean_unmerged_worktree() {
    let fx = Fx::new();
    let repo = fx.repo();
    let wt = fx.wt(&repo, "side");
    fs::write(wt.join("side.txt"), "x").unwrap();
    fx.git(&wt, &["add", "-A"]);
    fx.git(&wt, &["commit", "-q", "-m", "side"]);
    fx.git(&wt, &["push", "-q", "-u", "origin", "side"]);

    // Pushed but not merged: kept, and told about --remove.
    let out = fx
        .jig_in(&repo)
        .args(["wt", "done", "side"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("--remove"));
    assert!(wt.exists());

    let out = fx
        .jig_in(&repo)
        .args(["--json", "wt", "done", "side", "--remove"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["removed"], true, "{v:#}");
    assert_eq!(v["branch_deleted"], false, "an unmerged branch is kept");
    assert!(!wt.exists());
    assert_eq!(fx.git(&repo, &["branch", "--list", "side"]), "side");
}

#[test]
fn wt_done_remove_without_a_remote_points_at_rm_force() {
    let fx = Fx::new();
    let repo = fx.repo();
    fx.git(&repo, &["remote", "remove", "origin"]);
    let wt = fx.wt(&repo, "local");
    let out = fx
        .jig_in(&repo)
        .args(["wt", "done", "local", "--remove"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("push state unknown"), "{stdout}");
    assert!(stdout.contains("jig wt rm --force"), "{stdout}");
    assert!(wt.exists());
}

// Starts the dev server "after the scan" with a fake lsof; Linux reads cwds from /proc.
#[cfg(target_os = "macos")]
#[test]
fn reclaim_stops_dev_process_before_removing_a_worktree() {
    let fx = Fx::new();
    let repo = fx.repo();
    let wt = fx.wt(&repo, "old");
    for p in [
        repo.join(".git/logs/HEAD"),
        repo.join(".git/worktrees/old/logs/HEAD"),
    ] {
        let t = std::time::SystemTime::now() - Duration::from_secs(90 * 86_400);
        fs::File::open(&p).unwrap().set_modified(t).unwrap();
    }
    let node = fx.node_in(&wt);
    // lsof sees the dev server only after the scan (it started in between) and while it lives.
    let count = fx.base().join("lsof-calls");
    fx.fake(
        "lsof",
        &format!(
            r#"n=$(cat {c:?} 2>/dev/null || echo 0); echo $((n+1)) > {c:?}
printf 'p1\nfcwd\nn%s\n' "$PWD"
if [ "$n" -ge 1 ] && kill -0 {pid} 2>/dev/null; then printf 'p2\nfcwd\nn%s\n' {wt:?}; fi"#,
            c = count,
            pid = node.0.pid,
            wt = wt,
        ),
    );
    let out = fx
        .jig_in(&fx.base())
        .args(["--json", "reclaim", "--apply", "--only", "worktrees"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        wait_gone(node.0.pid),
        "the dev process is still running: {v:#}"
    );
    assert!(!wt.exists(), "{v:#}");
}
