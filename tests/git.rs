#![cfg(unix)] // the fakes are sh scripts

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Std;

use assert_cmd::Command;
use serde_json::Value;

fn isolate(c: &mut Std) {
    c.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t");
}

fn git(dir: &Path, args: &[&str]) -> String {
    let mut c = Std::new("git");
    isolate(&mut c);
    let out = c
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn jig(dir: &Path) -> Command {
    let mut c = Command::cargo_bin("jig").unwrap();
    c.current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t");
    c
}

fn json(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn write(dir: &Path, file: &str, body: &str) {
    let p = dir.join(file);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

fn commit_file(dir: &Path, file: &str, body: &str) {
    write(dir, file, body);
    git(dir, &["add", "."]);
    git(dir, &["commit", "-q", "-m", &format!("edit {file}")]);
}

struct Fx {
    _tmp: tempfile::TempDir,
    origin: PathBuf,
    work: PathBuf,
}

/// A working repo on `main` with a bare `origin` it has pushed to.
fn fixture() -> Fx {
    let tmp = tempfile::tempdir().unwrap();
    let origin = tmp.path().join("origin.git");
    let work = tmp.path().join("work");
    fs::create_dir(&work).unwrap();
    git(
        tmp.path(),
        &["init", "-q", "--bare", origin.to_str().unwrap()],
    );
    git(&work, &["init", "-q"]);
    git(
        &work,
        &["remote", "add", "origin", origin.to_str().unwrap()],
    );
    commit_file(&work, "f.txt", "one\n");
    git(&work, &["push", "-q", "-u", "origin", "main"]);
    Fx {
        _tmp: tmp,
        origin,
        work,
    }
}

/// Clone origin, commit a file on main there and push it.
fn push_from_elsewhere(fx: &Fx, file: &str, body: &str) {
    let other = fx._tmp.path().join("other");
    if !other.exists() {
        git(
            fx._tmp.path(),
            &["clone", "-q", fx.origin.to_str().unwrap(), "other"],
        );
    } else {
        git(&other, &["pull", "-q"]);
    }
    commit_file(&other, file, body);
    git(&other, &["push", "-q", "origin", "main"]);
}

/// A bin dir with a fake `gh` (script body) and a symlink to the real git; PATH is only that dir.
fn fake_bin(gh_body: Option<&str>) -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let real = String::from_utf8(Std::new("which").arg("git").output().unwrap().stdout).unwrap();
    std::os::unix::fs::symlink(real.trim(), d.path().join("git")).unwrap();
    let log = d.path().join("gh.log");
    if let Some(body) = gh_body {
        let script = format!("#!/bin/sh\necho \"$@\" >> \"{}\"\n{body}\n", log.display());
        let p = d.path().join("gh");
        fs::write(&p, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    (d, log)
}

#[test]
fn status_groups_by_area() {
    let fx = fixture();
    commit_file(&fx.work, "src/a.rs", "a\n");
    write(&fx.work, "src/a.rs", "changed\n");
    write(&fx.work, "docs/new.md", "x\n");
    let out = jig(&fx.work).arg("status").output().unwrap();
    let s = String::from_utf8_lossy(&out.stdout);
    assert!(
        s.starts_with("main (base main), ahead 1, behind 0\n"),
        "{s}"
    );
    let src = s.find("\nsrc\n").unwrap();
    let docs = s.find("\ndocs\n").unwrap();
    assert!(docs < src, "areas sorted: {s}");
    assert!(s.contains("modified   src/a.rs"), "{s}");
    assert!(s.contains("untracked  docs/new.md"), "{s}");

    let clean = fixture();
    let out = jig(&clean.work).arg("status").output().unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("clean"));
}

#[test]
fn status_json_shape() {
    let fx = fixture();
    commit_file(&fx.work, "src/a.rs", "a\n");
    write(&fx.work, "src/a.rs", "changed\n");
    write(&fx.work, "top.txt", "x\n");
    let out = jig(&fx.work).args(["--json", "status"]).output().unwrap();
    insta::assert_json_snapshot!(json(&out));

    // No upstream: ahead/behind are null.
    git(&fx.work, &["switch", "-q", "-c", "topic"]);
    let out = jig(&fx.work).args(["--json", "status"]).output().unwrap();
    let v = json(&out);
    assert!(v["ahead"].is_null() && v["behind"].is_null());
    assert_eq!(v["branch"], "topic");
}

#[test]
fn save_commits_with_message() {
    let fx = fixture();
    write(&fx.work, "f.txt", "two\n");
    let out = jig(&fx.work)
        .args(["--json", "save", "feat: two"])
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(v["committed"], true);
    assert_eq!(v["message"], "feat: two");
    assert_eq!(v["files"], 1);
    let sha = v["sha"].as_str().unwrap();
    assert_eq!(git(&fx.work, &["rev-parse", "--short", "HEAD"]), sha);
    assert_eq!(git(&fx.work, &["log", "-1", "--format=%s"]), "feat: two");
}

#[test]
fn save_all_includes_untracked() {
    let fx = fixture();
    write(&fx.work, "f.txt", "two\n");
    write(&fx.work, "new.txt", "n\n");
    jig(&fx.work)
        .args(["save", "tracked only"])
        .assert()
        .success();
    assert_eq!(
        git(&fx.work, &["status", "--porcelain"]),
        "?? new.txt",
        "untracked stays out without --all"
    );
    jig(&fx.work)
        .args(["save", "--all", "with new"])
        .assert()
        .success();
    assert_eq!(git(&fx.work, &["status", "--porcelain"]), "");
}

#[test]
fn save_dry_run_commits_nothing() {
    let fx = fixture();
    write(&fx.work, "f.txt", "two\n");
    let out = jig(&fx.work)
        .args(["--json", "save", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["files"][0], "f.txt");
    assert_eq!(git(&fx.work, &["status", "--porcelain"]), "M f.txt");
}

#[test]
fn save_without_message_is_a_usage_error() {
    let fx = fixture();
    write(&fx.work, "f.txt", "two\n");
    let out = jig(&fx.work).arg("save").output().unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("save \"<message>\""), "{err}");
    assert_eq!(git(&fx.work, &["status", "--porcelain"]), "M f.txt");
}

#[test]
fn save_nothing_to_commit() {
    let fx = fixture();
    let out = jig(&fx.work)
        .args(["--json", "save", "x"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(json(&out), serde_json::json!({"committed": false}));
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing to commit"));
}

#[test]
fn sync_rebases_onto_updated_origin() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "feature"]);
    commit_file(&fx.work, "mine.txt", "m\n");
    push_from_elsewhere(&fx, "theirs.txt", "t\n");
    let out = jig(&fx.work).args(["--json", "sync"]).output().unwrap();
    assert_eq!(json(&out)["action"], "rebase");
    let log = git(&fx.work, &["log", "--format=%s"]);
    assert_eq!(log.lines().next(), Some("edit mine.txt"));
    assert!(log.contains("edit theirs.txt"), "{log}");
}

#[test]
fn sync_on_base_fast_forwards() {
    let fx = fixture();
    push_from_elsewhere(&fx, "theirs.txt", "t\n");
    jig(&fx.work).arg("sync").assert().success();
    assert!(fx.work.join("theirs.txt").exists());
}

#[test]
fn sync_conflict_leaves_rebase_in_progress() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "feature"]);
    commit_file(&fx.work, "f.txt", "mine\n");
    push_from_elsewhere(&fx, "f.txt", "theirs\n");
    let out = jig(&fx.work).args(["--json", "sync"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = json(&out);
    assert_eq!(v["error"]["code"], "rebase_conflict");
    assert_eq!(
        v["error"]["hint"],
        "resolve, then git rebase --continue (or --abort)"
    );
    assert!(fx.work.join(".git/rebase-merge").exists());
}

#[test]
fn sync_refuses_a_dirty_tree() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "feature"]);
    write(&fx.work, "f.txt", "dirty\n");
    let out = jig(&fx.work).args(["--json", "sync"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = json(&out);
    assert_eq!(v["error"]["code"], "dirty_tree");
    assert!(v["error"]["hint"].as_str().unwrap().contains("jig save"));
}

#[test]
fn pull_non_fast_forward() {
    let fx = fixture();
    commit_file(&fx.work, "local.txt", "l\n");
    push_from_elsewhere(&fx, "remote.txt", "r\n");
    let out = jig(&fx.work).args(["--json", "pull"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = json(&out);
    assert_eq!(v["error"]["code"], "not_fast_forward");
    assert_eq!(v["error"]["hint"], "jig sync");
}

#[test]
fn pull_fast_forwards() {
    let fx = fixture();
    push_from_elsewhere(&fx, "remote.txt", "r\n");
    jig(&fx.work).arg("pull").assert().success();
    assert!(fx.work.join("remote.txt").exists());
}

#[test]
fn branch_new_starts_from_base_or_ref() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "other"]);
    commit_file(&fx.work, "o.txt", "o\n");
    let out = jig(&fx.work)
        .args(["--json", "branch", "new", "feat/x"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["from"], "main");
    assert_eq!(git(&fx.work, &["branch", "--show-current"]), "feat/x");
    assert!(!fx.work.join("o.txt").exists(), "branched from main");

    jig(&fx.work)
        .args(["branch", "new", "y", "--from", "other"])
        .assert()
        .success();
    assert!(fx.work.join("o.txt").exists());
}

#[test]
fn branch_new_dry_run_creates_nothing() {
    let fx = fixture();
    let out = jig(&fx.work)
        .args(["--json", "branch", "new", "feat/z", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["would_create"], "feat/z");
    assert!(!branches(&fx.work).contains(&"feat/z".to_string()));
}

#[test]
fn branch_new_rejects_bad_names() {
    let fx = fixture();
    let out = jig(&fx.work)
        .args(["--json", "branch", "new", "bad name"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json(&out)["error"]["code"], "invalid_branch_name");
}

fn branches(dir: &Path) -> Vec<String> {
    git(
        dir,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .lines()
    .map(String::from)
    .collect()
}

/// `done` is merged into main, `wip` is not.
fn clean_fixture() -> Fx {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "done"]);
    commit_file(&fx.work, "d.txt", "d\n");
    git(&fx.work, &["switch", "-q", "main"]);
    git(
        &fx.work,
        &["merge", "-q", "--no-ff", "-m", "merge done", "done"],
    );
    git(&fx.work, &["switch", "-q", "-c", "wip"]);
    commit_file(&fx.work, "w.txt", "w\n");
    git(&fx.work, &["switch", "-q", "main"]);
    fx
}

#[test]
fn branch_clean_deletes_merged_and_keeps_the_rest() {
    let fx = clean_fixture();
    let (bin, _) = fake_bin(None);
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "--yes", "branch", "clean"])
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(v["deleted"], serde_json::json!(["done"]));
    assert_eq!(v["kept"], serde_json::json!(["wip"]));
    assert_eq!(branches(&fx.work), ["main", "wip"]);
}

#[test]
fn branch_clean_dry_run_deletes_nothing() {
    let fx = clean_fixture();
    let out = jig(&fx.work)
        .args(["--json", "branch", "clean", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["would_delete"], serde_json::json!(["done"]));
    assert_eq!(branches(&fx.work).len(), 3);
}

#[test]
fn branch_clean_needs_yes_without_a_tty() {
    let fx = clean_fixture();
    let out = jig(&fx.work)
        .args(["--json", "branch", "clean"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        json(&out)["error"]["hint"],
        "pass --yes (or --dry-run to preview)"
    );
    assert_eq!(branches(&fx.work).len(), 3);
}

#[test]
fn branch_clean_removes_squash_merged_branches_via_gh() {
    let fx = clean_fixture();
    let tip = git(&fx.work, &["rev-parse", "wip"]);
    let (bin, log) = fake_bin(Some(&format!(
        r#"case "$*" in *"--head wip"*) echo '[{{"number":4,"headRefOid":"{tip}"}}]';; *) echo '[]';; esac"#
    )));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "--yes", "branch", "clean"])
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(v["deleted"], serde_json::json!(["done", "wip"]));
    assert!(
        fs::read_to_string(log)
            .unwrap()
            .contains("pr list --state merged --head wip")
    );
}

#[test]
fn branch_clean_keeps_a_branch_whose_pr_head_differs() {
    let fx = clean_fixture();
    let (bin, _) = fake_bin(Some(
        r#"echo '[{"number":4,"headRefOid":"0000000000000000000000000000000000000000"}]'"#,
    ));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "--yes", "branch", "clean"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["kept"], serde_json::json!(["wip"]));
    assert!(branches(&fx.work).contains(&"wip".to_string()));
}

#[test]
fn branch_clean_skips_branches_without_own_commits() {
    let fx = fixture();
    git(&fx.work, &["branch", "fresh"]);
    let out = jig(&fx.work)
        .args(["--json", "branch", "clean", "--dry-run"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["would_delete"], serde_json::json!([]));
}

#[test]
fn save_refuses_unresolved_conflicts() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "feature"]);
    commit_file(&fx.work, "f.txt", "mine\n");
    git(&fx.work, &["switch", "-q", "main"]);
    commit_file(&fx.work, "f.txt", "main\n");
    let merge = Std::new("git")
        .args(["merge", "feature"])
        .current_dir(&fx.work)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(!merge.status.success());
    let out = jig(&fx.work)
        .args(["--json", "save", "m"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json(&out)["error"]["code"], "unresolved_conflicts");
}

#[test]
fn pull_reports_whether_anything_changed() {
    let fx = fixture();
    let out = jig(&fx.work).args(["--json", "pull"]).output().unwrap();
    assert_eq!(json(&out)["updated"], false);
    push_from_elsewhere(&fx, "r.txt", "r\n");
    let out = jig(&fx.work).args(["--json", "pull"]).output().unwrap();
    assert_eq!(json(&out)["updated"], true);
}

#[test]
fn sync_on_diverged_base_does_not_suggest_sync() {
    let fx = fixture();
    commit_file(&fx.work, "local.txt", "l\n");
    push_from_elsewhere(&fx, "remote.txt", "r\n");
    let out = jig(&fx.work).args(["--json", "sync"]).output().unwrap();
    let v = json(&out);
    assert_eq!(v["error"]["code"], "not_fast_forward");
    assert!(v["error"]["hint"].as_str().unwrap().contains("diverged"));
}

#[test]
fn branch_new_rejects_option_like_names_and_refs() {
    let fx = fixture();
    for args in [
        vec!["branch", "new", "@{-1}"],
        vec!["branch", "new", "-x"],
        vec!["branch", "new", "ok", "--from", "--orphan"],
    ] {
        let out = jig(&fx.work).arg("--json").args(&args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
    }
}

#[test]
fn ci_treats_cancelled_as_failed_and_accepts_pr_urls() {
    let fx = fixture();
    let (bin, log) = fake_bin(Some(
        r#"echo '[{"name":"build","state":"CANCELLED","link":"u"}]'"#,
    ));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "ci", "https://github.com/o/r/pull/12"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json(&out)["ok"], false);
    assert!(
        fs::read_to_string(log)
            .unwrap()
            .contains("pr checks 12 --json")
    );

    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["ci", "https://example.com/x"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["ci", "https://github.com/o/r/pull/abc"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn gh_commands_need_gh() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "feature"]);
    let (bin, _) = fake_bin(None);
    for args in [vec!["pr"], vec!["prs"], vec!["ci"]] {
        let out = jig(&fx.work)
            .env("PATH", bin.path())
            .arg("--json")
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        let v = json(&out);
        assert_eq!(v["error"]["code"], "gh_missing");
        assert_eq!(
            v["error"]["hint"],
            "install GitHub CLI: https://cli.github.com"
        );
    }
}

#[test]
fn pr_pushes_and_creates() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "feature"]);
    commit_file(&fx.work, "x.txt", "x\n");
    let (bin, log) = fake_bin(Some(
        r#"case "$1 $2" in "pr list") echo null;; "pr create") echo "https://github.com/o/r/pull/7";; esac"#,
    ));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["pr", "--draft"])
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "https://github.com/o/r/pull/7\n"
    );
    let log = fs::read_to_string(log).unwrap();
    assert!(
        log.contains("pr create --fill --base main --draft"),
        "{log}"
    );
    assert!(git(&fx.origin, &["branch"]).contains("feature"), "pushed");
}

#[test]
fn pr_reuses_an_existing_pr() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "feature"]);
    let (bin, log) = fake_bin(Some(
        r#"case "$1 $2" in "pr list") echo "https://github.com/o/r/pull/3";; esac"#,
    ));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "pr"])
        .output()
        .unwrap();
    assert_eq!(
        json(&out),
        serde_json::json!({"url": "https://github.com/o/r/pull/3", "created": false})
    );
    assert!(!fs::read_to_string(log).unwrap().contains("pr create"));
}

#[test]
fn prs_passes_gh_fields_through() {
    let fx = fixture();
    let (bin, _) = fake_bin(Some(
        r#"echo '[{"number":1,"title":"T","headRefName":"b","url":"u","isDraft":false,"statusCheckRollup":[{"conclusion":"FAILURE"}]}]'"#,
    ));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "prs"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["prs"][0]["headRefName"], "b");
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .arg("prs")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("failing"));
}

#[test]
fn ci_exits_1_on_a_failed_check() {
    let fx = fixture();
    git(&fx.work, &["switch", "-q", "-c", "feature"]);
    let (bin, _) = fake_bin(Some(
        r#"echo '[{"name":"build","state":"FAILURE","link":"u"},{"name":"lint","state":"SUCCESS","link":"v"}]'; exit 1"#,
    ));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "ci"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = json(&out);
    assert_eq!(v["ok"], false);
    assert_eq!(v["checks"].as_array().unwrap().len(), 2);
}

#[test]
fn ci_falls_back_to_runs_when_there_is_no_pr() {
    let fx = fixture();
    let (bin, log) = fake_bin(Some(
        r#"case "$1 $2" in "pr checks") echo "no pull requests found" >&2; exit 1;;
"run list") echo '[{"workflowName":"CI","status":"completed","conclusion":"success","url":"u"}]';; esac"#,
    ));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "ci"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v = json(&out);
    assert_eq!(v["ok"], true);
    assert_eq!(v["checks"][0]["name"], "CI");
    assert!(
        fs::read_to_string(log)
            .unwrap()
            .contains("run list --branch main --limit 5")
    );
}

#[test]
fn base_branch_fallbacks() {
    let tmp = tempfile::tempdir().unwrap();
    let d = tmp.path();
    git(d, &["init", "-q", "-b", "trunk"]);
    git(d, &["commit", "-q", "--allow-empty", "-m", "x"]);
    let err = jig::git::base_branch(d).unwrap_err();
    assert!(format!("{err:#}").contains("can't tell which branch is the base"));

    // prod < master < main in preference, but only existing ones count.
    git(d, &["branch", "prod"]);
    assert_eq!(jig::git::base_branch(d).unwrap(), "prod");
    git(d, &["branch", "master"]);
    assert_eq!(jig::git::base_branch(d).unwrap(), "master");
    git(d, &["branch", "main"]);
    assert_eq!(jig::git::base_branch(d).unwrap(), "main");

    // origin/HEAD wins over the local names.
    let origin = tmp.path().join("o.git");
    git(d, &["init", "-q", "--bare", origin.to_str().unwrap()]);
    git(d, &["remote", "add", "origin", origin.to_str().unwrap()]);
    git(d, &["push", "-q", "origin", "master"]);
    git(d, &["remote", "set-head", "origin", "master"]);
    assert_eq!(jig::git::base_branch(d).unwrap(), "master");
}

#[test]
fn git_commands_are_builtin_names() {
    let names = jig::plugins::builtin_names();
    for n in [
        "status", "save", "sync", "pull", "branch", "pr", "prs", "ci",
    ] {
        assert!(names.contains(&n.to_string()), "{n}");
    }
}

#[test]
fn prs_human_output_neutralises_terminal_escapes() {
    let fx = fixture();
    let (bin, _) = fake_bin(Some(
        r#"echo '[{"number":1,"title":"evil \u001b]0;pwned\u0007 title","headRefName":"x\u001b[2J","url":"u","isDraft":false,"statusCheckRollup":[]}]'"#,
    ));
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .arg("prs")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(!text.contains('\x1b') && !text.contains('\x07'), "{text:?}");
    assert!(
        text.contains("evil \u{FFFD}]0;pwned\u{FFFD} title"),
        "{text:?}"
    );
    // JSON keeps the text as it came.
    let out = jig(&fx.work)
        .env("PATH", bin.path())
        .args(["--json", "prs"])
        .output()
        .unwrap();
    assert_eq!(
        json(&out)["prs"][0]["title"],
        "evil \u{1b}]0;pwned\u{7} title"
    );
}

#[test]
fn git_env_from_a_hook_does_not_redirect_jig() {
    let fx = fixture();
    let other = fixture();
    git(&other.work, &["switch", "-q", "-c", "elsewhere"]);
    git(&fx.work, &["switch", "-q", "-c", "here"]);
    let out = jig(&fx.work)
        .env("GIT_DIR", other.work.join(".git"))
        .env("GIT_WORK_TREE", &other.work)
        .env("GIT_INDEX_FILE", other.work.join(".git/index"))
        .args(["--json", "status"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["branch"], "here");
}
