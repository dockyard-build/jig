#![cfg(unix)] // fake tools are sh scripts, templates hold symlinks

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::Command as Std;

use assert_cmd::Command;
use predicates::prelude::*;

fn jig(cwd: &Path, config: &Path) -> Command {
    let mut c = Command::cargo_bin("jig").unwrap();
    c.current_dir(cwd)
        .env("JIG_CONFIG", config)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t");
    c
}

fn git(dir: &Path, args: &[&str]) -> String {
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
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn write(p: &Path, body: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, body).unwrap();
}

/// A template dir with a manifest, a `.git`, an escaping symlink and an inside one.
fn template(root: &Path) -> std::path::PathBuf {
    let t = root.join("tpl");
    write(
        &t.join("jig-template.toml"),
        "render = [\"README.md\", \"docs/*.md\"]\n",
    );
    write(&t.join("README.md"), "# {{name}}\n");
    write(&t.join("docs/a.md"), "{{name}} docs\n");
    write(&t.join("docs/a.txt"), "{{name}} text\n");
    write(&t.join("other.txt"), "{{name}}\n");
    write(&t.join(".git/config"), "x");
    symlink("/etc/passwd", t.join("leak")).unwrap();
    symlink("../../outside", t.join("docs/leak2")).unwrap();
    symlink("README.md", t.join("readme-link")).unwrap();
    t
}

struct Env {
    d: tempfile::TempDir,
    cfg: std::path::PathBuf,
}

fn env() -> Env {
    let d = tempfile::tempdir().unwrap();
    let cfg = d.path().join("config.toml");
    Env { d, cfg }
}

impl Env {
    fn jig(&self) -> Command {
        jig(self.d.path(), &self.cfg)
    }
}

#[test]
fn local_template_renders_listed_files_only() {
    let e = env();
    template(e.d.path());
    e.jig()
        .args(["start", "./tpl", "my-app", "--no-post"])
        .assert()
        .success()
        .stdout("");
    let out = e.d.path().join("my-app");
    let read = |f: &str| fs::read_to_string(out.join(f)).unwrap();
    assert_eq!(read("README.md"), "# my-app\n");
    assert_eq!(read("docs/a.md"), "my-app docs\n");
    assert_eq!(read("docs/a.txt"), "{{name}} text\n");
    assert_eq!(read("other.txt"), "{{name}}\n");
    assert!(!out.join("jig-template.toml").exists());
    assert!(!out.join(".git").exists());
    // Symlinks leaving the template are skipped; one staying inside is kept.
    assert!(out.join("leak").symlink_metadata().is_err());
    assert!(out.join("docs/leak2").symlink_metadata().is_err());
    assert_eq!(
        fs::read_link(out.join("readme-link")).unwrap(),
        Path::new("README.md")
    );
}

#[test]
fn bare_existing_dir_and_named_sources() {
    let e = env();
    template(e.d.path());
    e.jig()
        .args(["start", "tpl", "a", "--no-post"])
        .assert()
        .success();
    assert!(e.d.path().join("a/README.md").is_file());
    write(
        &e.cfg,
        &format!(
            "[templates.sources]\nweb = \"{}\"\n",
            e.d.path().join("tpl").display()
        ),
    );
    e.jig()
        .args(["start", "web", "b", "--no-post"])
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(e.d.path().join("b/README.md")).unwrap(),
        "# b\n"
    );
    // An array names each source by its last path segment.
    write(
        &e.cfg,
        &format!(
            "[templates]\nsources = [\"{}\"]\n",
            e.d.path().join("tpl").display()
        ),
    );
    e.jig()
        .args(["start", "tpl", "c", "--no-post"])
        .assert()
        .success();
    assert!(e.d.path().join("c/README.md").is_file());
}

#[test]
fn templates_sources_is_global_only() {
    let e = env();
    e.jig()
        .args([
            "config",
            "set",
            "--project",
            "templates.sources.x",
            "/tmp/y",
        ])
        .assert()
        .failure();
}

#[test]
fn bad_sources_are_usage_errors() {
    let e = env();
    for (src, needle) in [
        ("gh:o/r/../x", "invalid subdirectory"),
        ("gh:o/r#-x", "invalid ref"),
        ("gh:o", "owner/repo"),
        ("cobol", "unknown template"),
    ] {
        e.jig()
            .args(["start", src, "out"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(needle));
        assert!(!e.d.path().join("out").exists(), "{src}");
    }
}

#[test]
fn non_tty_missing_args_exit_2() {
    let e = env();
    e.jig().args(["start"]).assert().code(2);
    e.jig().args(["start", "rust"]).assert().code(2);
    e.jig().args(["--yes", "start", "rust"]).assert().code(2);
}

#[test]
fn single_url_still_hints_clone() {
    let e = env();
    e.jig()
        .args(["start", "https://github.com/o/r"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("jig clone https://github.com/o/r"));
}

#[test]
fn non_empty_dir_needs_force() {
    let e = env();
    template(e.d.path());
    write(&e.d.path().join("app/keep"), "k");
    e.jig()
        .args(["start", "./tpl", "app", "--no-post"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("is not empty"));
    e.jig()
        .args(["start", "./tpl", "app", "--no-post", "--force"])
        .assert()
        .success();
    assert!(e.d.path().join("app/keep").is_file());
    assert!(e.d.path().join("app/README.md").is_file());
}

#[test]
fn post_create_commits_unless_no_post() {
    let e = env();
    template(e.d.path());
    e.jig().args(["start", "./tpl", "a"]).assert().success();
    let a = e.d.path().join("a");
    assert_eq!(
        git(&a, &["log", "-1", "--format=%s"]),
        "chore: initial commit from ./tpl"
    );
    assert_eq!(git(&a, &["status", "--porcelain"]), "");
    e.jig()
        .args(["start", "./tpl", "b", "--no-post"])
        .assert()
        .success();
    assert!(!e.d.path().join("b/.git").exists());
}

#[test]
fn missing_git_identity_warns_and_skips_commit() {
    let e = env();
    template(e.d.path());
    e.jig()
        .env_remove("GIT_AUTHOR_NAME")
        .env_remove("GIT_COMMITTER_NAME")
        .env_remove("GIT_AUTHOR_EMAIL")
        .env_remove("GIT_COMMITTER_EMAIL")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("HOME", e.d.path())
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "user.useConfigOnly")
        .env("GIT_CONFIG_VALUE_0", "true")
        .args(["start", "./tpl", "a"])
        .assert()
        .success()
        .stderr(predicate::str::contains("skipping initial commit"));
    assert!(e.d.path().join("a/README.md").is_file());
}

#[test]
fn git_template_from_a_local_bare_repo() {
    let e = env();
    let work = e.d.path().join("work");
    write(
        &work.join("jig-template.toml"),
        "render = [\"app/README.md\"]\n",
    );
    write(&work.join("app/README.md"), "hi {{name}}\n");
    write(&work.join("app/x.txt"), "x\n");
    write(&work.join("root.txt"), "root\n");
    git(&work, &["init", "-q"]);
    git(&work, &["add", "-A"]);
    git(&work, &["commit", "-q", "-m", "init"]);
    git(&work, &["branch", "-m", "main"]);
    git(&work, &["branch", "other"]);
    let bare = e.d.path().join("tpl.git");
    git(
        e.d.path(),
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let url = format!("file://{}", bare.display());

    e.jig()
        .args(["start", &format!("{url}//app#main"), "out", "--no-post"])
        .assert()
        .success();
    let out = e.d.path().join("out");
    assert!(out.join("x.txt").is_file());
    assert!(!out.join("root.txt").exists());
    assert!(!out.join(".git").exists());
    // The manifest sits at the repo root, not the subdir, so nothing renders here.
    assert_eq!(
        fs::read_to_string(out.join("README.md")).unwrap(),
        "hi {{name}}\n"
    );

    e.jig()
        .args(["start", &format!("{url}#other"), "whole", "--no-post"])
        .assert()
        .success();
    let whole = e.d.path().join("whole");
    assert_eq!(
        fs::read_to_string(whole.join("app/README.md")).unwrap(),
        "hi whole\n"
    );
    assert!(whole.join("root.txt").is_file());
    assert!(!whole.join(".git").exists());

    e.jig()
        .args(["start", &format!("{url}#nope"), "bad", "--no-post"])
        .assert()
        .failure();
    assert!(!e.d.path().join("bad").exists());
}

fn fake(dir: &Path, name: &str, body: &str) {
    let p = dir.join(name);
    fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn builtin_rust_runs_cargo_init() {
    let e = env();
    let bin = e.d.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fake(
        &bin,
        "cargo",
        "echo \"$@\" > cargo.args; echo '[package]' > Cargo.toml",
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    for (stack, flag) in [("rust", "init --bin"), ("builtin:rust-lib", "init --lib")] {
        let dir = format!("p-{}", flag.split(' ').nth(1).unwrap());
        e.jig()
            .env("PATH", &path)
            .args(["start", stack, &dir])
            .assert()
            .success();
        let p = e.d.path().join(&dir);
        assert_eq!(
            fs::read_to_string(p.join("cargo.args")).unwrap().trim(),
            flag
        );
        assert_eq!(
            git(&p, &["log", "-1", "--format=%s"]),
            format!(
                "chore: initial commit from builtin:{}",
                stack.trim_start_matches("builtin:")
            )
        );
    }
}

#[test]
fn relative_symlinks_out_of_the_template_are_skipped() {
    let e = env();
    let t = template(e.d.path());
    write(&e.d.path().join("secret"), "s3cret");
    symlink("../secret", t.join("direct")).unwrap();
    symlink("b", t.join("a")).unwrap();
    symlink("../secret", t.join("b")).unwrap();
    e.jig()
        .args(["start", "./tpl", "out", "--no-post"])
        .assert()
        .success();
    let out = e.d.path().join("out");
    for f in ["direct", "a", "b"] {
        assert!(out.join(f).symlink_metadata().is_err(), "{f}");
    }
    assert!(out.join("readme-link").symlink_metadata().is_ok());
}

#[test]
fn force_never_writes_through_destination_symlinks() {
    let e = env();
    template(e.d.path());
    let victim = e.d.path().join("victim");
    write(&victim.join("f"), "orig");
    let app = e.d.path().join("app");
    fs::create_dir(&app).unwrap();
    symlink("../victim", app.join("docs")).unwrap();
    symlink("../victim/f", app.join("README.md")).unwrap();
    e.jig()
        .args(["start", "./tpl", "app", "--no-post", "--force"])
        .assert()
        .success();
    assert_eq!(fs::read_to_string(victim.join("f")).unwrap(), "orig");
    assert_eq!(fs::read_dir(&victim).unwrap().count(), 1);
}

#[test]
fn destination_inside_the_template_is_refused() {
    let e = env();
    template(e.d.path());
    e.jig()
        .args(["start", "./tpl", "tpl/out", "--no-post"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("inside the template"));
}

#[test]
fn install_runs_unless_the_template_opts_out() {
    let e = env();
    let bin = e.d.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fake(&bin, "pnpm", "echo \"$@\" >> \"$PWD/pnpm.args\"");
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    for (name, manifest) in [("yes", ""), ("no", "[post]\ninstall = false\n")] {
        let t = e.d.path().join(format!("t-{name}"));
        write(&t.join("package.json"), "{}");
        write(&t.join("pnpm-lock.yaml"), "");
        write(&t.join("jig-template.toml"), manifest);
        e.jig()
            .env("PATH", &path)
            .args(["start", &format!("./t-{name}"), &format!("o-{name}")])
            .assert()
            .success();
    }
    assert_eq!(
        fs::read_to_string(e.d.path().join("o-yes/pnpm.args"))
            .unwrap()
            .trim(),
        "install"
    );
    assert!(!e.d.path().join("o-no/pnpm.args").exists());
}

#[test]
fn a_template_that_committed_keeps_its_history() {
    let e = env();
    let bin = e.d.path().join("bin");
    fs::create_dir(&bin).unwrap();
    fake(
        &bin,
        "cargo",
        "git init -q . && touch f && git add f && git commit -q -m scaffolded",
    );
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    e.jig()
        .env("PATH", &path)
        .args(["start", "rust", "p"])
        .assert()
        .success()
        .stderr(predicate::str::contains("warning").not());
    let p = e.d.path().join("p");
    assert_eq!(git(&p, &["log", "--format=%s"]), "scaffolded");
}
