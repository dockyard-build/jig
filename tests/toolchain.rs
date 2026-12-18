#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;

/// A sandbox: a PATH of fake tools that log their argv to `log`, and a project dir.
struct Box_ {
    dir: tempfile::TempDir,
}

impl Box_ {
    /// `tools` are `(name, stdout)`; each fake appends `name args` to the log and prints stdout.
    fn new(tools: &[(&str, &str)], files: &[(&str, &str)]) -> Box_ {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("bin")).unwrap();
        std::fs::create_dir(dir.path().join("proj")).unwrap();
        let log = dir.path().join("log");
        for (name, out) in tools {
            let body = if *name == "git" {
                "#!/bin/sh\n[ \"$1\" = rev-parse ] && exit 1\necho 'git version 2.43.0'\n"
                    .to_string()
            } else {
                format!(
                    "#!/bin/sh\necho \"${{0##*/}} $*\" >> {}\necho '{out}'\n",
                    log.display()
                )
            };
            let p = dir.path().join("bin").join(name);
            std::fs::write(&p, body).unwrap();
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (n, c) in files {
            std::fs::write(dir.path().join("proj").join(n), c).unwrap();
        }
        Box_ { dir }
    }

    fn jig(&self, args: &[&str]) -> assert_cmd::assert::Assert {
        let d: &Path = self.dir.path();
        Command::cargo_bin("jig")
            .unwrap()
            .current_dir(d.join("proj"))
            .env("PATH", d.join("bin"))
            .env("JIG_CONFIG", d.join("none.toml"))
            .env("JIG_STATE_DIR", d.join("state"))
            .env("JIG_DATA_DIR", d.join("data"))
            .args(args)
            .assert()
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("log")).unwrap_or_default()
    }
}

fn stdout(a: assert_cmd::assert::Assert) -> Value {
    serde_json::from_slice(&a.get_output().stdout).expect("one JSON document")
}

fn provider_for(tools: &[&str], tool: &str) -> Option<String> {
    let b = Box_::new(&tools.iter().map(|t| (*t, "")).collect::<Vec<_>>(), &[]);
    let a = b.jig(&["--json", "install", tool, "--dry-run"]);
    let a = if a.get_output().status.success() {
        a
    } else {
        return None;
    };
    stdout(a)["provider"].as_str().map(String::from)
}

#[test]
fn pick_order() {
    assert_eq!(
        provider_for(&["mise", "brew"], "node").as_deref(),
        Some("mise")
    );
    assert_eq!(provider_for(&["brew"], "node").as_deref(), Some("brew"));
    assert_eq!(
        provider_for(&["brew", "rustup"], "rust").as_deref(),
        Some("rustup")
    );
    assert_eq!(
        provider_for(&["brew", "corepack"], "pnpm").as_deref(),
        Some("corepack")
    );
    assert_eq!(provider_for(&["rustup", "corepack"], "node"), None);
}

#[test]
fn no_provider_names_mise() {
    let b = Box_::new(&[], &[]);
    let a = b.jig(&["--json", "install", "node"]).failure();
    let text = String::from_utf8_lossy(&a.get_output().stdout).into_owned();
    assert!(
        text.contains("no_toolchain_provider") && text.contains("mise"),
        "{text}"
    );
}

#[test]
fn bad_versions_rejected_before_any_provider_runs() {
    let b = Box_::new(&[("mise", "")], &[]);
    for v in ["node@20; rm -rf /", "node@$(x)", "node@-rf"] {
        let a = b.jig(&["--json", "install", v]).failure();
        assert!(
            String::from_utf8_lossy(&a.get_output().stdout).contains("bad_version"),
            "{v}"
        );
    }
    assert_eq!(b.log(), "");
}

#[test]
fn unknown_tool_errors() {
    let b = Box_::new(&[("mise", "")], &[]);
    b.jig(&["install", "evil"]).failure();
    assert_eq!(b.log(), "");
}

#[test]
fn install_runs_install_then_use() {
    let b = Box_::new(&[("mise", "")], &[]);
    b.jig(&["install", "node@>=18"]).success();
    assert_eq!(b.log(), "mise install node@18\nmise use --global node@18\n");
}

#[test]
fn install_dry_run_runs_nothing() {
    let b = Box_::new(&[("mise", "")], &[]);
    let v = stdout(
        b.jig(&["--json", "install", "node@20", "--dry-run"])
            .success(),
    );
    assert_eq!(
        v["steps"][0]["argv"],
        serde_json::json!(["mise", "install", "node@20"])
    );
    assert_eq!(b.log(), "");
}

#[test]
fn brew_installs_latest() {
    let b = Box_::new(&[("brew", "")], &[]);
    b.jig(&["install", "node@20"]).success();
    assert_eq!(b.log(), "brew install node\n");
}

#[test]
fn corepack_enables_then_prepares() {
    let b = Box_::new(&[("corepack", "")], &[]);
    b.jig(&["install", "pnpm@9.1.0"]).success();
    assert_eq!(
        b.log(),
        "corepack enable\ncorepack prepare pnpm@9.1.0 --activate\n"
    );
}

fn node_18_project() -> Box_ {
    Box_::new(
        &[
            ("git", ""),
            ("node", "v18.0.0"),
            ("mise", ""),
            ("npm", "10.2.0"),
        ],
        &[("package.json", "{}"), (".nvmrc", "20\n")],
    )
}

#[test]
fn doctor_fix_dry_run_plans_and_runs_nothing() {
    let b = node_18_project();
    let v = stdout(b.jig(&["--json", "doctor", "--fix", "--dry-run"]).success());
    assert_eq!(v["plan"][0]["tool"], "node");
    assert_eq!(v["plan"][0]["provider"], "mise");
    assert_eq!(
        v["plan"][0]["argv"],
        serde_json::json!(["mise", "install", "node@20"])
    );
    assert!(!b.log().contains("mise"));
}

#[test]
fn doctor_fix_needs_yes_without_a_tty() {
    let b = node_18_project();
    let a = b.jig(&["--json", "doctor", "--fix"]).failure();
    assert!(String::from_utf8_lossy(&a.get_output().stdout).contains("confirmation_required"));
    assert!(!b.log().contains("mise"));
}

#[test]
fn doctor_fix_yes_installs_and_rechecks() {
    let b = node_18_project();
    // The fake node still says 18 afterwards, so the final report fails.
    let a = b.jig(&["--json", "--yes", "doctor", "--fix"]);
    let v = stdout(a);
    assert_eq!(
        v["results"][0],
        serde_json::json!({"tool": "node", "ok": true})
    );
    assert_eq!(v["ok"], false);
    let log = b.log();
    assert!(
        log.contains("mise install node@20\nmise use --global node@20\n"),
        "{log}"
    );
}

#[test]
fn doctor_fix_lists_non_tool_failures_as_not_fixable() {
    let b = Box_::new(&[("git", "")], &[("jig.toml", "this is = = not toml")]);
    let v = stdout(b.jig(&["--json", "--yes", "doctor", "--fix"]).code(1));
    let names: Vec<&str> = v["not_fixable"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"config"), "{names:?}");
    assert_eq!(v["plan"], serde_json::json!([]));
}
