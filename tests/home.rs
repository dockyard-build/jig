use predicates::prelude::*;
use std::process::Command as Std;

use assert_cmd::Command;

fn repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["-c", "init.defaultBranch=main", "init", "-q"][..],
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-qm",
            "i",
            "--allow-empty",
        ],
    ] {
        assert!(
            Std::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
    }
    dir
}

fn jig(dir: &std::path::Path) -> Command {
    let mut c = Command::cargo_bin("jig").unwrap();
    c.current_dir(dir)
        .env("JIG_STATE_DIR", dir.join("state"))
        .env("JIG_CONFIG", dir.join("c.toml"))
        .env("JIG_NO_UPDATE_CHECK", "1");
    c
}

#[test]
fn bare_json_is_one_document_with_the_home_fields() {
    let dir = repo();
    let out = jig(dir.path())
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["branch"]["name"], "main");
    assert!(v["project"]["root"].is_string());
    assert!(v["project"]["name"].is_string());
    assert!(v["agents"].as_array().unwrap().is_empty());
    assert!(v["ports"].is_array());
    assert!(v["warnings"].is_array());
}

#[test]
fn bare_non_tty_prints_the_commands_plain_and_exits_0() {
    let dir = repo();
    jig(dir.path())
        .assert()
        .success()
        .stdout(predicates::str::contains("Daily"))
        .stdout(predicates::str::contains("config"))
        .stdout(predicates::str::contains("\x1b").not());
}

#[test]
fn bare_json_outside_a_repo_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let out = jig(dir.path())
        .arg("--json")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert!(v["branch"].is_null());
}
