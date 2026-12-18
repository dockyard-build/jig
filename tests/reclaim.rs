#![cfg(unix)]
//! `jig reclaim`: temp roots, real git, fake `gh` and `lsof` on PATH. Never touches real repos.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as Std;
use std::time::{Duration, Instant, SystemTime};

use assert_cmd::Command;
use serde_json::Value;

const OLD: &str = "2020-01-01T00:00:00Z";
/// A working lsof always lists the caller's own cwd.
const HEALTHY_LSOF: &str = r#"printf 'p1\nfcwd\nn%s\n' "$PWD""#;

fn old(p: &Path) {
    let t = SystemTime::now() - Duration::from_secs(90 * 86_400);
    fs::File::open(p).unwrap().set_modified(t).unwrap();
}

/// Back-date a dir and its immediate children (what build-folder age looks at).
fn old_tree(d: &Path) {
    for e in fs::read_dir(d).unwrap().flatten() {
        old(&e.path());
    }
    old(d);
}

struct Fx {
    tmp: tempfile::TempDir,
    root: PathBuf,
}

impl Fx {
    fn new() -> Fx {
        Fx::with_root("work dir")
    }

    fn with_root(name: &str) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let root = base.join(name);
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(base.join("bin")).unwrap();
        fs::write(base.join("gitconfig"), "").unwrap();
        let fx = Fx { tmp, root };
        fx.roots(&[&fx.root]);
        fx.fake("gh", "echo '[]'");
        fx.fake("lsof", HEALTHY_LSOF);
        fx
    }

    fn base(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    fn roots(&self, roots: &[&Path]) {
        let list: Vec<String> = roots
            .iter()
            .map(|r| format!("{:?}", r.to_str().unwrap()))
            .collect();
        fs::write(
            self.base().join("config.toml"),
            format!("[sys]\nscan_roots = [{}]\n", list.join(", ")),
        )
        .unwrap();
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

    /// A repo under the root with an old first commit; with a remote unless `remote` is false.
    fn repo(&self, name: &str, remote: bool, files: &[(&str, &str)]) -> PathBuf {
        let r = self.root.join(name);
        fs::create_dir_all(&r).unwrap();
        self.git(&r, &["init", "-q", "-b", "main"]);
        fs::write(
            r.join(".gitignore"),
            "node_modules\n.claude/\ntarget\n.env.local\n",
        )
        .unwrap();
        for (f, body) in files {
            let p = r.join(f);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        self.git(&r, &["add", "-A"]);
        self.git(&r, &["commit", "-q", "-m", "init"]);
        if remote {
            let bare = self.base().join("remotes").join(format!("{name}.git"));
            fs::create_dir_all(&bare).unwrap();
            self.git(&bare, &["init", "-q", "--bare", "-b", "main"]);
            self.git(&r, &["remote", "add", "origin", bare.to_str().unwrap()]);
            self.git(&r, &["push", "-q", "-u", "origin", "main"]);
            self.git(&r, &["remote", "set-head", "origin", "main"]);
        }
        r
    }

    /// A linked worktree at `<repo>/.claude/worktrees/<name>` on a new branch.
    fn wt(&self, repo: &Path, name: &str) -> PathBuf {
        let p = repo.join(".claude/worktrees").join(name);
        self.git(
            repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("wt-{}", name.replace(' ', "-")),
                p.to_str().unwrap(),
            ],
        );
        p
    }

    /// Make every checkout of `repo` look untouched for 90 days (reflogs back-dated).
    fn idle(&self, repo: &Path) {
        old(&repo.join(".git/logs/HEAD"));
        if let Ok(rd) = fs::read_dir(repo.join(".git/worktrees")) {
            for e in rd.flatten() {
                old(&e.path().join("logs/HEAD"));
            }
        }
    }

    fn jig(&self) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        let base = self.base();
        c.current_dir(&base)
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

    /// `jig --json reclaim <args>`, which must succeed.
    fn run(&self, args: &[&str]) -> Value {
        let out = self
            .jig()
            .args(["--json", "reclaim"])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn worktrees(&self, repo: &Path) -> String {
        self.git(repo, &["worktree", "list", "--porcelain"])
    }

    fn report(&self) -> Value {
        let out = self.jig().args(["--json", "reclaim"]).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }
}

fn items<'a>(r: &'a Value, kind: &str) -> Vec<&'a Value> {
    r["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|i| i["kind"] == kind)
        .collect()
}

fn item<'a>(r: &'a Value, path: &Path) -> &'a Value {
    r["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["path"] == path.to_str().unwrap())
        .unwrap_or_else(|| panic!("no item {}: {r:#}", path.display()))
}

/// Every path under `d` (git's lock-free reads leave the tree exactly as it was).
fn listing(d: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut stack = vec![d.to_path_buf()];
    while let Some(p) = stack.pop() {
        for e in fs::read_dir(&p).unwrap().flatten() {
            let path = e.path();
            if e.file_type().unwrap().is_dir() {
                stack.push(path.clone());
            }
            out.push(path);
        }
    }
    out.sort();
    out
}

#[test]
fn reclaim_reports_classes_without_deleting() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[("src/a.txt", "a")]);
    let merged = fx.wt(&repo, "merged");
    let dirty = fx.wt(&repo, "dirty");
    fs::write(dirty.join("notes.txt"), "unsaved").unwrap();
    let lonely = fx.repo("lonely", false, &[("x", "x")]);
    let nowhere = fx.wt(&lonely, "nowhere");
    fx.idle(&repo);
    fx.idle(&lonely);

    let before = listing(&fx.root);
    let r = fx.report();
    assert_eq!(listing(&fx.root), before, "the scan changed files");

    assert_eq!(r["repos"], 2);
    let m = item(&r, &merged);
    assert_eq!(m["kind"], "worktree");
    assert_eq!(m["class"], "safe", "{m:#}");
    assert!(m["reason"].as_str().unwrap().contains("merged"));
    assert_eq!(m["branch"], "wt-merged");
    assert_eq!(m["repo"], repo.to_str().unwrap());
    assert!(m["last_commit"].as_u64().unwrap() > 0);
    let d = item(&r, &dirty);
    assert_eq!(d["class"], "review", "{d:#}");
    assert_eq!(d["dirty"], true);
    // Review Focus 1: no remote → push state unknown → never safe.
    let n = item(&r, &nowhere);
    assert_eq!(n["class"], "review", "{n:#}");
    assert!(n["unpushed"].is_null());

    // The human report names every class and says what it excludes.
    let out = fx.jig().arg("reclaim").output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("safe") && text.contains("review"), "{text}");
    assert!(text.contains("wt-merged"), "{text}");
    assert_eq!(listing(&fx.root), before);
}

#[test]
fn reclaim_marks_a_worktree_with_a_live_cwd_as_keep() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "busy");
    fx.idle(&repo);
    fx.fake(
        "lsof",
        &format!(
            "{HEALTHY_LSOF}; printf 'p42\\nfcwd\\nn{}/src\\n'",
            wt.display()
        ),
    );
    // Linux reads cwds from /proc, so a real process sits there too.
    fs::create_dir_all(wt.join("src")).unwrap();
    let mut child = Std::new("/bin/sleep")
        .arg("300")
        .current_dir(wt.join("src"))
        .spawn()
        .unwrap();
    let r = fx.report();
    child.kill().unwrap();
    child.wait().unwrap();
    let w = item(&r, &wt);
    assert_eq!(w["class"], "keep", "{w:#}");
    assert_eq!(w["in_use"], true);
}

#[test]
fn reclaim_survives_a_hanging_gh() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "merged");
    fx.idle(&repo);
    fx.fake("gh", "exec sleep 30");
    let t = Instant::now();
    let out = fx
        .jig()
        .env("JIG_GH_TIMEOUT_MS", "300")
        .args(["--json", "reclaim"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(t.elapsed() < Duration::from_secs(20), "{:?}", t.elapsed());
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    let w = item(&r, &wt);
    assert!(w["pr"].is_null());
    assert_eq!(w["class"], "safe", "{w:#}");
}

#[test]
fn reclaim_reads_pr_state_from_gh() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "feature");
    fs::write(wt.join("f.txt"), "f").unwrap();
    fx.git(&wt, &["add", "-A"]);
    fx.git(&wt, &["commit", "-q", "-m", "feature"]);
    fx.git(&wt, &["push", "-q", "-u", "origin", "wt-feature"]);
    fx.idle(&repo);
    // Pushed but not merged into main: review, until gh says the PR is closed.
    assert_eq!(item(&fx.report(), &wt)["class"], "review");
    fx.fake(
        "gh",
        r#"echo '[{"headRefName":"wt-feature","state":"CLOSED","headRefOid":"x"}]'"#,
    );
    let r = fx.report();
    let w = item(&r, &wt);
    assert_eq!(w["pr"], "closed");
    assert_eq!(w["class"], "safe", "{w:#}");
}

#[test]
fn reclaim_handles_spaces_and_symlinked_root() {
    let fx = Fx::with_root("real work");
    let link = fx.base().join("link");
    std::os::unix::fs::symlink(&fx.root, &link).unwrap();
    fx.roots(&[&link, &fx.root]); // the same tree twice, once through a symlink
    let repo = fx.repo("my repo", true, &[("package.json", "{}")]);
    let wt = fx.wt(&repo, "wt one");
    for d in [&repo, &wt] {
        fs::create_dir_all(d.join("node_modules/pkg")).unwrap();
        fs::write(d.join("node_modules/pkg/index.js"), "x").unwrap();
    }
    fx.idle(&repo);

    let r = fx.report();
    assert_eq!(r["repos"], 1, "{r:#}");
    let wts = items(&r, "worktree");
    assert_eq!(wts.len(), 1, "{r:#}");
    assert_eq!(wts[0]["path"], wt.to_str().unwrap());
    assert_eq!(wts[0]["repo"], repo.to_str().unwrap());
    let builds = items(&r, "build");
    assert_eq!(builds.len(), 2, "{r:#}");
    // The nested worktree owns its own node_modules; the main checkout owns the other.
    assert_eq!(
        item(&r, &wt.join("node_modules"))["owner"],
        wt.to_str().unwrap()
    );
    assert_eq!(
        item(&r, &repo.join("node_modules"))["owner"],
        repo.to_str().unwrap()
    );
}

#[test]
fn tracked_dist_is_not_build_output() {
    let fx = Fx::new();
    let repo = fx.repo(
        "lib",
        true,
        &[
            ("dist/index.js", "shipped"),
            ("Cargo.toml", ""),
            ("package.json", "{}"),
        ],
    );
    fs::create_dir_all(repo.join("target/debug")).unwrap();
    fs::write(repo.join("target/debug/bin"), "x").unwrap();
    fs::create_dir_all(repo.join("pkg/dist")).unwrap(); // untracked but not ignored: source
    fs::write(repo.join("pkg/dist/a.js"), "x").unwrap();
    old_tree(&repo.join("target"));
    fx.idle(&repo);

    let r = fx.report();
    let paths: Vec<&str> = items(&r, "build")
        .iter()
        .map(|i| i["path"].as_str().unwrap())
        .collect();
    assert_eq!(paths, vec![repo.join("target").to_str().unwrap()], "{r:#}");
    assert_eq!(item(&r, &repo.join("target"))["class"], "safe");
}

#[test]
fn node_modules_in_pnpm_tree_is_shared() {
    let fx = Fx::new();
    let repo = fx.repo("web", true, &[("package.json", "{}")]);
    fs::create_dir_all(repo.join("node_modules/.pnpm/react@19/node_modules/react")).unwrap();
    fs::write(
        repo.join("node_modules/.pnpm/react@19/node_modules/react/index.js"),
        "x".repeat(10_000),
    )
    .unwrap();
    fs::create_dir_all(repo.join(".next/cache")).unwrap();
    fs::write(repo.join(".next/cache/a"), "x".repeat(10_000)).unwrap();
    fx.idle(&repo);

    let r = fx.report();
    let nm = item(&r, &repo.join("node_modules"));
    assert_eq!(nm["shared"], true, "{nm:#}");
    assert_eq!(nm["reclaimable"], 0);
    assert!(nm["size"].as_u64().unwrap() > 0);
    let next = item(&r, &repo.join(".next"));
    assert_eq!(next["shared"], false);
    assert_eq!(next["reclaimable"], next["size"]);
}

#[test]
fn ignored_env_not_in_main_is_review() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let differs = fx.wt(&repo, "differs");
    let same = fx.wt(&repo, "same");
    fs::write(differs.join(".env.local"), "SECRET=only-here").unwrap();
    fs::write(repo.join(".env.local"), "SECRET=main").unwrap();
    fs::write(same.join(".env.local"), "SECRET=main").unwrap();
    // main's .claude/ also holds every linked worktree: that must not count as a difference.
    for d in [&repo, &same, &differs] {
        fs::create_dir_all(d.join(".claude")).unwrap();
        fs::write(d.join(".claude/settings.local.json"), "{}").unwrap();
    }
    fx.idle(&repo);

    let r = fx.report();
    let d = item(&r, &differs);
    assert_eq!(d["class"], "review", "{d:#}");
    assert!(
        d["reason"].as_str().unwrap().contains(".env.local"),
        "{d:#}"
    );
    assert_eq!(item(&r, &same)["class"], "safe");
}

#[test]
fn stale_registrations_are_listed() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "gone");
    fs::remove_dir_all(&wt).unwrap();
    let r = fx.report();
    let s = items(&r, "stale_registration");
    assert_eq!(s.len(), 1, "{r:#}");
    assert_eq!(s[0]["path"], wt.to_str().unwrap());
}

#[test]
fn prunable_registration_with_a_live_directory_is_not_called_gone() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "broken");
    // Git marks it prunable (its gitdir file points nowhere) but the directory is still there.
    fs::remove_file(wt.join(".git")).unwrap();
    let r = fx.report();
    let s = items(&r, "stale_registration");
    assert_eq!(s.len(), 1, "{r:#}");
    let reason = s[0]["reason"].as_str().unwrap();
    assert!(!reason.contains("gone"), "{reason}");
    assert_eq!(s[0]["class"], "keep", "{r:#}");
}

#[test]
fn json_is_one_document() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    fx.wt(&repo, "a");
    let out = fx.jig().args(["--json", "reclaim"]).output().unwrap();
    assert!(out.status.success());
    let mut docs = serde_json::Deserializer::from_slice(&out.stdout).into_iter::<Value>();
    let doc = docs.next().unwrap().unwrap();
    assert!(docs.next().is_none(), "more than one JSON document");
    for k in [
        "roots",
        "idle_days",
        "repos",
        "seconds",
        "items",
        "findings",
    ] {
        assert!(doc.get(k).is_some(), "missing {k}: {doc:#}");
    }
    assert_eq!(doc["idle_days"], 14);
}

// Drives the scan through a fake lsof; Linux reads cwds from /proc.
#[cfg(target_os = "macos")]
#[test]
fn unknown_in_use_is_never_safe() {
    for lsof in [
        format!("{HEALTHY_LSOF}; exit 1"), // failed
        "true".to_string(),                // listed nothing, not even our own cwd
    ] {
        let fx = Fx::new();
        let repo = fx.repo("app", true, &[("package.json", "{}")]);
        let wt = fx.wt(&repo, "merged");
        fs::create_dir_all(repo.join(".next/cache")).unwrap();
        fs::write(repo.join(".next/cache/a"), "x").unwrap();
        old_tree(&repo.join(".next"));
        fx.idle(&repo);
        fx.fake("lsof", &lsof);
        let r = fx.report();
        assert_eq!(r["in_use_checked"], false, "{lsof}: {r:#}");
        for p in [wt.clone(), repo.join(".next")] {
            let i = item(&r, &p);
            assert_eq!(i["class"], "review", "{lsof}: {i:#}");
            assert!(
                i["reason"]
                    .as_str()
                    .unwrap()
                    .contains("in-use check unavailable"),
                "{i:#}"
            );
        }
    }
    let fx = Fx::new();
    fx.repo("app", true, &[]);
    assert_eq!(fx.report()["in_use_checked"], true);
}

#[test]
fn old_commit_with_a_fresh_checkout_is_keep() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "fresh");
    fx.idle(&repo);
    // The commit is from 2020, but the worktree was checked out just now (reflog is fresh).
    let reflog = fx.git(
        &wt,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "logs/HEAD",
        ],
    );
    fs::File::open(reflog)
        .unwrap()
        .set_modified(SystemTime::now())
        .unwrap();
    let w = fx.report();
    let w = item(&w, &wt);
    assert_eq!(w["class"], "keep", "{w:#}");
}

fn action<'a>(v: &'a Value, path: &Path) -> &'a Value {
    v["actions"]
        .as_array()
        .unwrap_or_else(|| panic!("no actions: {v:#}"))
        .iter()
        .find(|a| a["path"] == path.to_str().unwrap())
        .unwrap_or_else(|| panic!("no action for {}: {v:#}", path.display()))
}

#[test]
fn apply_removes_safe_worktree_with_git_and_prunes() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "merged");
    fx.idle(&repo);
    let v = fx.run(&["--apply"]);
    assert_eq!(action(&v, &wt)["result"], "removed", "{v:#}");
    assert!(!wt.exists());
    assert!(!fx.worktrees(&repo).contains("wt-merged"));
    assert!(!repo.join(".git/worktrees/merged").exists(), "not pruned");
    // The branch is kept.
    assert_eq!(
        fx.git(&repo, &["branch", "--list", "wt-merged"]),
        "wt-merged"
    );
    assert!(v["freed_bytes"].is_i64(), "{v:#}");
}

#[test]
fn apply_never_touches_review_without_force() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let dirty = fx.wt(&repo, "dirty");
    fs::write(dirty.join("notes.txt"), "unsaved").unwrap();
    let ahead = fx.wt(&repo, "ahead");
    fs::write(ahead.join("f.txt"), "f").unwrap();
    fx.git(&ahead, &["add", "-A"]);
    fx.git(&ahead, &["commit", "-q", "-m", "local only"]);
    fx.idle(&repo);
    let v = fx.run(&["--apply"]);
    assert!(dirty.join("notes.txt").exists() && ahead.join("f.txt").exists());
    assert!(fx.worktrees(&repo).contains("wt-dirty"), "{v:#}");
}

#[test]
fn force_allows_one_named_review_item_only() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let a = fx.wt(&repo, "a");
    let b = fx.wt(&repo, "b");
    for w in [&a, &b] {
        fs::write(w.join("notes.txt"), "unsaved").unwrap();
    }
    fx.idle(&repo);
    let v = fx.run(&["--apply", "--force", a.to_str().unwrap()]);
    assert_eq!(action(&v, &a)["result"], "removed", "{v:#}");
    assert!(!a.exists());
    assert!(b.join("notes.txt").exists());
    // A --force path that is not in the report is a usage error, not a silent no-op.
    let out = fx
        .jig()
        .args(["--json", "reclaim", "--apply", "--force"])
        .arg(fx.root.join("nope"))
        .output()
        .unwrap();
    assert_eq!(
        out.status.code(),
        Some(2),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(b.exists());
}

// Drives the scan through a fake lsof; Linux reads cwds from /proc.
#[cfg(target_os = "macos")]
#[test]
fn forced_worktree_is_refused_when_in_use_is_unknown() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "merged");
    fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
    fs::write(repo.join("node_modules/pkg/a.js"), "x").unwrap();
    old_tree(&repo.join("node_modules"));
    fx.idle(&repo);
    fx.fake("lsof", "exit 1");
    let nm = repo.join("node_modules");
    let v = fx.run(&[
        "--apply",
        "--force",
        wt.to_str().unwrap(),
        "--force",
        nm.to_str().unwrap(),
    ]);
    // Without a terminal to confirm on, neither a worktree nor a build folder goes.
    for p in [&wt, &nm] {
        let a = action(&v, p);
        assert!(
            a["result"].as_str().unwrap().starts_with("skipped"),
            "{a:#}"
        );
        assert!(p.exists());
    }
}

// Drives the scan through a fake lsof; Linux reads cwds from /proc.
#[cfg(target_os = "macos")]
#[test]
fn worktree_dirtied_after_the_scan_is_refused_and_logged() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "merged");
    fx.idle(&repo);
    // lsof runs once in the scan, then again when apply starts: dirty the worktree in between.
    let count = fx.base().join("lsof-calls");
    fx.fake(
        "lsof",
        &format!(
            "n=$(cat '{c}' 2>/dev/null || echo 0); n=$((n+1)); echo $n > '{c}'\n\
             [ \"$n\" = 2 ] && echo late > '{w}/late.txt'\n{HEALTHY_LSOF}",
            c = count.display(),
            w = wt.display()
        ),
    );
    let v = fx.run(&["--apply"]);
    let a = action(&v, &wt);
    assert!(
        a["result"]
            .as_str()
            .unwrap()
            .starts_with("skipped: now review"),
        "{a:#}"
    );
    assert!(wt.join("late.txt").exists());
    let log = fs::read_to_string(fx.base().join("state/reclaim.log")).unwrap();
    assert!(log.contains("now review"), "{log}");
}

#[test]
fn worktree_outside_the_roots_needs_force() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let outside = fx.base().join("elsewhere");
    fx.git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "wt-out",
            outside.to_str().unwrap(),
        ],
    );
    fx.idle(&repo);
    let v = fx.run(&["--apply"]);
    let a = action(&v, &outside);
    assert!(
        a["result"]
            .as_str()
            .unwrap()
            .contains("outside the scan roots"),
        "{a:#}"
    );
    assert!(outside.exists());
    let v = fx.run(&["--apply", "--force", outside.to_str().unwrap()]);
    assert_eq!(action(&v, &outside)["result"], "removed", "{v:#}");
}

#[test]
fn apply_deletes_build_folder_not_source() {
    let fx = Fx::new();
    let outside = fx.base().join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious"), "keep").unwrap();
    let repo = fx.repo("app", true, &[("package.json", "{}"), ("src/a.txt", "a")]);
    let nm = repo.join("node_modules");
    fs::create_dir_all(nm.join("pkg")).unwrap();
    fs::write(nm.join("pkg/index.js"), "x".repeat(10_000)).unwrap();
    std::os::unix::fs::symlink(&outside, nm.join("pkg/link")).unwrap();
    // A symlinked node_modules elsewhere is never followed.
    fs::create_dir_all(repo.join("web")).unwrap();
    std::os::unix::fs::symlink(&outside, repo.join("web/node_modules")).unwrap();
    old_tree(&nm.join("pkg"));
    old_tree(&nm);
    fx.idle(&repo);
    let v = fx.run(&["--apply", "--only", "builds"]);
    assert_eq!(action(&v, &nm)["result"], "removed", "{v:#}");
    assert!(!nm.exists());
    assert!(repo.join("src/a.txt").exists() && repo.join("package.json").exists());
    assert_eq!(
        fs::read_to_string(outside.join("precious")).unwrap(),
        "keep"
    );
    assert!(repo.join("web/node_modules").symlink_metadata().is_ok());
}

#[test]
fn dry_run_is_default_and_changes_nothing() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "merged");
    fx.idle(&repo);
    let before = listing(&fx.root);
    let v = fx.run(&[]);
    assert!(v.get("actions").is_none(), "{v:#}");
    fx.run(&["--force", wt.to_str().unwrap()]);
    let v = fx.run(&["--apply", "--dry-run"]);
    assert_eq!(action(&v, &wt)["result"], "would remove", "{v:#}");
    assert_eq!(listing(&fx.root), before);
    assert!(!fx.base().join("state/reclaim.log").exists());
}

#[test]
fn stale_registration_is_pruned() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "gone");
    fs::remove_dir_all(&wt).unwrap();
    let v = fx.run(&["--apply"]);
    assert_eq!(action(&v, &wt)["result"], "removed", "{v:#}");
    assert!(!fx.worktrees(&repo).contains("wt-gone"));
}

#[test]
fn log_records_each_action() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "merged");
    fx.idle(&repo);
    fx.run(&["--apply"]);
    let log = fs::read_to_string(fx.base().join("state/reclaim.log")).unwrap();
    let lines: Vec<Value> = log
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let l = lines
        .iter()
        .find(|l| l["path"] == wt.to_str().unwrap())
        .unwrap_or_else(|| panic!("{log}"));
    assert_eq!(l["result"], "removed");
    assert_eq!(l["kind"], "worktree");
    assert_eq!(l["branch"], "wt-merged");
    assert!(
        l["estimate"].is_u64() && l["freed"].is_i64() && l["time"].is_string(),
        "{l:#}"
    );
}

#[test]
fn reclaim_log_rotates_past_5_mb() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "gone");
    fs::remove_dir_all(&wt).unwrap();
    let state = fx.base().join("state");
    fs::create_dir_all(&state).unwrap();
    let big = "{}\n".repeat(3 << 20);
    fs::write(state.join("reclaim.log"), &big).unwrap();
    fx.run(&["--apply"]);
    assert_eq!(
        fs::read_to_string(state.join("reclaim.log.1")).unwrap(),
        big
    );
    let log = fs::read_to_string(state.join("reclaim.log")).unwrap();
    assert_eq!(log.lines().count(), 1, "{log}");
}

#[test]
fn reclaim_log_prints_it() {
    let fx = Fx::new();
    let repo = fx.repo("app", true, &[]);
    let wt = fx.wt(&repo, "merged");
    fx.idle(&repo);
    let v = fx.run(&["log"]);
    assert_eq!(v, serde_json::json!([]));
    fx.run(&["--apply"]);
    let v = fx.run(&["log"]);
    assert!(
        v.as_array()
            .unwrap()
            .iter()
            .any(|l| l["path"] == wt.to_str().unwrap()),
        "{v:#}"
    );
    let out = fx.jig().args(["reclaim", "log"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("wt-merged"));
}
