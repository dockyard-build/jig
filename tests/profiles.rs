#![cfg(unix)] // fake tools are sh scripts

//! `jig profile` and `jig create <profile>`: adding from a profile or a registry, pinning,
//! updates, name clashes, approval and removal. No network: sources are local git repos.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as Std;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

const FIXTURE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/profile-example"
);

struct Env {
    d: tempfile::TempDir,
    bin: PathBuf,
}

fn copy(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let t = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy(&e.path(), &t);
        } else {
            fs::copy(e.path(), t).unwrap();
        }
    }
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

fn commit_all(dir: &Path, msg: &str) {
    if !dir.join(".git").exists() {
        git(dir, &["init", "-q"]);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", msg]);
}

fn env() -> Env {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let pnpm = bin.join("pnpm");
    fs::write(&pnpm, "#!/bin/sh\necho \"$@\" >> \"$PWD/pnpm.log\"\n").unwrap();
    fs::set_permissions(&pnpm, fs::Permissions::from_mode(0o755)).unwrap();
    Env { d, bin }
}

impl Env {
    fn p(&self) -> &Path {
        self.d.path()
    }

    fn jig(&self) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        let path = format!("{}:{}", self.bin.display(), std::env::var("PATH").unwrap());
        c.current_dir(self.p())
            .env("PATH", path)
            .env("JIG_CONFIG", self.p().join("config.toml"))
            .env("JIG_STATE_DIR", self.p().join("state"))
            .env("JIG_DATA_DIR", self.p().join("data"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("npm_config_registry", "http://127.0.0.1:1");
        c
    }

    /// `jig --json <args>` that must succeed; its document.
    fn ok(&self, args: &[&str]) -> Value {
        let out = self
            .jig()
            .arg("--json")
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        serde_json::from_slice(&out).unwrap()
    }

    /// `jig --json <args>` that must fail; its error code.
    fn fails(&self, args: &[&str]) -> String {
        let out = self
            .jig()
            .arg("--json")
            .args(args)
            .assert()
            .failure()
            .get_output()
            .stdout
            .clone();
        let v: Value = serde_json::from_slice(&out).unwrap();
        v["error"]["code"].as_str().unwrap().to_string()
    }

    /// The example profile as its own git repo.
    fn profile_repo(&self) -> PathBuf {
        let r = self.p().join("profile");
        copy(Path::new(FIXTURE), &r);
        commit_all(&r, "init");
        r
    }

    /// A registry repo: two profiles, a provider, and an item of a type jig doesn't know.
    fn registry_repo(&self) -> PathBuf {
        let r = self.p().join("registry");
        for n in ["alpha", "beta"] {
            copy(Path::new(FIXTURE), &r.join("profiles").join(n));
        }
        fs::write(
            r.join("jig-registry.toml"),
            r#"version = 1
name = "acme"

[[items]]
type = "profile"
name = "alpha"
path = "profiles/alpha"
description = "Alpha site"

[[items]]
type = "profile"
name = "beta"
path = "profiles/beta"

[[items]]
type = "provider"
name = "acme-deploy"
kind = "deploy"
ops = { deploy = ["acme", "deploy"] }

[[items]]
type = "machine"
name = "laptop"
"#,
        )
        .unwrap();
        commit_all(&r, "init");
        r
    }
}

fn s(p: &Path) -> &str {
    p.to_str().unwrap()
}

#[test]
fn add_a_profile_list_show_and_create_from_it() {
    let e = env();
    let repo = e.profile_repo();
    let commit = git(&repo, &["rev-parse", "HEAD"]);
    let added = e.ok(&["profile", "add", s(&repo)]);
    assert_eq!(added["added"][0]["name"], "example-site");
    assert_eq!(added["added"][0]["commit"], commit.as_str());

    let ls = e.ok(&["profile", "ls"]);
    assert_eq!(ls[0]["name"], "example-site");
    assert_eq!(ls[0]["commit"], commit.as_str());
    assert_eq!(
        ls[0]["description"],
        "A small Next.js site with a choice of database"
    );

    let show = e.ok(&["profile", "show", "example-site"]);
    let qs: Vec<&str> = show["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|q| q.as_str().unwrap())
        .collect();
    assert!(
        qs.contains(&"database select [postgres, sqlite] = \"postgres\""),
        "{qs:?}"
    );
    assert!(show["commands"].to_string().contains("pnpm run setup"));

    // An added profile is untrusted until its commands are approved.
    assert_eq!(
        e.fails(&["create", "example-site", "a", "--set", "next=1"]),
        "untrusted"
    );
    assert!(!e.p().join("a").exists());
    let made = e.ok(&["--yes", "create", "example-site", "a", "--set", "next=1"]);
    assert_eq!(made["commit"], commit.as_str());
    assert_eq!(
        fs::read_to_string(e.p().join("a/pnpm.log")).unwrap(),
        "install\nrun setup --db=postgres\n"
    );
    assert!(
        git(&e.p().join("a"), &["log", "--format=%s"])
            .starts_with("chore: initial commit from example-site")
    );
    // Approved now: runs without --yes.
    e.ok(&["create", "example-site", "b", "--set", "next=1"]);
}

#[test]
fn names_never_clash_silently() {
    let e = env();
    let repo = e.profile_repo();
    e.ok(&["profile", "add", s(&repo)]);
    assert_eq!(e.fails(&["profile", "add", s(&repo)]), "name_taken");
    e.ok(&["profile", "add", s(&repo), "--as", "other"]);
    assert_eq!(e.ok(&["profile", "ls"]).as_array().unwrap().len(), 2);

    // Built-in stacks and templates.sources names are taken too.
    assert_eq!(
        e.fails(&["profile", "add", s(&repo), "--as", "rust"]),
        "name_taken"
    );
    fs::write(
        e.p().join("config.toml"),
        "[templates.sources]\nmine = \"./x\"\nother = \"./y\"\n",
    )
    .unwrap();
    assert_eq!(
        e.fails(&["profile", "add", s(&repo), "--as", "mine"]),
        "name_taken"
    );
    // A templates.sources name added later makes `create` refuse to guess.
    assert_eq!(
        e.fails(&["create", "other", "z", "--set", "next=1"]),
        "name_taken"
    );
    assert_eq!(
        e.fails(&["profile", "add", s(&repo), "--as", "bad name"]),
        "usage"
    );
}

#[test]
fn registries_add_profile_items_and_refuse_unknown_types() {
    let e = env();
    let repo = e.registry_repo();
    let out = e
        .jig()
        .args(["--json", "profile", "add", s(&repo)])
        .assert()
        .success()
        .stderr(predicate::str::contains("laptop (machine)"));
    let doc: Value = serde_json::from_slice(&out.get_output().stdout).unwrap();
    let names: Vec<&str> = doc["added"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["alpha", "beta"]);
    assert_eq!(
        e.ok(&["profile", "show", "alpha"])["description"],
        "Alpha site"
    );

    assert_eq!(
        e.fails(&["profile", "add", s(&repo), "laptop"]),
        "unsupported_item_type"
    );
    assert_eq!(
        e.fails(&["profile", "add", s(&repo), "acme-deploy"]),
        "usage"
    );
    assert_eq!(e.fails(&["profile", "add", s(&repo), "nope"]), "usage");
    // --as names exactly one.
    e.ok(&["profile", "rm", "alpha"]);
    e.ok(&["profile", "rm", "beta"]);
    assert_eq!(e.fails(&["profile", "add", s(&repo), "--as", "x"]), "usage");
    e.ok(&["profile", "add", s(&repo), "beta", "--as", "b2"]);
    assert_eq!(e.ok(&["profile", "show", "b2"])["item"], "beta");
}

#[test]
fn bad_sources_add_nothing() {
    let e = env();
    // A broken index.
    let r = e.p().join("broken");
    fs::create_dir(&r).unwrap();
    fs::write(
        r.join("jig-registry.toml"),
        "version = 1\n[[items]]\ntype = \"profile\"\nname = \"x\"\npath = \"../out\"\n",
    )
    .unwrap();
    commit_all(&r, "init");
    assert_eq!(e.fails(&["profile", "add", s(&r)]), "bad_registry");
    // An item whose path leaves the repo through a symlink.
    fs::write(
        r.join("jig-registry.toml"),
        "version = 1\n[[items]]\ntype = \"profile\"\nname = \"x\"\npath = \"esc\"\n",
    )
    .unwrap();
    std::os::unix::fs::symlink("..", r.join("esc")).unwrap();
    commit_all(&r, "esc");
    assert_eq!(e.fails(&["profile", "add", s(&r)]), "bad_registry");
    // Neither an index nor a profile.
    let plain = e.p().join("plain");
    fs::create_dir(&plain).unwrap();
    fs::write(plain.join("README.md"), "hi").unwrap();
    commit_all(&plain, "init");
    assert_eq!(e.fails(&["profile", "add", s(&plain)]), "not_a_registry");
    // A directory that isn't in git can't be pinned.
    let loose = e.p().join("loose");
    copy(Path::new(FIXTURE), &loose);
    assert_eq!(e.fails(&["profile", "add", s(&loose)]), "not_a_repo");
    // A profile with a bad manifest.
    let bad = e.p().join("badprofile");
    fs::create_dir(&bad).unwrap();
    fs::write(
        bad.join("jig-template.toml"),
        "version = 1\nname = \"bad\"\nsurprise = 1\n",
    )
    .unwrap();
    commit_all(&bad, "init");
    assert_eq!(e.fails(&["profile", "add", s(&bad)]), "bad_template");
    assert_eq!(e.ok(&["profile", "ls"]), serde_json::json!([]));
}

#[test]
fn profiles_stay_pinned_until_update_which_shows_what_changed() {
    let e = env();
    let repo = e.profile_repo();
    let first = git(&repo, &["rev-parse", "HEAD"]);
    e.ok(&["profile", "add", s(&repo)]);
    let same = e.ok(&["profile", "update"]);
    assert_eq!(same["up_to_date"], serde_json::json!(["example-site"]));
    assert_eq!(same["updates"], serde_json::json!([]));

    // Upstream moves on: new file, changed file, changed step.
    fs::write(repo.join("NEW.md"), "new\n").unwrap();
    fs::write(repo.join("src/index.js"), "console.log(2);\n").unwrap();
    let m = fs::read_to_string(repo.join("jig-template.toml")).unwrap();
    fs::write(
        repo.join("jig-template.toml"),
        m.replace("\"run\", \"setup\"", "\"run\", \"setup2\""),
    )
    .unwrap();
    commit_all(&repo, "change");
    let second = git(&repo, &["rev-parse", "HEAD"]);

    // `create` still uses the pinned commit.
    e.ok(&[
        "--yes",
        "create",
        "example-site",
        "a",
        "--set",
        "next=1",
        "--no-post",
    ]);
    assert!(!e.p().join("a/NEW.md").exists());
    assert_eq!(e.ok(&["profile", "ls"])[0]["commit"], first.as_str());

    let dry = e.ok(&["profile", "update", "--dry-run"]);
    let u = &dry["updates"][0];
    assert_eq!(u["from"], first.as_str());
    assert_eq!(u["to"], second.as_str());
    assert_eq!(u["files"]["added"], serde_json::json!(["NEW.md"]));
    assert!(u["files"]["changed"].to_string().contains("src/index.js"));
    assert_eq!(u["commands_changed"], true);
    assert_eq!(e.ok(&["profile", "ls"])[0]["commit"], first.as_str());

    // Without a terminal, moving the pin needs --yes.
    assert_eq!(
        e.fails(&["profile", "update", "example-site"]),
        "confirmation_required"
    );
    let done = e.ok(&["--yes", "profile", "update", "example-site"]);
    assert_eq!(done["updated"][0]["to"], second.as_str());
    assert_eq!(e.ok(&["profile", "ls"])[0]["commit"], second.as_str());
    e.ok(&[
        "--yes",
        "create",
        "example-site",
        "b",
        "--set",
        "next=1",
        "--no-post",
    ]);
    assert!(e.p().join("b/NEW.md").is_file());

    // A new commit means new approval.
    assert_eq!(
        e.fails(&["create", "example-site", "c", "--set", "next=1"]),
        "untrusted"
    );
    assert_eq!(e.fails(&["profile", "update", "nope"]), "unknown_profile");
}

#[test]
fn rm_removes_files_record_and_approval() {
    let e = env();
    let repo = e.profile_repo();
    e.ok(&["profile", "add", s(&repo)]);
    e.ok(&["--yes", "create", "example-site", "a", "--set", "next=1"]);
    let dir = e.p().join("data/profiles/example-site");
    assert!(dir.join("jig-template.toml").is_file());

    let dry = e.ok(&["profile", "rm", "example-site", "--dry-run"]);
    assert_eq!(dry["would_remove"], "example-site");
    assert!(dir.exists());
    e.ok(&["profile", "rm", "example-site"]);
    assert!(!dir.exists());
    assert_eq!(e.ok(&["profile", "ls"]), serde_json::json!([]));
    assert_eq!(
        e.fails(&["profile", "rm", "example-site"]),
        "unknown_profile"
    );
    let trust = fs::read_to_string(e.p().join("state/trust.json")).unwrap();
    assert!(!trust.contains("profile:example-site"), "{trust}");
    // Re-adding asks for approval again.
    e.ok(&["profile", "add", s(&repo)]);
    assert_eq!(
        e.fails(&["create", "example-site", "b", "--set", "next=1"]),
        "untrusted"
    );
}

#[test]
fn credentials_in_a_source_are_never_printed() {
    let e = env();
    let repo = e.profile_repo();
    let url = "https://user:s3cret@example.invalid/acme/profile.git";
    // git rewrites the URL to the local repo, so nothing leaves the machine.
    // The stored URL has no credentials, so `update` reaches the repo through the plain one.
    let key = format!("url.{}.insteadOf", repo.display());
    let with_rewrite = |c: &mut Command| {
        c.env("GIT_CONFIG_COUNT", "2")
            .env("GIT_CONFIG_KEY_0", &key)
            .env("GIT_CONFIG_VALUE_0", url)
            .env("GIT_CONFIG_KEY_1", &key)
            .env(
                "GIT_CONFIG_VALUE_1",
                "https://example.invalid/acme/profile.git",
            );
    };
    let mut all = String::new();
    for args in [
        vec!["profile", "add", url],
        vec!["profile", "ls"],
        vec!["profile", "show", "example-site"],
        vec!["--yes", "create", "example-site", "a", "--set", "next=1"],
        vec!["profile", "update", "--dry-run"],
    ] {
        let mut c = e.jig();
        with_rewrite(&mut c);
        let out = c.args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        all += &String::from_utf8_lossy(&out.stdout);
        all += &String::from_utf8_lossy(&out.stderr);
        let mut c = e.jig();
        with_rewrite(&mut c);
        let out = c.arg("--json").args(&args).output().unwrap();
        all += &String::from_utf8_lossy(&out.stdout);
    }
    assert!(all.contains("example.invalid"), "{all}");
    assert!(!all.contains("s3cret"), "{all}");
    // Nor stored.
    let stored = fs::read_to_string(e.p().join("state/profiles.json")).unwrap();
    assert!(
        !stored.contains("s3cret") && stored.contains("example.invalid"),
        "{stored}"
    );
    // A failing clone doesn't echo it either.
    let out = e
        .jig()
        .args(["profile", "add", "https://user:s3cret@127.0.0.1:1/x.git"])
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(!String::from_utf8_lossy(&out.stderr).contains("s3cret"));
}

#[test]
fn create_without_a_terminal_still_needs_a_name() {
    let e = env();
    e.jig().args(["create"]).assert().code(2);
}

#[test]
fn repo_text_is_escaped_when_shown() {
    let e = env();
    let repo = e.profile_repo();
    e.ok(&["profile", "add", s(&repo)]);
    // A file name with an escape sequence, and a `when` on a text answer holding one.
    fs::write(repo.join("evil\x1b[2Kname"), "x").unwrap();
    let m = fs::read_to_string(repo.join("jig-template.toml")).unwrap();
    fs::write(
        repo.join("jig-template.toml"),
        m + "\n[[steps]]\nrun = [\"echo\"]\nwhen = { description = \"a\\u001b[2Kb\" }\n",
    )
    .unwrap();
    commit_all(&repo, "evil");
    let out = e
        .jig()
        .args(["profile", "update", "--dry-run"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!text.contains('\x1b'), "{text:?}");
    assert!(text.contains("\\u{1b}"), "{text:?}");
}
