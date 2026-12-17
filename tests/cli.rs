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
