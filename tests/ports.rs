#![cfg(unix)] // shells out to perl and kill

use std::fs;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command as Std, Stdio};

use assert_cmd::Command;
use serde_json::Value;

fn git(dir: &Path, args: &[&str]) {
    let out = Std::new("git")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}");
}

struct Fx {
    tmp: tempfile::TempDir,
    repo: PathBuf,
}

impl Fx {
    /// A repo with one commit and a config giving ports `base` / `size`.
    fn new(base: u32, size: u32) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("proj");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        fs::write(
            tmp.path().join("config.toml"),
            format!("[ports]\nbase = {base}\nblock_size = {size}\n"),
        )
        .unwrap();
        Fx { tmp, repo }
    }

    fn jig(&self) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        c.current_dir(&self.repo)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("JIG_STATE_DIR", self.tmp.path().join("state"))
            .env("JIG_CONFIG", self.tmp.path().join("config.toml"))
            .env("JIG_DATA_DIR", self.tmp.path().join("data"))
            .env_remove("JIG_CD_FILE");
        c
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.jig().args(args).arg("--json").output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn base_of(&self, v: &Value) -> u64 {
        v["base"].as_u64().unwrap()
    }
}

struct Listening(Child);

impl Drop for Listening {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn have(cmd: &str, arg: &str) -> bool {
    Std::new(cmd)
        .arg(arg)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// A child process listening on `port`, started in `dir`. None (with a note) when perl or lsof is missing.
fn listen(port: u32, dir: &Path) -> Option<Listening> {
    if !have("perl", "-v") || !have("lsof", "-v") && !have("ss", "-V") {
        eprintln!("skipping: needs perl and lsof (or ss)");
        return None;
    }
    let script = format!(
        "use IO::Socket::INET; $|=1; my $s = IO::Socket::INET->new(Listen=>1, LocalAddr=>'127.0.0.1', LocalPort=>{port}, ReuseAddr=>1) or die; print qq(ready\\n); sleep 60;"
    );
    let mut child = Std::new("perl")
        .args(["-e", &script])
        .current_dir(dir)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    assert_eq!(line.trim(), "ready");
    Some(Listening(child))
}

fn alive(pid: u32) -> bool {
    Std::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[test]
fn blocks_are_lowest_free_and_stable() {
    let fx = Fx::new(27_000, 5);
    let main = fx.json(&["ports", "block"]);
    assert_eq!(main["index"], 0);
    assert_eq!(fx.base_of(&main), 27_000);
    assert_eq!(main["size"], 5);

    let a = fx.json(&["wt", "new", "a", "--no-setup"]);
    let b = fx.json(&["wt", "new", "b", "--no-setup"]);
    assert_eq!(a["ports"]["index"], 1);
    assert_eq!(a["ports"]["base"], 27_005);
    assert_eq!(b["ports"]["index"], 2);
    // Asking again never reallocates.
    assert_eq!(fx.json(&["ports", "block", "a"]), a["ports"]);
    assert_eq!(fx.json(&["ports", "block", "."]), main);
}

#[test]
fn rm_releases_the_index_for_reuse() {
    let fx = Fx::new(27_100, 5);
    fx.json(&["wt", "new", "a", "--no-setup"]);
    fx.json(&["wt", "new", "b", "--no-setup"]);
    fx.jig().args(["wt", "rm", "a"]).assert().success();
    let c = fx.json(&["wt", "new", "c", "--no-setup"]);
    assert_eq!(c["ports"]["index"], 0);
    let ls = fx.json(&["wt", "ls"]);
    let ports = ls["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|w| !w["ports"].is_null())
        .count();
    assert_eq!(ports, 2);
}

#[test]
fn ls_shows_the_range() {
    let fx = Fx::new(27_200, 10);
    fx.json(&["wt", "new", "a", "--no-setup"]);
    let out = fx.jig().args(["wt", "ls"]).output().unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("27200-27209"), "{text}");
}

#[test]
fn prune_releases_blocks() {
    let fx = Fx::new(27_300, 5);
    let a = fx.json(&["wt", "new", "a", "--no-setup"]);
    fs::remove_dir_all(a["path"].as_str().unwrap()).unwrap();
    fx.jig().args(["wt", "prune"]).assert().success();
    let c = fx.json(&["wt", "new", "c", "--no-setup"]);
    assert_eq!(c["ports"]["index"], 0);
}

#[test]
fn index_with_a_bound_port_is_skipped() {
    let fx = Fx::new(27_400, 10);
    let _held = TcpListener::bind(("127.0.0.1", 27_405)).unwrap();
    let b = fx.json(&["ports", "block"]);
    assert_eq!(b["index"], 1);
    assert_eq!(fx.base_of(&b), 27_410);
}

#[test]
fn free_without_yes_needs_confirmation_then_kills() {
    let fx = Fx::new(27_500, 10);
    let Some(child) = listen(27_505, &fx.repo) else {
        return;
    };
    let pid = child.0.id();

    let out = fx
        .jig()
        .args(["ports", "free", "27505", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["error"]["code"], "confirmation_required");
    assert!(alive(pid));

    let dry = fx.json(&["ports", "free", "27505", "--dry-run"]);
    assert_eq!(dry["would_kill"][0], pid);
    assert!(alive(pid));

    let done = fx.json(&["ports", "free", "27505", "--yes"]);
    assert_eq!(done["killed"][0], pid);
    drop(child); // reaps the zombie
    assert!(!alive(pid));
}

#[test]
fn free_with_nothing_listening_errors() {
    let fx = Fx::new(27_600, 10);
    let out = fx
        .jig()
        .args(["ports", "free", "27605", "--yes", "--json"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["error"]["code"], "no_listener");
}

#[test]
fn ports_lists_listeners_with_their_worktree() {
    let fx = Fx::new(27_700, 10);
    let Some(_child) = listen(27_702, &fx.repo) else {
        return;
    };
    let v = fx.json(&["ports"]);
    let row = v["listeners"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["port"] == 27_702)
        .unwrap_or_else(|| panic!("{v}"));
    assert_eq!(row["worktree"], ".");
    assert!(v["blocks"].is_array());
}

#[test]
fn index_with_a_wildcard_listener_is_skipped() {
    let fx = Fx::new(27_800, 10);
    let _held = TcpListener::bind(("0.0.0.0", 27_803)).unwrap();
    let b = fx.json(&["ports", "block"]);
    assert_eq!(b["index"], 1);
}

#[test]
fn block_past_the_last_port_is_rejected() {
    let fx = Fx::new(65_530, 10);
    let out = fx
        .jig()
        .args(["ports", "block", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["error"]["code"], "ports_exhausted");
}

#[test]
fn free_fails_instead_of_reporting_stopped_when_listeners_cant_be_read() {
    let fx = Fx::new(28_000, 10);
    let bin = fx.tmp.path().join("bin");
    fs::create_dir(&bin).unwrap();
    for p in ["git", "sh", "kill", "ps", "chmod"] {
        let out = Std::new("sh")
            .args(["-c", &format!("command -v {p}")])
            .output()
            .unwrap();
        let real = String::from_utf8(out.stdout).unwrap();
        std::os::unix::fs::symlink(real.trim(), bin.join(p)).unwrap();
    }
    let mut child = Std::new("sleep").arg("30").spawn().unwrap();
    let pid = child.id();
    // Lists `sleep` on the port once, then can't be run at all.
    let lsof = bin.join("lsof");
    fs::write(
        &lsof,
        format!(
            "#!/bin/sh\ncase \"$*\" in *LISTEN*) chmod -x \"$0\"; printf 'p{pid}\\ncsleep\\nn*:28005\\n' ;; esac\n"
        ),
    )
    .unwrap();
    fs::set_permissions(&lsof, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let out = fx
        .jig()
        .env("PATH", &bin)
        .args(["--json", "--yes", "ports", "free", "28005"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["error"]["code"], "kill_failed", "{v}");
    assert!(alive(pid));
    let _ = child.kill();
    let _ = child.wait();
}
