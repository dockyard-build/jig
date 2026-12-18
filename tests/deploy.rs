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

/// A fake CLI in `bin` that appends its argv to `<name>.log`. `outs` are printed one per call
/// (the last repeats).
#[cfg(unix)]
fn fake(bin: &Path, name: &str, outs: &[&str]) {
    let mut body = String::from("#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.log\"\nn=0\n");
    body.push_str(
        "[ -f \"$0.n\" ] && read -r n < \"$0.n\"\nprintf '%s\\n' $((n + 1)) > \"$0.n\"\n",
    );
    for (i, o) in outs.iter().enumerate() {
        let test = if i + 1 == outs.len() {
            String::new()
        } else {
            format!("[ \"$n\" = {i} ] && ")
        };
        body.push_str(&format!("{test}{{ printf '%s\\n' '{o}'; exit 0; }}\n"));
    }
    write_exec(&bin.join(name), body);
}

#[cfg(unix)]
fn log(bin: &Path, name: &str) -> String {
    std::fs::read_to_string(bin.join(format!("{name}.log"))).unwrap_or_default()
}

#[cfg(unix)]
fn write_exec(p: &Path, body: String) {
    use std::os::unix::fs::PermissionsExt;
    // `sh` ops (vercel status) look `sh` up on the restricted PATH.
    let _ = std::os::unix::fs::symlink("/bin/sh", p.parent().unwrap().join("sh"));
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn vercel_rollback_passes_the_target() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "vercel", &[""]);
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "vercel", "rollback", "dpl_1"])
        .assert()
        .success();
    assert_eq!(log(d.path(), "vercel"), "rollback dpl_1\n");
}

#[test]
fn fly_rollback_is_unsupported() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "fly", "rollback"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "`rollback` is not supported by deploy provider `fly`",
        ));
}

#[cfg(unix)]
#[test]
fn netlify_prod_runs_the_prod_op() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "netlify", &[""]);
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "netlify", "--prod"])
        .assert()
        .success();
    assert_eq!(log(d.path(), "netlify"), "deploy --prod\n");
}

#[cfg(unix)]
#[test]
fn env_reaches_vercel_as_target() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "vercel", &[""]);
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "vercel", "--env", "staging"])
        .assert()
        .success();
    assert_eq!(log(d.path(), "vercel"), "deploy --target staging\n");
}

#[test]
fn dry_run_json_is_exactly_provider_and_argv() {
    let d = tempfile::tempdir().unwrap();
    let out = jig(d.path(), d.path(), d.path())
        .args(["--json", "deploy", "--provider", "vercel", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(
        v,
        serde_json::json!({"provider": "vercel", "argv": ["vercel", "deploy"]})
    );
}

#[cfg(unix)]
#[test]
fn exec_provider_url_is_printed() {
    let d = tempfile::tempdir().unwrap();
    exec_provider(
        d.path(),
        "demo",
        &[r#"{"ok":true,"result":{"url":"https://x.example","state":"ready"}}"#],
    );
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "demo"])
        .assert()
        .success()
        .stdout("https://x.example\n");
}

/// A `jig-provider-deploy-<name>` answering each call with the next of `resps`.
#[cfg(unix)]
fn exec_provider(bin: &Path, name: &str, resps: &[&str]) {
    let bin_name = format!("jig-provider-deploy-{name}");
    let describe = r#"{"kind":"deploy","name":"x","ops":["deploy","status"],"protocol":1}"#;
    let mut body = format!(
        "#!/bin/sh\nif [ \"$1\" = --jig-describe ]; then printf '%s\\n' '{describe}'; exit 0; fi\nread -r _\n"
    );
    body.push_str(
        "n=0\n[ -f \"$0.n\" ] && read -r n < \"$0.n\"\nprintf '%s\\n' $((n + 1)) > \"$0.n\"\n",
    );
    for (i, r) in resps.iter().enumerate() {
        let test = if i + 1 == resps.len() {
            String::new()
        } else {
            format!("[ \"$n\" = {i} ] && ")
        };
        body.push_str(&format!("{test}{{ printf '%s\\n' '{r}'; exit 0; }}\n"));
    }
    write_exec(&bin.join(bin_name), body);
}

#[cfg(unix)]
#[test]
fn status_maps_vercel_fly_and_netlify_output() {
    let d = tempfile::tempdir().unwrap();
    let cases = [
        ("vercel", "    status      ● Ready", "ready"),
        ("vercel", "    status      ● Building", "building"),
        ("vercel", "    status      ● Error", "error"),
        ("vercel", "garbage", "unknown"),
        (
            "fly",
            r#"{"Machines":[{"state":"started"},{"state":"started"}]}"#,
            "ready",
        ),
        (
            "fly",
            r#"{"Machines":[{"state":"started"},{"state":"stopped"}]}"#,
            "unknown",
        ),
        (
            "fly",
            r#"{"Machines":[{"state":"started"},{"state":"failed"}]}"#,
            "error",
        ),
        (
            "fly",
            r#"{"Machines":[{"state":"started"},{"state":"starting"}]}"#,
            "building",
        ),
        ("netlify", r#"{"siteData":{"site-name":"s"}}"#, "ready"),
        ("netlify", "not json", "unknown"),
    ];
    for (prov, out, want) in cases {
        fake(d.path(), prov, &[out]);
        let args: &[&str] = if prov == "vercel" {
            &["status", "dpl_1"]
        } else {
            &["status"]
        };
        let o = jig(d.path(), d.path(), d.path())
            .args(["--json", "deploy", "--provider", prov])
            .args(args)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        let v: Value = serde_json::from_slice(&o).unwrap();
        assert_eq!(v["state"], want, "{prov}: {out}");
        assert_eq!(v["provider"], prov);
        assert!(v.get("raw").is_some());
    }
}

#[cfg(unix)]
#[test]
fn wait_polls_until_ready() {
    let d = tempfile::tempdir().unwrap();
    fake(
        d.path(),
        "vercel",
        &["status ● Building", "status ● Building", "status ● Ready"],
    );
    let out = jig(d.path(), d.path(), d.path())
        .args([
            "--json",
            "deploy",
            "--provider",
            "vercel",
            "wait",
            "dpl_1",
            "--interval",
            "1ms",
        ])
        .assert()
        .success()
        .stderr(predicate::str::contains("building"))
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["state"], "ready");
    assert_eq!(v["provider"], "vercel");
    assert!(v["elapsed_ms"].is_u64());
    assert_eq!(log(d.path(), "vercel").lines().count(), 3);
}

#[cfg(unix)]
#[test]
fn wait_fails_on_error_state() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "vercel", &["status ● Error"]);
    let out = jig(d.path(), d.path(), d.path())
        .args([
            "--json",
            "deploy",
            "--provider",
            "vercel",
            "wait",
            "dpl_1",
            "--interval",
            "1ms",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["error"]["code"], "deploy_failed");
}

#[cfg(unix)]
#[test]
fn wait_times_out() {
    let d = tempfile::tempdir().unwrap();
    fake(d.path(), "vercel", &["status ● Building"]);
    let out = jig(d.path(), d.path(), d.path())
        .args([
            "--json",
            "deploy",
            "--provider",
            "vercel",
            "wait",
            "dpl_1",
            "--interval",
            "5ms",
            "--timeout",
            "40ms",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["error"]["code"], "timeout");
}

#[cfg(unix)]
#[test]
fn wait_uses_exec_provider_state() {
    let d = tempfile::tempdir().unwrap();
    exec_provider(
        d.path(),
        "demo",
        &[
            r#"{"ok":true,"result":{"state":"building"}}"#,
            r#"{"ok":true,"result":{"state":"ready"}}"#,
        ],
    );
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "demo", "wait", "--interval", "1ms"])
        .assert()
        .success();
}

#[cfg(unix)]
#[test]
fn custom_capture_template_is_not_streamed() {
    let d = tempfile::tempdir().unwrap();
    std::fs::write(
        d.path().join("config.toml"),
        "[providers.deploy.cap]\nstatus = { argv = [\"echo\", \"{\\\"state\\\":\\\"ready\\\"}\"], capture = true }\n",
    )
    .unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let out = jig(d.path(), d.path(), Path::new(&path))
        .args(["--json", "deploy", "--provider", "cap", "status"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["state"], "ready");
    assert_eq!(v["raw"]["state"], "ready");
}

#[cfg(unix)]
fn fake_raw(bin: &Path, name: &str, body: &str) {
    write_exec(&bin.join(name), format!("#!/bin/sh\n{body}\n"));
}

#[cfg(unix)]
fn wait_json(d: &Path, prov: &str, extra: &[&str]) -> assert_cmd::assert::Assert {
    jig(d, d, d)
        .args(["--json", "deploy", "--provider", prov, "wait", "dpl_1"])
        .args(extra)
        .assert()
}

#[test]
fn env_without_a_way_to_use_it_fails() {
    let d = tempfile::tempdir().unwrap();
    let out = jig(d.path(), d.path(), d.path())
        .args(["--json", "deploy", "--provider", "fly", "--env", "staging"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["error"]["code"], "env_unsupported");
    assert!(v["error"]["hint"].is_string());
}

#[test]
fn flag_like_env_is_a_usage_error() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "vercel", "--env=--evil"])
        .assert()
        .code(2);
}

#[cfg(unix)]
#[test]
fn vercel_status_reads_stderr() {
    let d = tempfile::tempdir().unwrap();
    fake_raw(d.path(), "vercel", "echo '  status  ● Ready' >&2");
    let out = jig(d.path(), d.path(), d.path())
        .args([
            "--json",
            "deploy",
            "--provider",
            "vercel",
            "status",
            "dpl_1",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["state"], "ready");
}

#[cfg(unix)]
#[test]
fn wait_survives_transient_poll_failures() {
    let d = tempfile::tempdir().unwrap();
    fake_raw(
        d.path(),
        "vercel",
        "n=0; [ -f \"$0.n\" ] && read -r n < \"$0.n\"\nprintf '%s\\n' $((n + 1)) > \"$0.n\"\n[ \"$n\" -lt 2 ] && exit 1\necho '● Ready'",
    );
    wait_json(d.path(), "vercel", &["--interval", "1ms"])
        .success()
        .stderr(predicate::str::contains("status poll failed (2/3)"));
}

#[cfg(unix)]
#[test]
fn wait_aborts_after_three_failed_polls() {
    let d = tempfile::tempdir().unwrap();
    fake_raw(d.path(), "vercel", "exit 1");
    let out = wait_json(d.path(), "vercel", &["--interval", "1ms"])
        .code(1)
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["error"]["code"], "provider_failed");
}

#[test]
fn wait_aborts_at_once_when_the_cli_is_missing() {
    let d = tempfile::tempdir().unwrap();
    let out = jig(d.path(), d.path(), d.path())
        .args([
            "--json",
            "deploy",
            "--provider",
            "fly",
            "wait",
            "--interval",
            "1ms",
        ])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("(1/3)").not())
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["error"]["code"], "provider_failed");
}

#[cfg(unix)]
#[test]
fn a_hung_status_call_cannot_outlast_the_timeout() {
    let d = tempfile::tempdir().unwrap();
    fake_raw(d.path(), "fly", "/bin/sleep 5");
    let t = std::time::Instant::now();
    let out = jig(d.path(), d.path(), d.path())
        .args([
            "--json",
            "deploy",
            "--provider",
            "fly",
            "wait",
            "--interval",
            "5ms",
            "--timeout",
            "300ms",
        ])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    assert!(t.elapsed() < std::time::Duration::from_secs(4));
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["error"]["code"], "timeout");
}

#[cfg(unix)]
#[test]
fn captured_stdout_over_16_mib_fails() {
    let d = tempfile::tempdir().unwrap();
    fake_raw(d.path(), "fly", "/usr/bin/head -c 20000000 /dev/zero");
    jig(d.path(), d.path(), d.path())
        .args(["deploy", "--provider", "fly", "status"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("more than 16 MiB"));
}
