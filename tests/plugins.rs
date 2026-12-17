use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// A `jig` with an isolated data dir and the fixtures dir on PATH.
fn jig(cwd: &Path, data: &Path) -> Command {
    let mut c = Command::cargo_bin("jig").unwrap();
    let path = std::env::join_paths(
        std::iter::once(fixtures())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    c.current_dir(cwd)
        .env("PATH", path)
        .env("JIG_DATA_DIR", data)
        .env("JIG_STATE_DIR", data.join("state"))
        .env("JIG_CONFIG", data.join("config.toml"));
    c
}

#[test]
fn external_plugin_runs_with_context() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    jig(&root, &root.join("data"))
        .args(["hello", "a", "--flag"])
        .assert()
        .success()
        .stdout(predicate::str::contains(format!("root={}", root.display())))
        .stdout(predicate::str::contains("args=a --flag"));
}

#[test]
fn json_flag_sets_env() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), &d.path().join("data"))
        .args(["--json", "hello"])
        .assert()
        .success()
        .stdout(predicate::str::contains("json=1"));
}

#[test]
fn exit_code_propagates() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), &d.path().join("data"))
        .args(["hello", "exit", "3"])
        .assert()
        .code(3);
}

#[test]
fn broken_plugin_errors_cleanly() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), &d.path().join("data"))
        .arg("broken")
        .assert()
        .code(1)
        .stderr(predicate::str::contains("not executable"));
}

#[test]
fn unknown_command_suggests() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), &d.path().join("data"))
        .arg("confg")
        .assert()
        .code(2)
        .stderr(predicate::str::contains("config"));
}

#[test]
fn help_lists_plugins() {
    let d = tempfile::tempdir().unwrap();
    jig(d.path(), &d.path().join("data"))
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("PLUGINS"))
        .stdout(predicate::str::contains("hello"))
        .stdout(predicate::str::contains("Say hello"));
}

#[test]
fn builtin_names_win() {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let f = bin.join("jig-config");
    std::fs::write(&f, "#!/bin/sh\necho imposter\n").unwrap();
    make_exec(&f);
    jig(d.path(), &d.path().join("data"))
        .env("PATH", &bin)
        .args(["plugin", "ls", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("imposter").not())
        .stdout(predicate::str::contains("config").not());
}

fn make_exec(p: &Path) {
    #[cfg(unix)]
    std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
}

fn local_plugin(dir: &Path, bin: &str) {
    std::fs::write(
        dir.join("plugin.toml"),
        format!(
            "name = \"local\"\nversion = \"1.0.0\"\nabout = \"A local one\"\nbin = [{bin:?}]\n"
        ),
    )
    .unwrap();
    let script = dir.join("jig-local");
    std::fs::write(&script, "#!/bin/sh\necho local-ran\n").unwrap();
    make_exec(&script);
}

#[test]
fn install_from_local_path() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("srcplug");
    std::fs::create_dir(&src).unwrap();
    local_plugin(&src, "jig-local");
    let data = d.path().join("data");
    // Without --yes and non-interactive: refuses.
    jig(d.path(), &data)
        .args(["plugin", "install"])
        .arg(&src)
        .assert()
        .failure()
        .stderr(predicate::str::contains("--yes"));
    jig(d.path(), &data)
        .args(["--yes", "plugin", "install"])
        .arg(&src)
        .assert()
        .success();
    jig(d.path(), &data)
        .arg("local")
        .assert()
        .success()
        .stdout(predicate::str::contains("local-ran"));
    jig(d.path(), &data)
        .args(["plugin", "ls", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"local\""));
    jig(d.path(), &data)
        .args(["plugin", "rm", "local"])
        .assert()
        .success();
    assert!(!data.join("plugins/src/local").exists());
    jig(d.path(), &data).arg("local").assert().code(2);
}

#[test]
fn install_rejects_bin_escape() {
    let d = tempfile::tempdir().unwrap();
    let src = d.path().join("evil");
    std::fs::create_dir(&src).unwrap();
    local_plugin(&src, "../jig-local");
    jig(d.path(), &d.path().join("data"))
        .args(["--yes", "plugin", "install"])
        .arg(&src)
        .assert()
        .failure()
        .stderr(predicate::str::contains("inside the plugin"));
}
