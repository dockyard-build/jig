#![cfg(unix)]
//! `jig guard`: temp roots and HOME, real git, fake `gh`, `lsof`, `launchctl`/`systemctl` on PATH,
//! fake free bytes and a recorded notification log. Never touches real repos or services.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as Std;
use std::time::{Duration, Instant, SystemTime};

use assert_cmd::Command;
use serde_json::Value;

const OLD: &str = "2020-01-01T00:00:00Z";
const HEALTHY_LSOF: &str = r#"printf 'p1\nfcwd\nn%s\n' "$PWD""#;
const GB: u64 = 1 << 30;

fn old(p: &Path) {
    let t = SystemTime::now() - Duration::from_secs(90 * 86_400);
    fs::File::open(p).unwrap().set_modified(t).unwrap();
}

struct Fx {
    tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Fx {
    fn new(guard: &str) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join("work");
        for d in [&root, &base.join("bin"), &base.join("home")] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(base.join("gitconfig"), "").unwrap();
        fs::write(
            base.join("config.toml"),
            format!(
                "[sys]\nscan_roots = [{:?}]\n\n[guard]\ndisk_warn_gb = 20\ndisk_critical_gb = 10\n\
                 disk_target_gb = 30\n{guard}\n",
                root.to_str().unwrap()
            ),
        )
        .unwrap();
        let fx = Fx { tmp, root };
        fx.fake("gh", "echo '[]'");
        fx.fake("lsof", HEALTHY_LSOF);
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

    /// A pushed repo under the root whose checkouts all look untouched for 90 days.
    fn repo(&self, name: &str) -> PathBuf {
        let r = self.root.join(name);
        fs::create_dir_all(&r).unwrap();
        self.git(&r, &["init", "-q", "-b", "main"]);
        fs::write(r.join(".gitignore"), "node_modules\n.claude/\n").unwrap();
        fs::write(r.join("package.json"), "{}").unwrap();
        self.git(&r, &["add", "-A"]);
        self.git(&r, &["commit", "-q", "-m", "init"]);
        let bare = self.base().join("remotes").join(format!("{name}.git"));
        fs::create_dir_all(&bare).unwrap();
        self.git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        self.git(&r, &["remote", "add", "origin", bare.to_str().unwrap()]);
        self.git(&r, &["push", "-q", "-u", "origin", "main"]);
        self.git(&r, &["remote", "set-head", "origin", "main"]);
        r
    }

    fn wt(&self, repo: &Path, name: &str) -> PathBuf {
        let p = repo.join(".claude/worktrees").join(name);
        let branch = format!("wt-{name}");
        self.git(
            repo,
            &["worktree", "add", "-q", "-b", &branch, p.to_str().unwrap()],
        );
        p
    }

    /// An old `node_modules` with one file in `owner`.
    fn build(&self, owner: &Path) -> PathBuf {
        let nm = owner.join("node_modules");
        fs::create_dir_all(nm.join("pkg")).unwrap();
        fs::write(nm.join("pkg/index.js"), "x".repeat(10_000)).unwrap();
        old(&nm.join("pkg/index.js"));
        old(&nm.join("pkg"));
        old(&nm);
        nm
    }

    fn idle(&self, repo: &Path) {
        old(&repo.join(".git/logs/HEAD"));
        if let Ok(rd) = fs::read_dir(repo.join(".git/worktrees")) {
            for e in rd.flatten() {
                old(&e.path().join("logs/HEAD"));
            }
        }
    }

    fn env(&self, c: &mut Std) {
        let base = self.base();
        c.current_dir(&base)
            .env("HOME", base.join("home"))
            .env("JIG_STATE_DIR", base.join("state"))
            .env("JIG_CONFIG", base.join("config.toml"))
            .env("JIG_DATA_DIR", base.join("data"))
            .env("JIG_NOTIFY_LOG", self.notify_log())
            .env("GIT_CONFIG_GLOBAL", base.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", base.join("bin").display()),
            )
            .env_remove("JIG_CD_FILE");
    }

    fn jig(&self, free: &str) -> Command {
        let mut c = Std::new(assert_cmd::cargo::cargo_bin("jig"));
        self.env(&mut c);
        c.env("JIG_FAKE_FREE_BYTES", free);
        Command::from_std(c)
    }

    fn notify_log(&self) -> PathBuf {
        self.base().join("notifications.jsonl")
    }

    fn notifications(&self) -> Vec<Value> {
        fs::read_to_string(self.notify_log())
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// `jig --json guard run --once` with these free bytes; its actions.
    fn tick(&self, free: &str) -> Vec<Value> {
        let out = self
            .jig(free)
            .args(["--json", "guard", "run", "--once"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["actions"].as_array().unwrap().clone()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self
            .jig("100000000000")
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn gb(n: u64) -> String {
    (n * GB).to_string()
}

fn removes(actions: &[Value]) -> Vec<&Value> {
    actions.iter().filter(|a| a["action"] == "remove").collect()
}

#[test]
fn tick_under_warn_notifies_once() {
    let fx = Fx::new("");
    let a = fx.tick(&gb(15));
    assert!(a.iter().any(|a| a["action"] == "notify"), "{a:?}");
    assert_eq!(fx.notifications().len(), 1, "{:?}", fx.notifications());
    let a = fx.tick(&gb(15));
    assert!(!a.iter().any(|a| a["action"] == "notify"), "{a:?}");
    assert_eq!(
        fx.notifications().len(),
        1,
        "notified twice for one crossing"
    );
    // Above warn and back under it: a new crossing.
    fx.tick(&gb(25));
    fx.tick(&gb(15));
    assert_eq!(fx.notifications().len(), 2);
}

#[test]
fn tick_under_critical_frees_in_order_until_target() {
    let fx = Fx::new("");
    let repo = fx.repo("app");
    let nm = fx.build(&repo);
    let w1 = fx.wt(&repo, "one");
    let w2 = fx.wt(&repo, "two");
    fx.idle(&repo);
    // Sample 5 GB (critical); the build frees 7 GB (12 < target 30, re-read after it); the
    // first worktree brings it to 40 GB, so the second stays.
    let free = [5, 5, 12, 12, 12, 40, 40].map(gb).join(",");
    let a = fx.tick(&free);
    let r = removes(&a);
    assert_eq!(r.len(), 2, "{a:#?}");
    assert_eq!(r[0]["path"], nm.to_str().unwrap(), "build first: {a:#?}");
    assert_eq!(r[0]["result"], "removed");
    assert_eq!(r[0]["freed"].as_i64(), Some(7 * GB as i64));
    assert_eq!(r[1]["kind"], "worktree");
    assert_eq!(r[1]["result"], "removed");
    assert!(!nm.exists());
    assert_eq!(
        [w1.exists(), w2.exists()].iter().filter(|e| **e).count(),
        1,
        "stopped at the target with one worktree left"
    );
    // The removals are logged and announced with the real gain.
    let log = fs::read_to_string(fx.base().join("state/guard.log")).unwrap();
    assert_eq!(log.lines().filter(|l| l.contains("\"remove\"")).count(), 2);
    let n = fx.notifications();
    assert!(
        n.iter()
            .any(|n| n["body"].as_str().unwrap().contains("35.0 GB")),
        "{n:?}"
    );
}

#[test]
fn tick_never_touches_review() {
    let fx = Fx::new("");
    let repo = fx.repo("app");
    let dirty = fx.wt(&repo, "dirty");
    fs::write(dirty.join("notes.txt"), "unsaved").unwrap();
    fx.build(&dirty);
    fx.idle(&repo);
    let a = fx.tick(&gb(1));
    assert!(
        !removes(&a)
            .iter()
            .any(|r| r["path"] == dirty.to_str().unwrap()),
        "{a:#?}"
    );
    assert!(dirty.join("notes.txt").exists());
}

#[test]
fn notify_mode_never_acts() {
    let fx = Fx::new("mode = \"notify\"");
    let repo = fx.repo("app");
    let nm = fx.build(&repo);
    let wt = fx.wt(&repo, "merged");
    fx.idle(&repo);
    let a = fx.tick(&gb(1));
    let r = removes(&a);
    assert!(!r.is_empty(), "{a:#?}");
    assert!(r.iter().all(|r| r["result"] == "would remove"), "{a:#?}");
    assert!(nm.exists() && wt.exists());
    assert_eq!(fx.notifications().len(), 1, "{:?}", fx.notifications());
}

#[test]
fn paused_guard_does_nothing() {
    let fx = Fx::new("");
    let repo = fx.repo("app");
    let wt = fx.wt(&repo, "merged");
    fx.idle(&repo);
    let p = fx.json(&["guard", "pause", "1h"]);
    assert!(p["paused_until"].is_string(), "{p:#}");
    let a = fx.tick(&gb(1));
    assert!(a.is_empty(), "{a:#?}");
    assert!(wt.exists());
    assert!(fx.notifications().is_empty());
    assert!(fx.json(&["guard", "status"])["paused_until"].is_string());
    fx.json(&["guard", "resume"]);
    assert!(fx.json(&["guard", "status"])["paused_until"].is_null());
}

#[test]
fn second_guard_run_refuses_while_locked() {
    let fx = Fx::new("mode = \"notify\"\nsample_secs = 1");
    let mut c = Std::new(assert_cmd::cargo::cargo_bin("jig"));
    fx.env(&mut c);
    c.env("JIG_FAKE_FREE_BYTES", gb(100))
        .args(["guard", "run"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let mut child = c.spawn().unwrap();
    let status = fx.base().join("state/guard-status.json");
    let until = Instant::now() + Duration::from_secs(30);
    while !status.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = fx
        .jig(&gb(100))
        .args(["--json", "guard", "run", "--once"])
        .output()
        .unwrap();
    let running = fx.json(&["guard", "status"]);
    // The service form (no --once) exits 0, so launchd's KeepAlive doesn't restart it.
    let loop_out = fx.jig(&gb(100)).args(["guard", "run"]).output().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(status.exists(), "the first guard never ticked");
    assert_eq!(out.status.code(), Some(1));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["error"]["code"], "guard_running", "{v:#}");
    assert_eq!(running["running"], true, "{running:#}");
    assert_eq!(loop_out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&loop_out.stderr).contains("already running"));
}

#[cfg(target_os = "macos")]
const MANAGER: &str = "launchctl";
#[cfg(not(target_os = "macos"))]
const MANAGER: &str = "systemctl";

fn service_file(fx: &Fx) -> PathBuf {
    let home = fx.base().join("home");
    if cfg!(target_os = "macos") {
        home.join("Library/LaunchAgents/com.github.sneddonisaac.jig.guard.plist")
    } else {
        home.join(".config/systemd/user/jig-guard.service")
    }
}

fn manager_calls(fx: &Fx) -> String {
    fs::read_to_string(fx.base().join("manager.log")).unwrap_or_default()
}

#[test]
fn install_writes_plist_and_calls_launchctl() {
    let fx = Fx::new("");
    let log = fx.base().join("manager.log");
    fx.fake(MANAGER, &format!("echo \"$@\" >> '{}'", log.display()));
    let file = service_file(&fx);

    let d = fx.json(&["guard", "install", "--dry-run"]);
    assert_eq!(d["dry_run"], true, "{d:#}");
    assert!(!file.exists() && manager_calls(&fx).is_empty());

    let v = fx.json(&["guard", "install"]);
    assert_eq!(v["path"], file.to_str().unwrap(), "{v:#}");
    let text = fs::read_to_string(&file).unwrap();
    let calls = manager_calls(&fx);
    if cfg!(target_os = "macos") {
        for want in [
            "<key>RunAtLoad</key>",
            "<key>KeepAlive</key>",
            "<key>SuccessfulExit</key>",
            "<key>ThrottleInterval</key>",
            "<string>com.github.sneddonisaac.jig.guard</string>",
            "<string>guard</string>",
            "<string>run</string>",
        ] {
            assert!(text.contains(want), "{want} missing: {text}");
        }
        // SAFETY: getuid has no preconditions.
        let uid = unsafe { libc::getuid() };
        assert!(
            calls.contains(&format!("bootstrap gui/{uid} {}", file.display())),
            "{calls}"
        );
    } else {
        assert!(text.contains("guard run"), "{text}");
        assert!(
            calls.contains("--user enable --now jig-guard.service"),
            "{calls}"
        );
    }
    assert_eq!(fx.json(&["guard", "status"])["installed"], true);
}

#[test]
fn uninstall_removes_it() {
    let fx = Fx::new("");
    let log = fx.base().join("manager.log");
    fx.fake(MANAGER, &format!("echo \"$@\" >> '{}'", log.display()));
    fx.json(&["guard", "install"]);
    let file = service_file(&fx);
    assert!(file.exists());
    let v = fx.json(&["guard", "uninstall"]);
    assert_eq!(v["removed"], true, "{v:#}");
    assert!(!file.exists());
    let calls = manager_calls(&fx);
    if cfg!(target_os = "macos") {
        assert!(calls.contains("bootout"), "{calls}");
    } else {
        assert!(calls.contains("disable --now"), "{calls}");
    }
    assert_eq!(fx.json(&["guard", "status"])["installed"], false);
}

#[test]
fn status_json_is_one_document() {
    let fx = Fx::new("");
    fx.tick(&gb(100));
    let out = fx
        .jig(&gb(100))
        .args(["--json", "guard", "status"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).expect("one JSON document");
    assert_eq!(v["running"], false);
    assert_eq!(v["budgets"]["disk_warn_gb"], 20);
    assert!(v["last_tick"].is_string(), "{v:#}");
}

#[test]
fn guard_keys_are_global_only() {
    let fx = Fx::new("");
    let repo = fx.repo("app");
    fs::write(repo.join("jig.toml"), "[guard]\nmode = \"notify\"\n").unwrap();
    let out = fx
        .jig(&gb(100))
        .current_dir(&repo)
        .args(["--json", "guard", "status"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["budgets"]["mode"], "auto", "{v:#}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("guard.mode"));
}

#[cfg(target_os = "macos")]
#[test]
fn install_retries_a_refused_bootstrap() {
    let fx = Fx::new("");
    let log = fx.base().join("manager.log");
    let tries = fx.base().join("tries");
    // The first bootstrap fails, as launchd does right after a bootout.
    fx.fake(
        "launchctl",
        &format!(
            "echo \"$@\" >> '{log}'\ncase \"$1\" in bootstrap)\n  [ -f '{t}' ] && exit 0\n  touch '{t}'; echo 'Bootstrap failed: 5' >&2; exit 5;;\nesac",
            log = log.display(),
            t = tries.display()
        ),
    );
    fx.json(&["guard", "install"]);
    assert_eq!(manager_calls(&fx).matches("bootstrap").count(), 2);
}

/// `gh` records its calls.
fn gh_calls(fx: &Fx) -> usize {
    fs::read_to_string(fx.base().join("gh.log"))
        .unwrap_or_default()
        .lines()
        .count()
}

#[test]
fn ok_zone_scans_skip_gh() {
    let fx = Fx::new("");
    fx.fake(
        "gh",
        &format!(
            "echo x >> '{}'\necho '[]'",
            fx.base().join("gh.log").display()
        ),
    );
    let repo = fx.repo("app");
    fx.wt(&repo, "one");
    let a = fx.tick(&gb(100));
    assert!(a.iter().any(|a| a["action"] == "scan"), "{a:#?}");
    assert_eq!(gh_calls(&fx), 0, "gh asked while disk is fine");
    fx.tick(&gb(15));
    assert_eq!(gh_calls(&fx), 1, "space is short: PR states count");
}

#[test]
fn cool_downs_survive_a_restart() {
    let fx = Fx::new("mode = \"notify\"");
    let repo = fx.repo("app");
    fx.wt(&repo, "merged");
    fx.idle(&repo);
    assert!(!removes(&fx.tick(&gb(1))).is_empty());
    // A new process (as after a service restart) doesn't redo what it just did.
    let a = fx.tick(&gb(1));
    assert!(removes(&a).is_empty(), "{a:#?}");
}

#[cfg(target_os = "macos")]
/// A process this test started, stopped when dropped.
struct Spawned(u32);

#[cfg(target_os = "macos")]
impl Drop for Spawned {
    fn drop(&mut self) {
        if alive(self.0) {
            // SAFETY: kill(2) on a pid this test started.
            unsafe { libc::kill(self.0 as i32, libc::SIGKILL) };
        }
    }
}

#[cfg(target_os = "macos")]
fn alive(pid: u32) -> bool {
    Std::new("/bin/ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .is_ok_and(|o| {
            let s = String::from_utf8_lossy(&o.stdout);
            !s.trim().is_empty() && !s.trim().starts_with('Z')
        })
}

#[cfg(target_os = "macos")]
/// A fake `node` (`sleep` under that name) running in `dir`, orphaned.
fn orphan_node(fx: &Fx, dir: &Path) -> Spawned {
    let node = fx.base().join("node");
    if !node.exists() {
        // A symlink: a renamed copy would be killed by macOS code signing.
        std::os::unix::fs::symlink("/bin/sleep", &node).unwrap();
    }
    let out = Std::new("/bin/sh")
        .args(["-c", r#""$0" 300 >/dev/null 2>&1 & echo $!"#])
        .arg(&node)
        .current_dir(dir)
        .output()
        .unwrap();
    Spawned(String::from_utf8_lossy(&out.stdout).trim().parse().unwrap())
}

// On Linux an orphan is usually handed to a subreaper, not pid 1, so jig doesn't see it as orphaned.
#[cfg(target_os = "macos")]
#[test]
fn memory_critical_stops_one_orphan_per_tick() {
    let fx = Fx::new("");
    let repo = fx.repo("app");
    let a = orphan_node(&fx, &repo);
    let b = orphan_node(&fx, &repo);
    let tick = || {
        let out = fx
            .jig(&gb(100))
            .env("JIG_FAKE_MEMORY_PRESSURE", "critical")
            .args(["--json", "guard", "run", "--once"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        v["actions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|a| a["action"] == "stop")
            .cloned()
            .collect::<Vec<_>>()
    };
    let first = tick();
    assert_eq!(first.len(), 1, "{first:#?}");
    assert_eq!(first[0]["reason"], "memory_critical");
    assert_eq!(first[0]["result"], "stopped");
    let second = tick();
    assert_eq!(second.len(), 1, "{second:#?}");
    assert_ne!(first[0]["pid"], second[0]["pid"]);
    assert!(!alive(a.0) && !alive(b.0));
}
