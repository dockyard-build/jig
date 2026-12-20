use assert_cmd::Command;
use predicates::prelude::*;

fn jig() -> Command {
    Command::cargo_bin("jig").unwrap()
}

#[test]
fn help_lists_commands() {
    jig()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("config"));
}

#[test]
fn json_error_is_one_document() {
    let dir = tempfile::tempdir().unwrap();
    let out = jig()
        .current_dir(dir.path())
        .env("JIG_CONFIG", dir.path().join("c.toml"))
        .args(["--json", "config", "get", "nope"])
        .assert()
        .code(1)
        .stderr("")
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert!(v["error"]["message"].as_str().unwrap().contains("nope"));
}

#[test]
fn usage_error_exits_2() {
    jig().arg("config").assert().code(2);
}

#[test]
fn json_test_perf_failure_is_one_document() {
    // Port 1 on localhost refuses connections, so no responses arrive.
    let out = jig()
        .args(["--json", "test-perf", "http://127.0.0.1:1", "-d", "1s"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out).expect("exactly one JSON document");
    assert!(v["error"]["message"].is_string());
}

#[test]
fn binary_is_jig() {
    let out = assert_cmd::Command::cargo_bin("jig")
        .unwrap()
        .arg("--version")
        .output()
        .unwrap();
    assert!(String::from_utf8(out.stdout).unwrap().starts_with("jig "));
}

fn git_in(dir: &std::path::Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn json_of(out: &std::process::Output) -> serde_json::Value {
    serde_json::from_slice(&out.stdout).expect("exactly one JSON document")
}

#[test]
fn clean_refuses_outside_a_repo_and_spares_tracked_and_implausible_dirs() {
    let d = tempfile::tempdir().unwrap();
    let plain = d.path().join("plain");
    std::fs::create_dir_all(plain.join("build")).unwrap();
    std::fs::write(plain.join("package.json"), "{}").unwrap();
    let clean = |cwd: &std::path::Path, args: &[&str]| {
        jig()
            .current_dir(cwd)
            .env("JIG_CONFIG", d.path().join("c.toml"))
            .env("JIG_STATE_DIR", d.path().join("state"))
            .args(["--json", "clean"])
            .args(args)
            .output()
            .unwrap()
    };
    let out = clean(&plain, &["--yes"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(json_of(&out)["error"]["code"], "not_a_repo");
    assert!(plain.join("build").exists());

    let repo = d.path().join("repo");
    for p in ["dist", "build", "node_modules/x", "target", "src"] {
        std::fs::create_dir_all(repo.join(p)).unwrap();
    }
    std::fs::write(repo.join("package.json"), "{}").unwrap();
    std::fs::write(repo.join("dist/keep.js"), "tracked").unwrap();
    std::fs::write(repo.join("build/out.js"), "1").unwrap();
    git_in(&repo, &["init", "-q"]);
    git_in(&repo, &["add", "package.json", "dist"]);
    git_in(&repo, &["commit", "-qm", "init"]);

    let out = clean(&repo.join("src"), &["--dry-run"]);
    assert!(out.status.success());
    let v = json_of(&out);
    let paths: Vec<String> = v["would_remove"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| {
            let p = std::path::Path::new(i["path"].as_str().unwrap());
            p.file_name().unwrap().to_string_lossy().into_owned()
        })
        .collect();
    // dist is tracked, target has no Cargo.toml beside it. Order follows the directory listing.
    let mut paths = paths;
    paths.sort();
    assert_eq!(paths, ["build", "node_modules"]);

    let out = clean(&repo, &[]);
    assert_eq!(json_of(&out)["error"]["code"], "confirmation_required");
    let out = clean(&repo, &["--yes"]);
    assert!(out.status.success());
    let v = json_of(&out);
    assert_eq!(v["removed"].as_array().unwrap().len(), 2);
    assert_eq!(v["freed_bytes"], 1);
    assert!(!repo.join("build").exists() && repo.join("dist/keep.js").exists());
    assert!(repo.join("target").exists());

    // A tracked `Build/` (same dir as `build` on a case-insensitive disk) and a `dist/` holding
    // only a tracked symlink are both source.
    let repo2 = d.path().join("repo2");
    std::fs::create_dir_all(repo2.join("Build")).unwrap();
    std::fs::write(repo2.join("package.json"), "{}").unwrap();
    std::fs::write(repo2.join("Build/out.js"), "1").unwrap();
    #[cfg(unix)]
    {
        std::fs::create_dir_all(repo2.join("dist")).unwrap();
        std::os::unix::fs::symlink("../package.json", repo2.join("dist/link")).unwrap();
    }
    git_in(&repo2, &["init", "-q"]);
    git_in(&repo2, &["add", "."]);
    git_in(&repo2, &["commit", "-qm", "init"]);
    let out = clean(&repo2, &["--yes"]);
    assert!(out.status.success());
    assert_eq!(json_of(&out)["removed"], serde_json::json!([]));
    assert!(repo2.join("Build/out.js").exists());
    #[cfg(unix)]
    assert!(std::fs::symlink_metadata(repo2.join("dist/link")).is_ok());
}

#[test]
fn json_usage_errors_are_one_error_document() {
    for args in [
        &["--json", "config"][..],
        &["--json", "--bogus"],
        &["--json", "wt", "new"],
    ] {
        let out = jig().args(args).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        let v = json_of(&out);
        assert_eq!(v["error"]["code"], "usage", "{args:?}");
        assert!(v["error"]["message"].as_str().unwrap().len() > 3);
    }
    // --help still prints help.
    jig().args(["--json", "--help"]).assert().success();
}

#[test]
fn mkcd_emits_the_dir_under_json() {
    let d = tempfile::tempdir().unwrap();
    let out = jig()
        .current_dir(d.path())
        .env_remove("JIG_CD_FILE")
        .args(["--json", "mkcd", "a/b"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v = json_of(&out);
    assert_eq!(
        v["dir"].as_str().unwrap(),
        d.path()
            .canonicalize()
            .unwrap()
            .join("a/b")
            .to_str()
            .unwrap()
    );
}

#[test]
fn clone_emits_the_dir_under_json() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src-repo");
    std::fs::create_dir(&src).unwrap();
    std::fs::write(src.join("a.txt"), "a").unwrap();
    git_in(&src, &["init", "-q"]);
    git_in(&src, &["add", "."]);
    git_in(&src, &["commit", "-qm", "init"]);
    let out = jig()
        .current_dir(d.path())
        .env_remove("JIG_CD_FILE")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["--json", "clone"])
        .arg(&src)
        .arg("copy")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json_of(&out);
    assert!(std::path::Path::new(v["dir"].as_str().unwrap()).ends_with("copy"));
    assert!(d.path().join("copy/a.txt").exists());
}

/// `jig init` defines `j` when the name is free or is jig's own link, and leaves any other `j` alone.
#[cfg(unix)]
#[test]
fn init_defines_the_short_name_unless_taken() {
    use std::fs;
    use std::path::Path;
    let bin = assert_cmd::cargo::cargo_bin("jig");
    let tmp = tempfile::tempdir().unwrap();
    let (ours, other) = (tmp.path().join("ours"), tmp.path().join("other"));
    for d in [&ours, &other] {
        fs::create_dir(d).unwrap();
        std::os::unix::fs::symlink(&bin, d.join("jig")).unwrap();
    }
    std::os::unix::fs::symlink(&bin, ours.join("j")).unwrap();
    fs::write(other.join("j"), "#!/bin/sh\necho other\n").unwrap();
    fs::set_permissions(
        other.join("j"),
        std::os::unix::fs::PermissionsExt::from_mode(0o755),
    )
    .unwrap();
    let run = |shell: &str, dir: &Path, pre: &str| {
        let script = format!(
            "{pre}\neval \"$(jig init {shell})\"\nwhence -w j 2>/dev/null || type -t j\nj --version"
        );
        let out = std::process::Command::new(shell)
            .args(["-c", &script])
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    for shell in ["bash", "zsh"] {
        if std::process::Command::new(shell)
            .arg("-c")
            .arg("true")
            .status()
            .is_err()
        {
            continue;
        }
        let empty = tmp.path().join("empty");
        fs::create_dir_all(&empty).unwrap();
        std::os::unix::fs::symlink(&bin, empty.join("jig")).ok();
        for dir in [&empty, &ours] {
            let s = run(shell, dir, "");
            assert!(
                s.contains("function") && s.contains("jig "),
                "{shell} {dir:?}: {s}"
            );
        }
        assert!(
            run(shell, &other, "").ends_with("other\n"),
            "{shell}: another j stays"
        );
        assert!(
            run(shell, &ours, "j() { echo mine; }").ends_with("mine\n"),
            "{shell}: a j function stays"
        );
    }
}
