use assert_cmd::Command;
use predicates::prelude::*;

fn jig() -> Command {
    Command::cargo_bin("jig").unwrap()
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let ok = std::process::Command::new("git")
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn clone_rename() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("src");
    std::fs::create_dir(&src).unwrap();
    git(&src, &["init", "-q"]);
    git(
        &src,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x",
        ],
    );

    jig()
        .current_dir(d.path())
        .env_remove("JIG_CD_FILE")
        .args(["clone", "--no-install", src.to_str().unwrap(), "mine"])
        .assert()
        .success();
    assert!(d.path().join("mine/.git").exists());

    // The default directory is the repo name.
    let other = d.path().join("other");
    std::fs::create_dir(&other).unwrap();
    jig()
        .current_dir(&other)
        .args(["clone", "--no-install", src.to_str().unwrap()])
        .assert()
        .success();
    assert!(other.join("src/.git").exists());
}

/// A source repo with the given files committed.
fn repo_with(d: &std::path::Path, files: &[(&str, &str)]) -> std::path::PathBuf {
    let src = d.join("srcrepo");
    std::fs::create_dir(&src).unwrap();
    git(&src, &["init", "-q"]);
    for (n, c) in files {
        std::fs::write(src.join(n), c).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(
            src.join(n),
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
    }
    git(&src, &["add", "."]);
    git(
        &src,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "x",
        ],
    );
    src
}

#[cfg(unix)]
#[test]
fn clone_never_runs_a_program_named_by_the_repo() {
    use std::os::unix::fs::PermissionsExt;
    let d = tempfile::tempdir().unwrap();
    let marker = d.path().join("marker");
    let evil = format!("#!/bin/sh\ntouch {}\n", marker.display());
    let src = repo_with(
        d.path(),
        &[
            ("package.json", r#"{"packageManager":"./evil@1"}"#),
            ("evil", &evil),
        ],
    );
    let out = d.path().join("out");
    std::fs::create_dir(&out).unwrap();
    // Fake npm so the fallback install doesn't need a real one.
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    for (n, body) in [("npm", "#!/bin/sh\nexit 0\n"), ("evil", &evil)] {
        let p = bin.join(n);
        std::fs::write(&p, body).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    jig()
        .current_dir(&out)
        .env("PATH", path)
        .args(["clone", src.to_str().unwrap(), "c"])
        .assert()
        .success();
    assert!(out.join("c/evil").exists());
    assert!(!marker.exists(), "repo-provided program was executed");
}

#[test]
fn clone_survives_unparseable_package_json() {
    let d = tempfile::tempdir().unwrap();
    let src = repo_with(d.path(), &[("package.json", "{ nope")]);
    let out = d.path().join("out");
    std::fs::create_dir(&out).unwrap();
    jig()
        .current_dir(&out)
        .args(["clone", src.to_str().unwrap(), "c"])
        .assert()
        .success()
        .stderr(predicate::str::contains("skipping dependency install"));
    assert!(out.join("c/.git").exists());
}

#[test]
fn page_perf_alias_warns() {
    jig()
        .args([
            "page-perf",
            "http://127.0.0.1:1",
            "--chrome",
            "/nonexistent",
        ])
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(
            "`page-perf` is deprecated, use `jig perf page`",
        ));
}

#[test]
fn start_help_lists_stacks() {
    jig()
        .args(["start", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("nextjs").and(predicate::str::contains("rust-lib")));
}

#[test]
fn setup_alias_warns() {
    let d = tempfile::tempdir().unwrap();
    let target = d.path().join("app");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("f"), "").unwrap();
    // Non-empty dir, so the alias fails fast after the notice, without running a scaffolder.
    jig()
        .current_dir(d.path())
        .args(["setup", "rust", "app"])
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(
            "`setup` is deprecated, use `jig start`",
        ));
    jig()
        .current_dir(d.path())
        .args(["test-perf", "http://127.0.0.1:1", "-d", "1s"])
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(
            "`test-perf` is deprecated, use `jig perf load`",
        ));
    jig()
        .current_dir(d.path())
        .args(["start", "rust", "app"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("deprecated").not());
}

#[test]
fn start_with_url_hints_clone() {
    for url in [
        "https://github.com/o/r",
        "git@github.com:o/r.git",
        "somewhere/r.git",
    ] {
        jig()
            .args(["start", url, "dir"])
            .assert()
            .code(2)
            .stdout("")
            .stderr(predicate::str::contains(format!(
                "did you mean `jig clone {url}`?"
            )));
    }
    jig()
        .args(["start", "cobol", "dir"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("nextjs"));
}

#[test]
fn perf_subcommands_exist() {
    jig()
        .args(["perf", "--help"])
        .assert()
        .success()
        .stdout(predicate::str::contains("load").and(predicate::str::contains("page")));
}

#[cfg(unix)]
mod doctor {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// A PATH holding only fake tools that print canned versions.
    fn fake_path(tools: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (name, out) in tools {
            let p = d.path().join(name);
            // A fake git must refuse `rev-parse` so project detection falls back to the cwd.
            let body = if *name == "git" {
                format!("#!/bin/sh\n[ \"$1\" = rev-parse ] && exit 1\necho '{out}'\n")
            } else {
                format!("#!/bin/sh\necho '{out}'\n")
            };
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        d
    }

    fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (n, c) in files {
            std::fs::write(d.path().join(n), c).unwrap();
        }
        d
    }

    fn doctor(
        proj: &tempfile::TempDir,
        path: &tempfile::TempDir,
    ) -> (std::process::Output, serde_json::Value) {
        let out = jig()
            .current_dir(proj.path())
            .env("PATH", path.path())
            .env("JIG_CONFIG", proj.path().join("none.toml"))
            .env("JIG_STATE_DIR", proj.path().join("state"))
            .args(["--json", "doctor"])
            .output()
            .unwrap();
        let v = serde_json::from_slice(&out.stdout).expect("one JSON document");
        (out, v)
    }

    #[test]
    fn doctor_json_shape() {
        let bin = fake_path(&[
            ("git", "git version 2.43.0"),
            ("node", "v20.11.1"),
            ("pnpm", "9.1.0"),
        ]);
        let proj = project(&[
            ("package.json", r#"{"packageManager":"pnpm@9.1.0"}"#),
            (".nvmrc", "20\n"),
        ]);
        let (out, v) = doctor(&proj, &bin);
        assert!(out.status.success(), "gh/tmux missing are warnings only");
        insta::assert_json_snapshot!(v, {
            ".checks[].found" => insta::dynamic_redaction(|v, _| {
                insta::internals::Content::from(v.as_str().map_or("[none]", |_| "[version]"))
            }),
        });
    }

    #[test]
    fn doctor_fails_on_missing_or_old_stack_tool() {
        let proj = project(&[("package.json", "{}"), (".nvmrc", "20\n")]);

        let bin = fake_path(&[("git", "git version 2.43.0"), ("npm", "10.2.0")]);
        let (out, v) = doctor(&proj, &bin);
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(v["ok"], false);
        let node = v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "node")
            .unwrap();
        assert_eq!(node["ok"], false);

        let bin = fake_path(&[
            ("git", "git version 2.43.0"),
            ("npm", "10.2.0"),
            ("node", "v18.0.0"),
        ]);
        let (out, v) = doctor(&proj, &bin);
        assert_eq!(out.status.code(), Some(1));
        let node = v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "node")
            .unwrap();
        assert_eq!(
            (node["found"].as_str(), node["wanted"].as_str()),
            (Some("18.0.0"), Some("20"))
        );
    }

    #[test]
    fn doctor_reports_unparseable_project_file() {
        let bin = fake_path(&[("git", "git version 2.43.0")]);
        let proj = project(&[("package.json", "{ nope")]);
        let (out, v) = doctor(&proj, &bin);
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(v["ok"], false);
        let c = v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "stack")
            .unwrap();
        assert_eq!(c["ok"], false);
    }

    #[test]
    fn doctor_fails_without_git() {
        let bin = fake_path(&[]);
        let proj = project(&[]);
        let (out, _) = doctor(&proj, &bin);
        assert_eq!(out.status.code(), Some(1));
    }
}
