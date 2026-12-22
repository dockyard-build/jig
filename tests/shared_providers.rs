#![cfg(unix)]

//! `jig provider add|update|rm`: TOML providers shared through a registry. No network: the
//! registry is a local git repo.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Std;

use assert_cmd::Command;
use serde_json::Value;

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

fn commit_all(dir: &Path) {
    if !dir.join(".git").exists() {
        git(dir, &["init", "-q"]);
    }
    git(dir, &["add", "-A"]);
    git(dir, &["commit", "-q", "-m", "c"]);
}

const INDEX: &str = r#"version = 1

[[items]]
type = "provider"
name = "stamp"
kind = "deploy"
description = "Writes a file instead of deploying"
ops = { deploy = ["touch", "{{project_root}}/deployed-by-stamp"], status = ["true"] }

[[items]]
type = "provider"
name = "other"
kind = "secrets"
ops = { list = ["true"] }

[[items]]
type = "profile"
name = "site"
path = "site"
"#;

struct Env {
    d: tempfile::TempDir,
}

fn env() -> Env {
    let d = tempfile::tempdir().unwrap();
    let e = Env { d };
    let r = e.repo();
    fs::create_dir_all(r.join("site")).unwrap();
    fs::write(r.join("site/jig-template.toml"), "version = 1\n").unwrap();
    fs::write(r.join("jig-registry.toml"), INDEX).unwrap();
    commit_all(&r);
    fs::create_dir(e.d.path().join("work")).unwrap();
    e
}

impl Env {
    fn repo(&self) -> PathBuf {
        self.d.path().join("registry")
    }

    fn work(&self) -> PathBuf {
        self.d.path().join("work")
    }

    fn src(&self) -> String {
        self.repo().to_string_lossy().into_owned()
    }

    fn jig(&self) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        c.current_dir(self.work())
            .env("JIG_CONFIG", self.d.path().join("config.toml"))
            .env("JIG_STATE_DIR", self.d.path().join("state"))
            .env("JIG_DATA_DIR", self.d.path().join("data"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
        c
    }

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

    fn set_index(&self, text: &str) {
        fs::write(self.repo().join("jig-registry.toml"), text).unwrap();
        commit_all(&self.repo());
    }

    fn row(&self, name: &str) -> Value {
        let ls = self.ok(&["provider", "ls"]);
        ls.as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == name)
            .cloned()
            .unwrap_or(Value::Null)
    }
}

#[test]
fn add_lists_and_needs_approval_before_first_use() {
    let e = env();
    let dry = e.ok(&["provider", "add", &e.src(), "--dry-run"]);
    assert_eq!(dry["would_add"].as_array().unwrap().len(), 2);
    assert!(
        dry["would_add"][0]["ops"]
            .to_string()
            .contains("deployed-by-stamp")
    );
    assert!(e.row("stamp").is_null());

    let added = e.ok(&["provider", "add", &e.src()]);
    assert_eq!(added["added"].as_array().unwrap().len(), 2);
    let row = e.row("stamp");
    assert_eq!(row["origin"], "shared");
    let canon = e.repo().canonicalize().unwrap();
    assert_eq!(row["source"], canon.to_str().unwrap());
    assert_eq!(row["from"], row["source"]);

    // Not approved: refused without a terminal, nothing ran.
    assert_eq!(
        e.fails(&["provider", "call", "deploy", "stamp", "deploy"]),
        "untrusted"
    );
    assert!(!e.work().join("deployed-by-stamp").exists());
    e.ok(&["--yes", "provider", "call", "deploy", "stamp", "deploy"]);
    assert!(e.work().join("deployed-by-stamp").exists());
    // Approved: runs without --yes.
    fs::remove_file(e.work().join("deployed-by-stamp")).unwrap();
    e.ok(&["provider", "call", "deploy", "stamp", "deploy"]);
    assert!(e.work().join("deployed-by-stamp").exists());
}

#[test]
fn names_never_clash_and_shared_never_shadows_yours() {
    let e = env();
    // A built-in name.
    assert_eq!(
        e.fails(&["provider", "add", &e.src(), "stamp", "--as", "vercel"]),
        "name_taken"
    );
    // A name in your config.
    fs::write(
        e.d.path().join("config.toml"),
        "[providers.deploy.mine]\ndeploy = [\"touch\", \"{{project_root}}/deployed-by-config\"]\n",
    )
    .unwrap();
    assert_eq!(
        e.fails(&["provider", "add", &e.src(), "stamp", "--as", "mine"]),
        "name_taken"
    );
    // --as with several items.
    assert_eq!(
        e.fails(&["provider", "add", &e.src(), "--as", "x"]),
        "usage"
    );
    e.ok(&["provider", "add", &e.src(), "stamp"]);
    assert_eq!(
        e.fails(&["provider", "add", &e.src(), "stamp"]),
        "name_taken"
    );
    e.ok(&["provider", "add", &e.src(), "stamp", "--as", "stamp2"]);

    // Defined in your config after it was added: yours wins, without any approval.
    fs::write(
        e.d.path().join("config.toml"),
        "[providers.deploy.stamp]\ndeploy = [\"touch\", \"{{project_root}}/deployed-by-config\"]\n",
    )
    .unwrap();
    assert_eq!(e.row("stamp")["origin"], "global");
    e.ok(&["provider", "call", "deploy", "stamp", "deploy"]);
    assert!(e.work().join("deployed-by-config").exists());
    assert!(!e.work().join("deployed-by-stamp").exists());
}

#[test]
fn bad_items_and_sources_are_refused() {
    let e = env();
    // Not a provider item, or no such item.
    assert_eq!(e.fails(&["provider", "add", &e.src(), "site"]), "usage");
    assert_eq!(e.fails(&["provider", "add", &e.src(), "nope"]), "usage");
    for (ops, kind) in [
        ("{ launch = [\"x\"] }", "deploy"),
        ("{ deploy = 3 }", "deploy"),
        ("{ deploy = [] }", "deploy"),
        ("{ deploy = { sh = \"x\", argv = [\"y\"] } }", "deploy"),
        ("{ deploy = [\"echo\", \"\\u001b[2K\"] }", "deploy"),
        ("{ deploy = [\"x\"] }", "nope"),
        ("{}", "deploy"),
    ] {
        e.set_index(&format!(
            "version = 1\n[[items]]\ntype = \"provider\"\nname = \"bad\"\nkind = \"{kind}\"\nops = {ops}\n"
        ));
        assert_eq!(
            e.fails(&["provider", "add", &e.src()]),
            "bad_registry",
            "{ops} {kind}"
        );
    }
    // A single profile is not a registry.
    let p = e.d.path().join("single");
    fs::create_dir(&p).unwrap();
    fs::write(p.join("jig-template.toml"), "version = 1\nname = \"s\"\n").unwrap();
    commit_all(&p);
    assert_eq!(
        e.fails(&["provider", "add", &p.to_string_lossy()]),
        "no_providers"
    );
    assert!(e.row("bad").is_null());
}

#[test]
fn update_shows_changed_commands_and_they_need_approval_again() {
    let e = env();
    e.ok(&["provider", "add", &e.src(), "stamp"]);
    e.ok(&["--yes", "provider", "call", "deploy", "stamp", "status"]);
    let same = e.ok(&["provider", "update"]);
    assert_eq!(same["up_to_date"][0], "deploy stamp");

    // A new commit that leaves the ops alone: moves without asking, stays approved.
    fs::write(e.repo().join("README.md"), "hi\n").unwrap();
    commit_all(&e.repo());
    let moved = e.ok(&["provider", "update", "deploy", "stamp"]);
    assert_eq!(moved["updated"].as_array().unwrap().len(), 1);
    e.ok(&["provider", "call", "deploy", "stamp", "status"]);

    // Changed ops: shown, asked about, and approved afresh before use.
    e.set_index(&INDEX.replace("status = [\"true\"]", "status = [\"echo\", \"new\"]"));
    let dry = e.ok(&["provider", "update", "--dry-run"]);
    assert_eq!(dry["updates"][0]["ops_changed"], true);
    assert!(dry["updates"][0]["ops_after"].to_string().contains("new"));
    assert_eq!(e.fails(&["provider", "update"]), "confirmation_required");
    e.ok(&["--yes", "provider", "update"]);
    assert_eq!(
        e.fails(&["provider", "call", "deploy", "stamp", "status"]),
        "untrusted"
    );
    assert_eq!(
        e.fails(&["provider", "update", "deploy", "zzz"]),
        "unknown_provider"
    );
}

#[test]
fn rm_removes_the_provider_and_its_approval() {
    let e = env();
    e.ok(&["provider", "add", &e.src(), "stamp"]);
    e.ok(&["--yes", "provider", "call", "deploy", "stamp", "status"]);
    e.ok(&["provider", "rm", "deploy", "stamp", "--dry-run"]);
    assert_eq!(e.row("stamp")["origin"], "shared");
    e.ok(&["provider", "rm", "deploy", "stamp"]);
    assert!(e.row("stamp").is_null());
    assert_eq!(
        e.fails(&["provider", "call", "deploy", "stamp", "status"]),
        "unknown_provider"
    );
    assert_eq!(
        e.fails(&["provider", "rm", "deploy", "stamp"]),
        "unknown_provider"
    );
    let trust = fs::read_to_string(e.d.path().join("state/trust.json")).unwrap();
    assert!(!trust.contains("provider:deploy.stamp"), "{trust}");
}
