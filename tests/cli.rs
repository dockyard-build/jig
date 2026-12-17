use assert_cmd::Command;
use predicates::prelude::*;

fn thunk() -> Command {
    Command::cargo_bin("thunk").unwrap()
}

#[test]
fn help_lists_commands() {
    thunk()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("config"));
}

#[test]
fn json_error_is_one_document() {
    let dir = tempfile::tempdir().unwrap();
    let out = thunk()
        .current_dir(dir.path())
        .env("THUNK_CONFIG", dir.path().join("c.toml"))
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
    thunk().arg("config").assert().code(2);
}

#[test]
fn json_test_perf_failure_is_one_document() {
    // Port 1 on localhost refuses connections, so no responses arrive.
    let out = thunk()
        .args(["--json", "test-perf", "http://127.0.0.1:1", "-d", "1s"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let v: serde_json::Value = serde_json::from_slice(&out).expect("exactly one JSON document");
    assert!(v["error"]["message"].is_string());
}
