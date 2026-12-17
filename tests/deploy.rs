use std::path::Path;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

/// A `jig` with isolated config in `home`, run in `cwd`, with only `path` on PATH.
fn jig(cwd: &Path, home: &Path, path: &Path) -> Command {
    let mut c = Command::cargo_bin("jig").unwrap();
    c.current_dir(cwd)
        .env("PATH", path)
        .env("JIG_DATA_DIR", home.join("data"))
        .env("JIG_STATE_DIR", home.join("state"))
        .env("JIG_CONFIG", home.join("config.toml"));
    c
}

#[test]
fn dry_run_prints_argv() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), d.path())
        .args([
            "deploy",
            "--provider",
            "vercel",
            "--dry-run",
            "--prod",
            "--",
            "--yes",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("vercel deploy --yes --prod"));
}

#[test]
fn dry_run_json_has_provider_and_argv() {
    let d = tempfile::tempdir().unwrap();
    let out = jig(d.path(), d.path(), d.path())
        .args(["--json", "deploy", "--provider", "netlify", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["provider"], "netlify");
    assert_eq!(v["argv"], serde_json::json!(["netlify", "deploy"]));
}

#[test]
fn config_provider_is_used() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("config.toml"),
        "[deploy]\nprovider = \"fly\"\n",
    )
    .unwrap();
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("fly deploy"));
}

#[test]
fn custom_global_template_provider_runs() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("config.toml"),
        "[providers.deploy.echo]\ndeploy = [\"echo\", \"deployed\", \"{{args}}\"]\n",
    )
    .unwrap();
    let path = std::env::var_os("PATH").unwrap();
    jig(d.path(), d.path(), Path::new(&path))
        .args(["deploy", "--provider", "echo", "--", "now"])
        .assert()
        .success()
        .stdout(predicate::str::contains("deployed now"));
}

#[test]
fn failing_deploy_cli_exits_non_zero() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("config.toml"),
        "[providers.deploy.bad]\ndeploy = [\"false\"]\n",
    )
    .unwrap();
    let path = std::env::var_os("PATH").unwrap();
    jig(d.path(), d.path(), Path::new(&path))
        .args(["deploy", "--provider", "bad"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("exited with 1"));
}

#[test]
fn missing_cli_hint() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "fly"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("`fly` not found"));
}

#[test]
fn logs_without_target_names_the_missing_arg() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "vercel", "logs"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("target"));
}

#[test]
fn unknown_provider_lists_available() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "nope"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("available: fly, netlify, vercel"));
}

#[test]
fn unset_provider_errors_with_hint_when_not_interactive() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), d.path())
        .arg("deploy")
        .assert()
        .failure()
        .stderr(predicate::str::contains("deploy.provider"));
}
