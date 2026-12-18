#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use assert_cmd::Command;
use serde_json::{Value, json};

struct Fx {
    tmp: tempfile::TempDir,
    scan: PathBuf,
}

fn old(p: &Path) {
    let t = SystemTime::now() - Duration::from_secs(90 * 86_400);
    fs::File::open(p).unwrap().set_modified(t).unwrap();
}

impl Fx {
    fn new() -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let scan = tmp.path().canonicalize().unwrap().join("code");
        fs::create_dir_all(&scan).unwrap();
        // A working lsof lists the caller's own cwd (the reclaim engine's in-use check).
        let bin = tmp.path().join("bin");
        fs::create_dir_all(&bin).unwrap();
        fs::write(
            bin.join("lsof"),
            "#!/bin/sh\nprintf 'p1\\nfcwd\\nn%s\\n' \"$PWD\"\n",
        )
        .unwrap();
        fs::set_permissions(bin.join("lsof"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(
            tmp.path().join("config.toml"),
            format!("[sys]\nscan_roots = [{:?}]\n", scan.to_str().unwrap()),
        )
        .unwrap();
        Fx { tmp, scan }
    }

    /// `rel` with a package inside, optionally aged past stale_days.
    fn dir(&self, rel: &str, stale: bool) -> PathBuf {
        let d = self.scan.join(rel);
        fs::create_dir_all(d.join("pkg")).unwrap();
        fs::write(d.join("pkg/f"), "12345").unwrap();
        if stale {
            old(&d.join("pkg/f"));
            old(&d.join("pkg"));
            old(&d);
        }
        d
    }

    /// `rel` as a git repo (no commits) ignoring `target`: build output is only ever looked for
    /// inside a repo.
    fn repo(&self, rel: &str) {
        let d = self.scan.join(rel);
        fs::create_dir_all(&d).unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(&d)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        fs::write(d.join(".gitignore"), "target\n").unwrap();
    }

    fn state(&self) -> PathBuf {
        self.tmp.path().join("state")
    }

    fn jig(&self) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        c.current_dir(self.tmp.path().canonicalize().unwrap())
            .env("JIG_STATE_DIR", self.state())
            .env("JIG_CONFIG", self.tmp.path().join("config.toml"))
            .env("JIG_DATA_DIR", self.tmp.path().join("data"))
            .env("JIG_FAKE_FREE_BYTES", "1000000")
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin", self.tmp.path().join("bin").display()),
            )
            .env_remove("JIG_CD_FILE");
        c
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.jig().arg("--json").args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// Stale clutter the scan should find, plus things it must ignore.
    fn clutter(&self) -> (PathBuf, PathBuf) {
        for r in ["a", "r", "b", "d"] {
            self.repo(r);
        }
        let stale = self.dir("a/node_modules", true);
        fs::write(self.scan.join("a/package.json"), "").unwrap();
        let rust = self.dir("r/target", true);
        fs::write(self.scan.join("r/Cargo.toml"), "").unwrap();
        self.dir("b/node_modules", false); // fresh
        fs::write(self.scan.join("b/package.json"), "").unwrap();
        self.dir("g/node_modules", true); // not in a repo: a global install
        self.dir("c/target", true); // not in a repo
        let real = self.dir("elsewhere", true);
        fs::create_dir_all(self.scan.join("d")).unwrap();
        std::os::unix::fs::symlink(&real, self.scan.join("d/node_modules")).unwrap();
        (stale, rust)
    }
}

/// Numbers to 0, paths relative to `root`, machine-dependent sections blanked.
fn shape(v: &Value, root: &str) -> Value {
    match v {
        Value::Number(_) => json!(0),
        Value::String(s) => json!(s.replace(root, "<root>")),
        Value::Array(a) => Value::Array(a.iter().map(|x| shape(x, root)).collect()),
        Value::Object(o) => {
            Value::Object(o.iter().map(|(k, x)| (k.clone(), shape(x, root))).collect())
        }
        x => x.clone(),
    }
}

#[test]
fn sys_json_shape() {
    let fx = Fx::new();
    fx.clutter();
    let mut v = fx.json(&["sys"]);
    for k in ["disks", "top_cpu", "top_memory", "docker"] {
        assert!(v[k].is_array() || v[k].is_null(), "{k}");
        v[k] = json!("<machine>");
    }
    assert!(v["memory"]["total"].as_u64().unwrap() > 0);
    assert!(v["cpu"]["count"].as_u64().unwrap() > 0);
    v["memory"] = shape(&v["memory"], "");
    v["cpu"] = shape(&v["cpu"], "");
    let root = fx.tmp.path().canonicalize().unwrap();
    insta::assert_json_snapshot!(shape(&v, root.to_str().unwrap()));
}

#[test]
fn clean_removes_only_scanned_stale_dirs() {
    let fx = Fx::new();
    let (stale, rust) = fx.clutter();
    // dry-run and non-TTY without --yes remove nothing
    let v = fx.json(&["sys", "clean", "--dry-run"]);
    assert_eq!(v["would_remove"].as_array().unwrap().len(), 2);
    assert!(stale.exists() && rust.exists());
    let out = fx.jig().args(["--json", "sys", "clean"]).output().unwrap();
    assert!(!out.status.success());
    let e: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(e["error"]["code"], "confirmation_required");
    assert!(stale.exists());

    let v = fx.json(&["sys", "clean", "--yes", "--kind", "node_modules"]);
    assert_eq!(v["removed"].as_array().unwrap().len(), 1);
    assert!(!stale.exists() && rust.exists());

    let bytes = fx.json(&["sys", "clean", "--dry-run"])["bytes"].clone();
    assert!(bytes.as_u64().unwrap() > 0);
    let v = fx.json(&["sys", "clean", "--yes"]);
    assert_eq!(v["estimate"], bytes);
    assert_eq!(v["freed_bytes"], 0); // free space (faked) did not change
    assert!(!rust.exists());
    for keep in [
        "b/node_modules",
        "g/node_modules",
        "c/target",
        "elsewhere",
        "d/node_modules",
    ] {
        assert!(fx.scan.join(keep).exists(), "{keep}");
    }
    assert!(fx.scan.join("elsewhere/pkg/f").exists());
}

#[test]
fn clean_drops_orphan_worktrees_and_dead_agents_only() {
    let fx = Fx::new();
    let state = fx.state();
    let agents_dir = state.join("agents/abc");
    fs::create_dir_all(&agents_dir).unwrap();
    let present = fx.tmp.path().join("present");
    fs::create_dir(&present).unwrap();
    let key = fx.tmp.path().join("repo/.git").display().to_string();
    let wt = |p: &Path| json!({"path": p, "branch": "b", "created_at": "x", "from": "main"});
    fs::write(
        state.join("worktrees.json"),
        json!({ key.clone(): {"gone": wt(&fx.tmp.path().join("missing")), "here": wt(&present)} })
            .to_string(),
    )
    .unwrap();
    fs::write(
        state.join("ports.json"),
        json!([{"trust_key": key, "worktree": "gone", "index": 0}, {"trust_key": key, "worktree": "here", "index": 1}]).to_string(),
    )
    .unwrap();
    let agent = |name: &str, pid: Value| {
        json!({"agent": "x", "mode": "auto", "branch": "b", "worktree": present, "session": null,
            "pid": pid, "log": agents_dir.join(format!("{name}.log")), "created_at": "x", "task": "t", "from": "main"})
    };
    fs::write(agents_dir.join("dead.log"), "log").unwrap();
    fs::write(agents_dir.join("dead.exit"), "1").unwrap();
    fs::write(
        state.join("agents.json"),
        json!({ key.clone(): {"dead": agent("dead", json!(null)), "alive": agent("alive", json!(std::process::id()))} }).to_string(),
    )
    .unwrap();

    let v = fx.json(&["sys"]);
    assert_eq!(v["orphan_worktrees"].as_array().unwrap().len(), 1);
    assert_eq!(v["dead_agents"].as_array().unwrap().len(), 1);
    assert_eq!(v["dead_agents"][0]["name"], "dead");

    fx.json(&["sys", "clean", "--dry-run"]);
    assert!(agents_dir.join("dead.log").exists());
    let v = fx.json(&["sys", "clean", "--yes"]);
    assert_eq!(v["removed"].as_array().unwrap().len(), 2);
    assert!(!agents_dir.join("dead.log").exists() && !agents_dir.join("dead.exit").exists());
    assert!(present.exists());
    let w: Value =
        serde_json::from_str(&fs::read_to_string(state.join("worktrees.json")).unwrap()).unwrap();
    assert!(w[&key].get("gone").is_none() && w[&key].get("here").is_some());
    let a: Value =
        serde_json::from_str(&fs::read_to_string(state.join("agents.json")).unwrap()).unwrap();
    assert!(a[&key].get("dead").is_none() && a[&key].get("alive").is_some());
    let p: Value =
        serde_json::from_str(&fs::read_to_string(state.join("ports.json")).unwrap()).unwrap();
    assert_eq!(p.as_array().unwrap().len(), 1);
}

#[test]
fn watch_needs_a_tty() {
    let fx = Fx::new();
    let out = fx
        .jig()
        .args(["--json", "sys", "--watch"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    let e: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(e["error"]["code"], "not_a_tty");
}

#[test]
fn clean_never_touches_symlink_targets() {
    let fx = Fx::new();
    let outside = fx.tmp.path().join("outside");
    fs::create_dir_all(outside.join("deep")).unwrap();
    fs::write(outside.join("precious"), "keep").unwrap();
    fs::write(outside.join("deep/precious"), "keep").unwrap();
    fx.repo("a");
    fx.repo("r");
    let nm = fx.dir("a/node_modules", true);
    fs::write(fx.scan.join("a/package.json"), "").unwrap();
    let tg = fx.dir("r/target", true);
    fs::write(fx.scan.join("r/Cargo.toml"), "").unwrap();
    std::os::unix::fs::symlink(&outside, nm.join("pkg/link")).unwrap();
    std::os::unix::fs::symlink(outside.join("deep"), tg.join("pkg/sub")).unwrap();
    // A symlink child would itself be fresh, so they sit one level down; re-age what they touched.
    for d in [&nm, &tg] {
        old(&d.join("pkg"));
        old(d);
    }
    let v = fx.json(&["sys", "clean", "--yes"]);
    assert_eq!(v["removed"].as_array().unwrap().len(), 2, "{v}");
    assert!(!nm.exists() && !tg.exists());
    assert_eq!(
        fs::read_to_string(outside.join("precious")).unwrap(),
        "keep"
    );
    assert_eq!(
        fs::read_to_string(outside.join("deep/precious")).unwrap(),
        "keep"
    );
}

#[test]
fn sys_clean_uses_reclaim_engine() {
    let fx = Fx::new();
    let (stale, _) = fx.clutter();
    // The engine never deletes git-tracked output, and logs what it removed.
    let v = fx.json(&["sys", "clean", "--yes", "--kind", "node_modules"]);
    assert_eq!(v["removed"][0]["path"], stale.to_str().unwrap(), "{v}");
    let log = fs::read_to_string(fx.state().join("reclaim.log")).unwrap();
    assert!(
        log.contains("a/node_modules") && log.contains("\"removed\""),
        "{log}"
    );
}

#[test]
fn sys_clean_reports_the_measured_free_space_change() {
    let fx = Fx::new();
    fx.clutter();
    // Free bytes before the run, before the item, after the item, after the run.
    let out = fx
        .jig()
        .env("JIG_FAKE_FREE_BYTES", "1000,1000,5000")
        .args(["--json", "sys", "clean", "--yes", "--kind", "target"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["freed_bytes"], 4000, "{v}");
    assert!(v["estimate"].as_u64().unwrap() > 0);
}

#[test]
fn sys_overview_stays_within_its_budget() {
    let fx = Fx::new();
    fx.clutter();
    let du = fx.tmp.path().join("bin/du");
    fs::write(&du, "#!/bin/sh\nexec sleep 30\n").unwrap();
    fs::set_permissions(&du, fs::Permissions::from_mode(0o755)).unwrap();
    let t = std::time::Instant::now();
    let v = fx.json(&["sys"]);
    assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
    assert_eq!(v["clutter"]["partial"], true, "{v}");
}
