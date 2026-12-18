// The plugins and providers these tests run are shell scripts.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::Command as Std;

use assert_cmd::Command;
use predicates::prelude::*;
use serde_json::Value;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// A `jig` with isolated config/data/state, `extra` then the fixtures dir on PATH.
fn jig(cwd: &Path, home: &Path, extra: &[&Path]) -> Command {
    Command::from_std(jig_std(cwd, home, extra))
}

fn jig_std(cwd: &Path, home: &Path, extra: &[&Path]) -> Std {
    let mut c = Std::new(assert_cmd::cargo::cargo_bin("jig"));
    let path = std::env::var_os("PATH").unwrap();
    let dirs = extra
        .iter()
        .map(|p| p.to_path_buf())
        .chain([fixtures()])
        .chain(std::env::split_paths(&path));
    c.current_dir(cwd)
        .env("PATH", std::env::join_paths(dirs).unwrap())
        .env("JIG_DATA_DIR", home.join("data"))
        .env("JIG_STATE_DIR", home.join("state"))
        .env("JIG_CONFIG", home.join("config.toml"));
    c
}

fn global(home: &Path, toml: &str) {
    std::fs::write(home.join("config.toml"), toml).unwrap();
}

fn script(dir: &Path, name: &str, body: &str) {
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

fn json_out(c: &mut Command) -> Value {
    let out = c.assert().success().get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

fn json_err(c: &mut Command) -> Value {
    let out = c.assert().code(1).get_output().stdout.clone();
    serde_json::from_slice(&out).unwrap()
}

#[test]
fn template_args_are_literal() {
    let d = tempfile::tempdir().unwrap();
    global(
        d.path(),
        "[providers.deploy.lit]\ndeploy = [\"printf\", \"%s|\", \"{{args}}\"]\n",
    );
    jig(d.path(), d.path(), &[])
        .args(["provider", "call", "deploy", "lit", "deploy", "--"])
        .args(["a b", "c;d", "$(x)", "é"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("a b|c;d|$(x)|é|"));
}

#[test]
fn template_string_is_split_before_substitution() {
    let d = tempfile::tempdir().unwrap();
    global(
        d.path(),
        "[providers.deploy.s]\ndeploy = \"printf '%s|' {{who}} '{{who}}'\"\n",
    );
    jig(d.path(), d.path(), &[])
        .args(["provider", "call", "deploy", "s", "deploy"])
        .args(["--params", r#"{"who":"x y; rm -rf z"}"#])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("x y; rm -rf z|x y; rm -rf z|"));
}

#[test]
fn template_missing_var_is_an_error() {
    let d = tempfile::tempdir().unwrap();
    global(
        d.path(),
        "[providers.deploy.m]\ndeploy = [\"echo\", \"{{region}}\"]\n",
    );
    jig(d.path(), d.path(), &[])
        .args(["provider", "call", "deploy", "m", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("region"));
}

#[test]
fn template_unsupported_op() {
    let d = tempfile::tempdir().unwrap();
    global(d.path(), "[providers.deploy.m]\ndeploy = [\"true\"]\n");
    let v = json_err(
        jig(d.path(), d.path(), &[]).args(["--json", "provider", "call", "deploy", "m", "logs"]),
    );
    assert_eq!(v["error"]["code"], "unsupported");
}

#[test]
fn template_sh_gets_env_not_interpolation() {
    let d = tempfile::tempdir().unwrap();
    global(
        d.path(),
        "[providers.deploy.sh]\ndeploy = { sh = 'printf \"<%s>\" \"$JIG_VAR_WHO\" \"$@\"' }\n",
    );
    jig(d.path(), d.path(), &[])
        .args(["provider", "call", "deploy", "sh", "deploy"])
        .args(["--params", r#"{"who":"$(echo pwned)"}"#, "--", "`id`"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("<$(echo pwned)><`id`>"));
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Std::new("git")
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

#[test]
fn project_template_requires_trust() {
    let home = tempfile::tempdir().unwrap();
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "-q"]);
    std::fs::write(
        repo.path().join("jig.toml"),
        "[providers.deploy.p]\ndeploy = [\"echo\", \"project-ran\"]\n",
    )
    .unwrap();
    jig(repo.path(), home.path(), &[])
        .args(["provider", "call", "deploy", "p", "deploy"])
        .assert()
        .code(1)
        .stdout(predicate::str::contains("project-ran").not())
        .stderr(predicate::str::contains("trust"));
    jig(repo.path(), home.path(), &[])
        .args(["--yes", "trust"])
        .assert()
        .success();
    jig(repo.path(), home.path(), &[])
        .args(["provider", "call", "deploy", "p", "deploy"])
        .assert()
        .success()
        .stdout(predicate::str::contains("project-ran"));
}

#[test]
fn exec_provider_roundtrip() {
    let d = tempfile::tempdir().unwrap();
    let v = json_out(
        jig(d.path(), d.path(), &[])
            .args(["--json", "provider", "call", "deploy", "echo", "status"])
            .args(["--params", r#"{"x":1}"#]),
    );
    let r = &v["result"];
    assert_eq!(r["protocol"], 1);
    assert_eq!(r["kind"], "deploy");
    assert_eq!(r["op"], "status");
    assert_eq!(r["params"]["x"], 1);
    assert_eq!(r["context"]["json"], true);
    assert_eq!(r["context"]["dry_run"], false);
    assert!(r["context"]["project_root"].is_string());
    assert!(r["context"]["jig_version"].is_string());
    assert_eq!(v["events"], serde_json::json!([]));
}

#[test]
fn exec_provider_bad_json_errors() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(
        &bin,
        "jig-provider-deploy-bad",
        "cat >/dev/null\necho 'not json'\nexit 3\n",
    );
    jig(d.path(), d.path(), &[&bin])
        .args(["provider", "call", "deploy", "bad", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("jig-provider-deploy-bad"))
        .stderr(predicate::str::contains("3"));
    script(&bin, "jig-provider-deploy-empty", "exit 0\n");
    jig(d.path(), d.path(), &[&bin])
        .args(["provider", "call", "deploy", "empty", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("jig-provider-deploy-empty"));
}

#[test]
fn exec_provider_error_response_surfaces() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(
        &bin,
        "jig-provider-deploy-no",
        "cat >/dev/null\necho '{\"ok\":false,\"error\":{\"message\":\"token expired\",\"code\":\"auth\",\"hint\":\"log in again\"}}'\nexit 1\n",
    );
    let v = json_err(
        jig(d.path(), d.path(), &[&bin])
            .args(["--json", "provider", "call", "deploy", "no", "deploy"]),
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("token expired")
    );
    assert_eq!(v["error"]["code"], "auth");
    assert_eq!(v["error"]["hint"], "log in again");
}

#[test]
fn exec_provider_events_forwarded() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(
        &bin,
        "jig-provider-deploy-ev",
        "cat >/dev/null\necho '{\"event\":\"progress\",\"message\":\"uploading\"}'\necho '{\"event\":\"progress\",\"pct\":50}'\necho '{\"ok\":true,\"result\":{\"url\":\"u\"}}'\n",
    );
    jig(d.path(), d.path(), &[&bin])
        .args(["provider", "call", "deploy", "ev", "deploy"])
        .assert()
        .success()
        .stderr(predicate::str::contains("uploading"))
        .stderr(predicate::str::contains("\"pct\":50"))
        .stdout(predicate::str::contains("uploading").not());
    let v = json_out(
        jig(d.path(), d.path(), &[&bin])
            .args(["--json", "provider", "call", "deploy", "ev", "deploy"]),
    );
    assert_eq!(v["result"]["url"], "u");
    assert_eq!(v["events"].as_array().unwrap().len(), 2);
    assert_eq!(v["events"][0]["message"], "uploading");
}

#[test]
fn exec_provider_output_is_capped() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(
        &bin,
        "jig-provider-deploy-big",
        "cat >/dev/null\nhead -c 20000000 /dev/zero | tr '\\0' 'x'\n",
    );
    jig(d.path(), d.path(), &[&bin])
        .args(["provider", "call", "deploy", "big", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("MiB"));
}

#[test]
fn unknown_provider_lists_available() {
    let d = tempfile::tempdir().unwrap();
    global(d.path(), "[providers.deploy.lit]\ndeploy = [\"true\"]\n");
    jig(d.path(), d.path(), &[])
        .args(["provider", "call", "deploy", "nope", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("nope"))
        .stderr(predicate::str::contains("lit"))
        .stderr(predicate::str::contains("echo"));
}

#[test]
fn provider_names_cannot_escape() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), &[])
        .args(["provider", "call", "deploy", "../echo", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("provider name"));
}

#[test]
fn provider_ls_shows_origins() {
    let d = tempfile::tempdir().unwrap();
    global(d.path(), "[providers.deploy.lit]\ndeploy = [\"true\"]\n");
    let v = json_out(
        jig(d.path(), d.path(), &[]).args(["--json", "provider", "ls", "--kind", "deploy"]),
    );
    let rows = v.as_array().unwrap();
    let find = |n: &str| rows.iter().find(|r| r["name"] == n).cloned().unwrap();
    assert_eq!(find("lit")["origin"], "global");
    assert_eq!(find("echo")["origin"], "executable");
    assert_eq!(find("echo")["ops"], serde_json::json!(["deploy", "status"]));
}

#[test]
fn provider_new_sh_skeleton_works() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("out");
    std::fs::create_dir(&out).unwrap();
    jig(d.path(), d.path(), &[])
        .args(["provider", "new", "deploy", "demo", "--dir"])
        .arg(&out)
        .assert()
        .success();
    let f = out.join("jig-provider-deploy-demo");
    #[cfg(unix)]
    std::fs::set_permissions(&f, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    let v = json_out(
        jig(d.path(), d.path(), &[&out])
            .args(["--json", "provider", "call", "deploy", "demo", "deploy"]),
    );
    assert_eq!(v["result"], serde_json::json!({}));
    let v = json_out(jig(d.path(), d.path(), &[&out]).args(["--json", "provider", "ls"]));
    assert!(v.as_array().unwrap().iter().any(|r| r["name"] == "demo"));
}

#[test]
fn provider_new_refuses_overwrite_and_supports_dry_run() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), &[])
        .args([
            "provider",
            "new",
            "deploy",
            "demo",
            "--lang",
            "python",
            "--dry-run",
        ])
        .assert()
        .success();
    assert!(!d.path().join("jig-provider-deploy-demo").exists());
    jig(d.path(), d.path(), &[])
        .args(["provider", "new", "deploy", "demo", "--lang", "python"])
        .assert()
        .success();
    jig(d.path(), d.path(), &[])
        .args(["provider", "new", "deploy", "demo"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("exists"));
}

#[test]
fn template_non_variable_braces_pass_through() {
    let d = tempfile::tempdir().unwrap();
    global(
        d.path(),
        "[providers.deploy.go]\ndeploy = [\"printf\", \"%s|\", \"{{.Names}}\", \"{{ json . }}\", \"{{who}}\"]\n\
         status = { sh = 'printf \"%s|\" \"{{.Status}}\"' }\n",
    );
    jig(d.path(), d.path(), &[])
        .args([
            "provider",
            "call",
            "deploy",
            "go",
            "deploy",
            "--params",
            r#"{"who":"w"}"#,
        ])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("{{.Names}}|{{ json . }}|w|"));
    jig(d.path(), d.path(), &[])
        .args(["provider", "call", "deploy", "go", "status"])
        .assert()
        .success()
        .stdout(predicate::str::starts_with("{{.Status}}|"));
}

#[test]
fn template_failure_exits_non_zero_with_result() {
    let d = tempfile::tempdir().unwrap();
    global(
        d.path(),
        "[providers.deploy.f]\ndeploy = [\"sh\", \"-c\", \"exit 4\"]\nstatus = [\"sh\", \"-c\", \"kill -9 $$\"]\n",
    );
    let v = json_err(
        jig(d.path(), d.path(), &[]).args(["--json", "provider", "call", "deploy", "f", "deploy"]),
    );
    assert_eq!(v["result"]["exit_code"], 4);
    let v = json_err(
        jig(d.path(), d.path(), &[]).args(["--json", "provider", "call", "deploy", "f", "status"]),
    );
    assert_eq!(v["result"]["exit_code"], Value::Null);
    jig(d.path(), d.path(), &[])
        .args(["provider", "call", "deploy", "f", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("exited with 4"));
}

#[test]
fn exec_provider_events_stream_before_exit() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;
    use std::time::Duration;

    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let marker = d.path().join("go");
    // Emits an event, then blocks until the test has seen it (or gives up after ~10s).
    script(
        &bin,
        "jig-provider-deploy-slow",
        "cat >/dev/null\necho '{\"event\":\"progress\",\"message\":\"step one\"}'\n\
         i=0; while [ ! -f \"$MARKER\" ]; do i=$((i+1)); [ $i -gt 200 ] && exit 9; sleep 0.05; done\n\
         echo '{\"ok\":true,\"result\":{}}'\n",
    );
    let mut child = jig_std(d.path(), d.path(), &[&bin])
        .args(["provider", "call", "deploy", "slow", "deploy"])
        .env("MARKER", &marker)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let err = child.stderr.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(err).lines().map_while(Result::ok) {
            let _ = tx.send(line);
        }
    });
    let seen = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(seen, "step one");
    assert!(
        child.try_wait().unwrap().is_none(),
        "event arrived only after exit"
    );
    std::fs::write(&marker, "").unwrap();
    assert!(child.wait().unwrap().success());
}

#[test]
fn exec_provider_events_kept_on_error() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(
        &bin,
        "jig-provider-deploy-half",
        "cat >/dev/null\necho '{\"event\":\"progress\",\"message\":\"built\"}'\n\
         echo '{\"ok\":false,\"error\":{\"message\":\"upload failed\"}}'\nexit 1\n",
    );
    let v = json_err(
        jig(d.path(), d.path(), &[&bin])
            .args(["--json", "provider", "call", "deploy", "half", "deploy"]),
    );
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("upload failed")
    );
    assert_eq!(v["error"]["code"], "provider_error");
    assert_eq!(v["events"][0]["message"], "built");
}

#[test]
fn exec_provider_non_event_before_response_errors() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(
        &bin,
        "jig-provider-deploy-chatty",
        "cat >/dev/null\necho 'some log'\necho '{\"ok\":true,\"result\":{}}'\n",
    );
    jig(d.path(), d.path(), &[&bin])
        .args(["provider", "call", "deploy", "chatty", "deploy"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("line 1 is not an event"));
}

#[test]
fn provider_new_sh_skeleton_rejects_unknown_op() {
    let d = tempfile::tempdir().unwrap();
    let out = d.path().join("out");
    std::fs::create_dir(&out).unwrap();
    jig(d.path(), d.path(), &[])
        .args(["provider", "new", "deploy", "demo", "--dir"])
        .arg(&out)
        .assert()
        .success();
    let v = json_err(
        jig(d.path(), d.path(), &[&out])
            .args(["--json", "provider", "call", "deploy", "demo", "frobnicate"])
            .args(["--params", r#"{"op":"deploy"}"#]),
    );
    assert_eq!(v["error"]["code"], "unsupported");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("frobnicate")
    );
}

#[test]
fn provider_new_rust_is_its_own_workspace() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), &[])
        .args(["provider", "new", "agent", "r", "--lang", "rust"])
        .assert()
        .success();
    let toml = std::fs::read_to_string(d.path().join("jig-provider-agent-r/Cargo.toml")).unwrap();
    assert!(toml.lines().any(|l| l.trim() == "[workspace]"), "{toml}");
}
