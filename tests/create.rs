#![cfg(unix)] // fake tools are sh scripts

//! `jig create` with a manifest: questions, `--set`, conditions, versions, steps and approval.
//! No network: sources are local dirs or local bare repos, the npm registry a local stub.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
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

fn env() -> Env {
    let d = tempfile::tempdir().unwrap();
    let bin = d.path().join("bin");
    fs::create_dir(&bin).unwrap();
    // A fake pnpm that logs each call, one line per call.
    let pnpm = bin.join("pnpm");
    fs::write(&pnpm, "#!/bin/sh\necho \"$@\" >> \"$PWD/pnpm.log\"\n").unwrap();
    fs::set_permissions(&pnpm, fs::Permissions::from_mode(0o755)).unwrap();
    copy(Path::new(FIXTURE), &d.path().join("tpl"));
    Env { d, bin }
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
            .env("NO_PROXY", "*")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            // No registry unless a test starts one: a lookup fails fast instead of going online.
            .env("npm_config_registry", "http://127.0.0.1:1");
        c
    }

    fn read(&self, f: &str) -> String {
        fs::read_to_string(self.p().join(f)).unwrap()
    }

    fn json(&self, f: &str) -> Value {
        serde_json::from_str(&self.read(f)).unwrap()
    }

    /// The fixture as a bare repo, served over file://; returns the URL.
    fn remote(&self) -> String {
        let work = self.p().join("tpl");
        git(&work, &["init", "-q"]);
        git(&work, &["add", "-A"]);
        git(&work, &["commit", "-q", "-m", "init"]);
        let bare = self.p().join("tpl.git");
        git(
            self.p(),
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
        );
        format!("file://{}", bare.display())
    }

    fn push_change(&self, file: &str, body: &str) {
        let work = self.p().join("tpl");
        fs::write(work.join(file), body).unwrap();
        git(&work, &["commit", "-q", "-am", "change"]);
        git(
            &work,
            &[
                "push",
                "-q",
                self.p().join("tpl.git").to_str().unwrap(),
                "HEAD:main",
            ],
        );
    }
}

fn err_code(out: &[u8]) -> String {
    let v: Value = serde_json::from_slice(out).unwrap();
    v["error"]["code"].as_str().unwrap_or_default().to_string()
}

#[test]
fn defaults_render_filter_files_and_run_install_then_steps() {
    let e = env();
    let out = e
        .jig()
        .args(["--json", "create", "./tpl", "app", "--set", "next=15.0.0"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["answers"]["database"], "postgres");
    assert_eq!(doc["versions"]["next"], "15.0.0");
    let pkg = e.json("app/package.json");
    assert_eq!(pkg["name"], "app");
    assert_eq!(pkg["description"], "A new site");
    assert_eq!(pkg["scripts"]["dev"], "next dev -p 3000");
    assert_eq!(pkg["dependencies"]["next"], "15.0.0");
    assert_eq!(e.read("app/.env.example"), "DATABASE=postgres\nPORT=3000\n");
    assert!(e.p().join("app/docker-compose.yml").is_file());
    assert!(!e.p().join("app/src/blog").exists());
    assert!(e.p().join("app/src/index.js").is_file());
    assert!(!e.p().join("app/jig-template.toml").exists());
    // Install first, then the step; no features means `{{features}}` adds no argument.
    assert_eq!(e.read("app/pnpm.log"), "install\nrun setup --db=postgres\n");
    assert_eq!(
        git(&e.p().join("app"), &["log", "--format=%s"]),
        "chore: initial commit from ./tpl"
    );
}

#[test]
fn start_is_an_alias_and_set_answers_questions() {
    let e = env();
    e.jig()
        .args([
            "start",
            "./tpl",
            "app",
            "--set",
            "next=1",
            "--set",
            "database=sqlite",
            "--set",
            "features=blog,auth",
            "--set",
            "port=8080",
            "--set",
            r#"description=Say "hi" \ there"#,
        ])
        .assert()
        .success();
    let pkg = e.json("app/package.json");
    assert_eq!(pkg["description"], r#"Say "hi" \ there"#);
    // `docker` is only asked for postgres, so its file is left out.
    assert!(!e.p().join("app/docker-compose.yml").exists());
    assert!(e.p().join("app/src/blog/index.md").is_file());
    // A list standing alone as an argument is one argument per item, in option order.
    assert!(
        e.read("app/pnpm.log")
            .ends_with("run setup --db=sqlite auth blog\n")
    );
}

#[test]
fn bad_answers_are_refused_before_anything_is_written() {
    let e = env();
    for (set, needle) in [
        ("database=oracle", "not one of"),
        ("docker=maybe", "yes or no"),
        ("features=auth,nope", "`nope`"),
        ("port=abc", "a port number"),
        ("description=two\nlines", "control characters"),
        ("nope=1", "has no `nope`"),
        ("bare", "key=value"),
    ] {
        e.jig()
            .args(["create", "./tpl", "app", "--set", "next=1", "--set", set])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(needle));
        assert!(!e.p().join("app").exists(), "{set}");
    }
    // A version given with --set is held to the same rule.
    e.jig()
        .args(["create", "./tpl", "app", "--set", "next=1\n2"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("control characters"));
}

#[test]
fn missing_required_answers_are_listed_without_prompting() {
    let e = env();
    let m = e.p().join("tpl/jig-template.toml");
    let text = fs::read_to_string(&m)
        .unwrap()
        .replace("default = \"A new site\"\n", "")
        .replace("default = \"postgres\"\n", "");
    fs::write(&m, text).unwrap();
    let out = e
        .jig()
        .args(["--json", "create", "./tpl", "app", "--set", "next=1"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    assert_eq!(err_code(&out), "missing_answers");
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("description, database")
    );
    assert!(
        v["error"]["hint"]
            .as_str()
            .unwrap()
            .contains("--set description=")
    );
    // --yes never prompts either.
    e.jig()
        .args(["--yes", "create", "./tpl", "app", "--set", "next=1"])
        .assert()
        .stderr(predicate::str::contains("needs answers for"));
    assert!(!e.p().join("app").exists());
}

#[test]
fn bad_manifests_fail_before_anything_is_written() {
    let e = env();
    let m = e.p().join("tpl/jig-template.toml");
    for (body, needle) in [
        ("version = 1\nsurprise = true\n", "unknown key `surprise`"),
        ("version = 9\n", "manifest version 9"),
        (
            "version = 1\n[[files]]\npath = \"../x\"\nwhen = { a = true }\n",
            "relative",
        ),
        ("version = 1\n[[steps]]\nrun = [\"{{x}}\"]\n", "program"),
    ] {
        fs::write(&m, body).unwrap();
        let out = e
            .jig()
            .args(["--json", "create", "./tpl", "app"])
            .assert()
            .code(1)
            .get_output()
            .stdout
            .clone();
        assert_eq!(err_code(&out), "bad_template", "{body}");
        let msg = String::from_utf8_lossy(&out).to_string();
        assert!(msg.contains(needle), "{body}: {msg}");
        assert!(!e.p().join("app").exists());
    }
}

#[test]
fn a_step_using_a_skipped_answer_fails_before_writing() {
    let e = env();
    let m = e.p().join("tpl/jig-template.toml");
    let text = fs::read_to_string(&m).unwrap() + "\n[[steps]]\nrun = [\"echo\", \"{{docker}}\"]\n";
    fs::write(&m, text).unwrap();
    e.jig()
        .args([
            "create",
            "./tpl",
            "app",
            "--set",
            "next=1",
            "--set",
            "database=sqlite",
        ])
        .assert()
        .failure()
        .stderr(predicate::str::contains("docker"));
    assert!(!e.p().join("app").exists());
}

#[test]
fn quotes_cannot_break_out_of_json_or_toml_strings() {
    let e = env();
    fs::write(e.p().join("tpl/c.toml"), "title = \"{{description}}\"\n").unwrap();
    let m = e.p().join("tpl/jig-template.toml");
    let text = fs::read_to_string(&m)
        .unwrap()
        .replace("\".env.example\"]", "\".env.example\", \"c.toml\"]");
    fs::write(&m, text).unwrap();
    let evil = r#"x", "evil": "1"#;
    e.jig()
        .args([
            "create",
            "./tpl",
            "app",
            "--no-post",
            "--set",
            "next=1",
            "--set",
        ])
        .arg(format!("description={evil}"))
        .assert()
        .success();
    let pkg = e.json("app/package.json");
    assert_eq!(pkg["description"], evil);
    assert!(pkg.get("evil").is_none());
    let c: toml::Table = toml::from_str(&e.read("app/c.toml")).unwrap();
    assert_eq!(c["title"].as_str(), Some(evil));
    assert_eq!(c.len(), 1);
}

#[test]
fn dry_run_shows_the_plan_and_writes_nothing() {
    let e = env();
    let out = e
        .jig()
        .args([
            "--json",
            "create",
            "./tpl",
            "app",
            "--dry-run",
            "--set",
            "next=2",
            "--set",
            "features=blog",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let doc: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(doc["dry_run"], true);
    assert_eq!(doc["answers"]["features"], serde_json::json!(["blog"]));
    let files: Vec<&str> = doc["files"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f.as_str().unwrap())
        .collect();
    assert!(files.contains(&"src/blog/index.md") && files.contains(&"docker-compose.yml"));
    assert!(!files.contains(&"jig-template.toml"));
    assert_eq!(
        doc["commands"],
        serde_json::json!(["pnpm install", "pnpm run setup '--db=postgres' blog"])
    );
    assert!(!e.p().join("app").exists());
    // Human output lists the same.
    e.jig()
        .args(["create", "./tpl", "app", "--dry-run", "--set", "next=2"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("would create app")
                .and(predicate::str::contains("pnpm install")),
        );
    assert!(!e.p().join("app").exists());
}

/// A one-shot HTTP server answering every request with `status` and `body`; returns its URL.
fn registry(
    status: &'static str,
    body: &'static str,
) -> (String, std::sync::mpsc::Receiver<String>) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for s in l.incoming() {
            let mut s = s.unwrap();
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let _ = tx.send(req.lines().next().unwrap_or_default().to_string());
            let _ = write!(
                s,
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
    });
    (url, rx)
}

#[test]
fn versions_resolve_from_the_registry_or_fail_with_a_hint() {
    let e = env();
    let (url, rx) = registry(
        "200 OK",
        r#"{"latest": "15.1.2", "canary": "16.0.0-canary.1"}"#,
    );
    e.jig()
        .env("npm_config_registry", format!("{url}/"))
        .args(["create", "./tpl", "app", "--no-post"])
        .assert()
        .success();
    assert_eq!(e.json("app/package.json")["dependencies"]["next"], "15.1.2");
    assert!(rx.recv().unwrap().contains("GET /-/package/next/dist-tags"));

    let (url, _rx) = registry("404 Not Found", "{}");
    let out = e
        .jig()
        .env("npm_config_registry", url)
        .args(["--json", "create", "./tpl", "app2", "--no-post"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    assert_eq!(err_code(&out), "version_lookup");
    assert!(String::from_utf8_lossy(&out).contains("--set next=<version>"));
    assert!(!e.p().join("app2").exists());
}

#[test]
fn a_failed_step_keeps_the_files_and_skips_the_commit() {
    let e = env();
    fs::write(
        e.bin.join("pnpm"),
        "#!/bin/sh\n[ \"$1\" = install ] || exit 3\n",
    )
    .unwrap();
    let out = e
        .jig()
        .args(["--json", "create", "./tpl", "app", "--set", "next=1"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    assert_eq!(err_code(&out), "step_failed");
    assert!(e.p().join("app/package.json").is_file());
    assert!(!e.p().join("app/.git").exists());
}

#[test]
fn remote_templates_need_approval_and_ask_again_when_it_changes() {
    let e = env();
    let url = e.remote();
    // No terminal, not approved: refused before anything is written.
    let out = e
        .jig()
        .args(["--json", "create", &url, "a", "--set", "next=1"])
        .assert()
        .code(1)
        .get_output()
        .stdout
        .clone();
    assert_eq!(err_code(&out), "untrusted");
    assert!(!e.p().join("a").exists());
    assert!(!String::from_utf8_lossy(&out).contains("user:"));

    // --yes approves and shows what it runs.
    e.jig()
        .args(["--yes", "create", &url, "a", "--set", "next=1"])
        .assert()
        .success()
        .stderr(predicate::str::contains("pnpm run setup '--db=postgres'"));
    assert_eq!(e.read("a/pnpm.log"), "install\nrun setup --db=postgres\n");

    // Approved: the same commit and commands run without asking, whatever the answers.
    e.jig()
        .args([
            "create",
            &url,
            "b",
            "--set",
            "next=1",
            "--set",
            "database=sqlite",
        ])
        .assert()
        .success();
    assert!(e.p().join("b/pnpm.log").is_file());

    // A new commit is asked about again.
    e.push_change("README.md", "# changed\n");
    e.jig()
        .args(["create", &url, "c", "--set", "next=1"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("haven't approved"));
    assert!(!e.p().join("c").exists());

    // --no-post runs nothing, so needs nothing approved.
    e.jig()
        .args(["create", &url, "d", "--set", "next=1", "--no-post"])
        .assert()
        .success();
    assert!(!e.p().join("d/pnpm.log").exists());
}

#[test]
fn credentials_in_a_source_url_are_never_printed() {
    let e = env();
    let url = e.remote().replace("file://", "file://user:s3cret@");
    let out = e
        .jig()
        .args(["create", &url, "a", "--set", "next=1"])
        .output()
        .unwrap();
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!all.contains("s3cret"), "{all}");
}

#[test]
fn file_rules_never_write_through_destination_symlinks() {
    let e = env();
    let victim = e.p().join("victim");
    fs::create_dir(&victim).unwrap();
    let app = e.p().join("app");
    fs::create_dir_all(&app).unwrap();
    std::os::unix::fs::symlink("../victim", app.join("src")).unwrap();
    e.jig()
        .args([
            "create",
            "./tpl",
            "app",
            "--force",
            "--no-post",
            "--set",
            "next=1",
            "--set",
            "features=blog",
        ])
        .assert()
        .success();
    assert_eq!(fs::read_dir(&victim).unwrap().count(), 0);
}

#[test]
fn set_needs_a_template_with_questions() {
    let e = env();
    e.jig()
        .args(["create", "rust", "x", "--set", "a=b"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--set needs a template"));
}

#[test]
fn template_file_names_are_escaped_when_shown() {
    let e = env();
    fs::write(e.p().join("tpl/evil\x1b[2Kname"), "x").unwrap();
    let out = e
        .jig()
        .args(["create", "./tpl", "app", "--dry-run", "--set", "next=2"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let all = [out.stdout, out.stderr].concat();
    let text = String::from_utf8_lossy(&all);
    assert!(!text.contains('\x1b'), "{text:?}");
    assert!(text.contains("\\u{1b}"), "{text:?}");
}
