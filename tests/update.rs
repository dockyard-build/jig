#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use assert_cmd::Command;

/// Serves `body` to every request on a local port; returns the URL and the raw requests seen.
fn server(body: impl Into<String>) -> (String, Arc<Mutex<Vec<String>>>) {
    let body: String = body.into();
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/latest", l.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(vec![]));
    let log = seen.clone();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            log.lock()
                .unwrap()
                .push(String::from_utf8_lossy(&buf[..n]).into_owned());
            let _ = write!(
                s,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, seen)
}

const NOTICE: &str = "jig 99.0.0 is available";

/// `jig config path` with the update check forced on (test-only JIG_FORCE_UPDATE_CHECK).
fn jig(dir: &Path, url: &str) -> Command {
    let mut c = Command::cargo_bin("jig").unwrap();
    c.current_dir(dir)
        .env("JIG_STATE_DIR", dir.join("state"))
        .env("JIG_CONFIG", dir.join("c.toml"))
        .env("JIG_UPDATE_URL", url)
        .env("JIG_FORCE_UPDATE_CHECK", "1")
        .env_remove("CI")
        .env_remove("JIG_NO_UPDATE_CHECK")
        .args(["config", "path"]);
    c
}

fn wait_for(what: &str, mut ok: impl FnMut() -> bool) {
    for _ in 0..100 {
        if ok() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    panic!("timed out waiting for {what}");
}

fn stamp(dir: &Path) -> String {
    fs::read_to_string(dir.join("state/update-check.json")).unwrap_or_default()
}

/// Run once (which starts the detached refresh), then wait for the child to store `latest`.
fn refreshed(dir: &Path, url: &str) {
    jig(dir, url).assert().success();
    wait_for("the refresh to store a tag", || {
        stamp(dir).contains("\"latest\"") && !stamp(dir).contains("\"latest\": null")
    });
}

/// One run that starts a refresh against a server that never yields a usable tag, then one more
/// after the child has made its request; returns both runs' stderr.
fn bad_server_runs(dir: &Path, url: &str, seen: &Mutex<Vec<String>>) -> String {
    let mut all = String::from_utf8_lossy(&jig(dir, url).output().unwrap().stderr).into_owned();
    wait_for("the request", || !seen.lock().unwrap().is_empty());
    std::thread::sleep(std::time::Duration::from_millis(300));
    all += &String::from_utf8_lossy(&jig(dir, url).output().unwrap().stderr);
    assert_eq!(seen.lock().unwrap().len(), 1, "retried within the hour");
    all
}

#[test]
fn refresh_then_notice_then_no_more_requests() {
    let dir = tempfile::tempdir().unwrap();
    let (url, seen) = server(r#"{"tag_name":"v99.0.0"}"#);
    // The run that starts the refresh can't know the answer yet.
    refreshed(dir.path(), &url);
    assert_eq!(seen.lock().unwrap().len(), 1);
    {
        let lower = seen.lock().unwrap()[0].to_lowercase();
        assert!(lower.contains(&format!("user-agent: jig/{}", env!("CARGO_PKG_VERSION"))));
        assert!(!lower.contains("authorization"));
    }
    jig(dir.path(), &url)
        .assert()
        .success()
        .stderr(predicates::str::contains(NOTICE));
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(seen.lock().unwrap().len(), 1, "second run made a request");
}

#[test]
fn the_refresh_child_does_not_hold_the_parent_up() {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/latest", l.local_addr().unwrap());
    // Accepts and never answers: the child waits out its 2 s timeout.
    std::thread::spawn(move || {
        let _held: Vec<_> = l.incoming().collect();
    });
    let dir = tempfile::tempdir().unwrap();
    // Warm-up: the first exec of a fresh binary can be slow here, which isn't what is measured.
    jig(dir.path(), &url)
        .env("JIG_NO_UPDATE_CHECK", "1")
        .assert()
        .success();
    let t = std::time::Instant::now();
    jig(dir.path(), &url).assert().success();
    assert!(
        t.elapsed() < std::time::Duration::from_millis(1500),
        "{:?}",
        t.elapsed()
    );
}

#[test]
fn an_unreadable_stamp_heals() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir_all(dir.path().join("state")).unwrap();
    fs::write(dir.path().join("state/update-check.json"), "{garbage").unwrap();
    let (url, _seen) = server(r#"{"tag_name":"v99.0.0"}"#);
    refreshed(dir.path(), &url);
}

#[test]
fn no_notice_when_not_newer() {
    let dir = tempfile::tempdir().unwrap();
    let (url, seen) = server(r#"{"tag_name":"v0.0.1"}"#);
    assert!(!bad_server_runs(dir.path(), &url, &seen).contains("available"));
}

#[test]
fn hostile_tag_is_never_printed() {
    let dir = tempfile::tempdir().unwrap();
    let (url, seen) = server(r#"{"tag_name":"v99.0.0\u001b]0;pwned\u0007"}"#);
    let err = bad_server_runs(dir.path(), &url, &seen);
    assert!(
        !err.contains('\x1b') && !err.contains("available"),
        "{err:?}"
    );
}

#[test]
fn oversized_and_non_json_bodies_are_ignored() {
    for body in [
        format!(
            r#"{{"pad":"{}","tag_name":"v99.0.0"}}"#,
            "a".repeat(300 * 1024)
        ),
        "<html>not json</html>".to_string(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let (url, seen) = server(body);
        assert!(!bad_server_runs(dir.path(), &url, &seen).contains("available"));
    }
}

#[test]
fn silent_under_json_opt_out_and_ci() {
    let dir = tempfile::tempdir().unwrap();
    let (url, seen) = server(r#"{"tag_name":"v99.0.0"}"#);
    jig(dir.path(), &url)
        .arg("--json")
        .assert()
        .success()
        .stderr("");
    jig(dir.path(), &url)
        .env("JIG_NO_UPDATE_CHECK", "1")
        .assert()
        .success()
        .stderr("");
    jig(dir.path(), &url)
        .env("CI", "true")
        .assert()
        .success()
        .stderr("");
    std::fs::write(dir.path().join("c.toml"), "[update]\ncheck = false\n").unwrap();
    jig(dir.path(), &url).assert().success().stderr("");
    std::thread::sleep(std::time::Duration::from_millis(300)); // a refresh child would have asked
    assert_eq!(seen.lock().unwrap().len(), 0);
    assert!(!dir.path().join("state/update-check.json").exists());
}

#[test]
fn unreachable_server_is_silent() {
    let dir = tempfile::tempdir().unwrap();
    jig(dir.path(), "http://127.0.0.1:1/x")
        .assert()
        .success()
        .stderr("");
}

// ---- upgrade --self -------------------------------------------------------------------------

/// A fake executable named `name` in `bin` that appends its argv to `log`; `--prefix` answers `prefix`.
fn fake(bin: &Path, name: &str, log: &Path, prefix: &str) {
    fs::create_dir_all(bin).unwrap();
    let p = bin.join(name);
    fs::write(
        &p,
        format!(
            "#!/bin/sh\necho \"$@\" >> '{}'\n[ \"$1\" = --prefix ] && echo '{prefix}'\nexit 0\n",
            log.display()
        ),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
}

fn upgrade(dir: &Path, exe: &Path, args: &[&str], path: &Path) -> Command {
    let mut c = Command::new(exe);
    c.current_dir(dir)
        .env("PATH", format!("{}:/usr/bin:/bin", path.display()))
        .env("JIG_STATE_DIR", dir.join("state"))
        .env("JIG_NO_UPDATE_CHECK", "1")
        .env("CARGO_HOME", dir.join("nocargo"))
        .args(["upgrade", "--self"])
        .args(args);
    c
}

#[test]
fn upgrade_via_brew_runs_brew() {
    let dir = tempfile::tempdir().unwrap();
    let exe = Path::new(env!("CARGO_BIN_EXE_jig"));
    let (bin, log) = (dir.path().join("fakebin"), dir.path().join("log"));
    fake(&bin, "brew", &log, exe.parent().unwrap().to_str().unwrap());
    upgrade(dir.path(), exe, &["--dry-run"], &bin)
        .assert()
        .success()
        .stdout("brew upgrade dockyard-build/tap/jig\n");
    assert!(!fs::read_to_string(&log).unwrap().contains("upgrade"));
    upgrade(dir.path(), exe, &[], &bin)
        .assert()
        .success()
        .stderr(predicates::str::contains(
            "brew upgrade dockyard-build/tap/jig",
        ));
    assert!(
        fs::read_to_string(&log)
            .unwrap()
            .contains("upgrade dockyard-build/tap/jig")
    );
}

#[test]
fn upgrade_via_cargo_home_bin_runs_cargo() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("cargohome");
    fs::create_dir_all(home.join("bin")).unwrap();
    let exe = home.join("bin/jig");
    fs::copy(env!("CARGO_BIN_EXE_jig"), &exe).unwrap();
    let (bin, log) = (dir.path().join("fakebin"), dir.path().join("log"));
    fake(&bin, "cargo", &log, "");
    upgrade(dir.path(), &exe, &["--json", "--dry-run"], &bin)
        .env("CARGO_HOME", &home)
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "cargo install --locked --git https://github.com/dockyard-build/jig jig-cli",
        ));
    upgrade(dir.path(), &exe, &[], &bin)
        .env("CARGO_HOME", &home)
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&log).unwrap().trim(),
        "install --locked --git https://github.com/dockyard-build/jig jig-cli"
    );
}

#[test]
fn upgrade_elsewhere_prints_releases_url() {
    let dir = tempfile::tempdir().unwrap();
    let exe = Path::new(env!("CARGO_BIN_EXE_jig"));
    let empty = dir.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    upgrade(dir.path(), exe, &[], &empty)
        .assert()
        .success()
        .stdout(predicates::str::contains(
            "https://github.com/dockyard-build/jig/releases",
        ));
}

#[test]
fn upgrade_without_self_is_usage_error() {
    Command::cargo_bin("jig")
        .unwrap()
        .arg("upgrade")
        .assert()
        .code(2);
}
