#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use assert_cmd::Command;
use serde_json::Value;

/// A project dir plus a PATH of fake tools that log `name args` and `PORT` to `log`.
/// A fake exits 1 when its args contain `boom`, or are `run lint` and `failrun` exists.
struct Fx {
    tmp: tempfile::TempDir,
}

impl Fx {
    fn new(tools: &[&str], files: &[(&str, &str)]) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let t: &Path = tmp.path();
        fs::create_dir(t.join("bin")).unwrap();
        fs::create_dir(t.join("proj")).unwrap();
        for name in tools {
            let p = t.join("bin").join(name);
            fs::write(
                &p,
                format!(
                    "#!/bin/sh\necho \"${{0##*/}} $*\" >> {l}\necho \"PORT=$PORT P0=$JIG_PORT_0 pwd=$(pwd)\" >> {l}.env\ncase \"$*\" in *boom*) exit 1;; \"run lint\") if [ -f failrun ]; then exit 1; fi;; esac\n",
                    l = t.join("log").display()
                ),
            )
            .unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        }
        for (n, c) in files {
            fs::write(t.join("proj").join(n), c).unwrap();
        }
        Fx { tmp }
    }

    fn jig(&self, args: &[&str]) -> std::process::Output {
        let t = self.tmp.path();
        Command::cargo_bin("jig")
            .unwrap()
            .current_dir(t.join("proj"))
            .env("PATH", format!("{}:/usr/bin:/bin", t.join("bin").display()))
            .env("JIG_CONFIG", t.join("none.toml"))
            .env("JIG_STATE_DIR", t.join("state"))
            .env("JIG_DATA_DIR", t.join("data"))
            .args(args)
            .output()
            .unwrap()
    }

    fn log(&self) -> Vec<String> {
        fs::read_to_string(self.tmp.path().join("log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    fn env_log(&self) -> String {
        fs::read_to_string(self.tmp.path().join("log.env")).unwrap_or_default()
    }
}

fn json(o: &std::process::Output) -> Value {
    serde_json::from_slice(&o.stdout)
        .unwrap_or_else(|_| panic!("stdout: {}", String::from_utf8_lossy(&o.stdout)))
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

const PKG: &str =
    r#"{"scripts":{"dev":"x","start":"y","typecheck":"a","lint":"b","test":"c","build":"d"}}"#;

#[test]
fn dry_run_prints_detected_argv_and_runs_nothing() {
    let fx = Fx::new(&["pnpm"], &[("package.json", PKG), ("pnpm-lock.yaml", "")]);
    let o = fx.jig(&["--json", "check", "--dry-run"]);
    assert!(o.status.success());
    let v = json(&o);
    let argv: Vec<Vec<&str>> = v["steps"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            s["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap())
                .collect()
        })
        .collect();
    assert_eq!(
        argv,
        [
            ["pnpm", "run", "typecheck"],
            ["pnpm", "run", "lint"],
            ["pnpm", "run", "test"]
        ]
    );
    let o = fx.jig(&["run", "--dry-run"]);
    assert_eq!(text(&o.stdout).trim(), "pnpm run dev");
    assert!(fx.log().is_empty());
}

#[test]
fn run_passes_port_env_extra_args_and_prints_the_url() {
    let fx = Fx::new(&["pnpm"], &[("package.json", PKG), ("pnpm-lock.yaml", "")]);
    let o = fx.jig(&["run", "--", "--foo"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(fx.log(), ["pnpm run dev --foo"]);
    let env = fx.env_log();
    let port: u32 = env
        .strip_prefix("PORT=")
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert!(env.contains(&format!("P0={port}")), "{env}");
    assert!(
        text(&o.stderr).contains(&format!("http://localhost:{port}")),
        "{}",
        text(&o.stderr)
    );
}

#[test]
fn npm_needs_a_separator_before_extra_args() {
    let fx = Fx::new(&["npm"], &[("package.json", PKG)]);
    fx.jig(&["test", "--", "-t", "x"]);
    assert_eq!(fx.log(), ["npm run test -- -t x"]);
}

#[test]
fn run_falls_back_to_start_script() {
    let fx = Fx::new(
        &["yarn"],
        &[
            ("package.json", r#"{"scripts":{"start":"y"}}"#),
            ("yarn.lock", ""),
        ],
    );
    fx.jig(&["run"]);
    assert_eq!(fx.log(), ["yarn run start"]);
}

#[test]
fn cargo_detection() {
    let fx = Fx::new(&["cargo"], &[("Cargo.toml", "")]);
    fx.jig(&["build"]);
    fx.jig(&["test", "--", "filter"]);
    fx.jig(&["run", "--", "--x"]);
    let o = fx.jig(&["check"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    assert_eq!(
        fx.log(),
        [
            "cargo build --release",
            "cargo test filter",
            "cargo run -- --x",
            "cargo clippy --all-targets -- -D warnings",
            "cargo test"
        ]
    );
}

#[test]
fn go_detection() {
    let fx = Fx::new(&["go"], &[("go.mod", "module x\n")]);
    fx.jig(&["check"]);
    fx.jig(&["run"]);
    fx.jig(&["build"]);
    assert_eq!(
        fx.log(),
        [
            "go vet ./...",
            "go test ./...",
            "go run .",
            "go build ./..."
        ]
    );
}

#[test]
fn makefile_fallback_matches_target_lines_only() {
    let mk = ".PHONY: build test\nbuild:\n\techo\ntest := 1\n# test:\nlint: deps\n\techo\n";
    let fx = Fx::new(&["make"], &[("Makefile", mk)]);
    assert!(fx.jig(&["build"]).status.success());
    assert!(fx.jig(&["check"]).status.success());
    // `test := 1` is a variable, not a target.
    let o = fx.jig(&["--json", "test"]);
    assert!(!o.status.success());
    assert_eq!(fx.log(), ["make build", "make lint"]);
}

#[test]
fn nothing_found_says_what_to_add() {
    let fx = Fx::new(&[], &[]);
    let o = fx.jig(&["--json", "build"]);
    assert_eq!(o.status.code(), Some(1));
    let e = &json(&o)["error"];
    assert_eq!(e["code"], "no_command");
    assert_eq!(e["hint"], "add \"build = ...\" to jig.toml");
}

#[test]
fn project_commands_need_trust_and_substitute_the_port() {
    let fx = Fx::new(
        &["mytool"],
        &[(
            "jig.toml",
            "build = \"mytool serve {{port}} --port={{port}} 'a b'\"\n",
        )],
    );
    let o = fx.jig(&["--json", "build"]);
    assert_eq!(json(&o)["error"]["code"], "untrusted");
    assert!(fx.log().is_empty());

    assert!(fx.jig(&["--yes", "trust"]).status.success());
    let o = fx.jig(&["build"]);
    assert!(o.status.success(), "{}", text(&o.stderr));
    let port: u32 = fx
        .env_log()
        .strip_prefix("PORT=")
        .unwrap()
        .split(' ')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(fx.log(), [format!("mytool serve {port} --port={port} a b")]);
}

#[test]
fn unparsable_project_command_is_a_config_error_naming_the_key() {
    let fx = Fx::new(&["mytool"], &[("jig.toml", "build = \"mytool 'oops\"\n")]);
    assert!(fx.jig(&["--yes", "trust"]).status.success());
    let o = fx.jig(&["--json", "build"]);
    let e = &json(&o)["error"];
    assert_eq!(e["code"], "invalid_config");
    assert!(e["message"].as_str().unwrap().contains("build"));
    assert!(fx.log().is_empty());
}

#[test]
fn check_continues_after_a_failure_and_exits_one() {
    let fx = Fx::new(
        &["pnpm"],
        &[
            (
                "package.json",
                r#"{"scripts":{"typecheck":"a","lint":"b","test":"c"}}"#,
            ),
            ("pnpm-lock.yaml", ""),
            ("failrun", ""),
        ],
    );
    let o = fx.jig(&["--json", "check"]);
    assert_eq!(o.status.code(), Some(1));
    let v = json(&o);
    assert_eq!(v["ok"], false);
    let steps = v["steps"].as_array().unwrap();
    let got: Vec<(&str, bool)> = steps
        .iter()
        .map(|s| (s["name"].as_str().unwrap(), s["ok"].as_bool().unwrap()))
        .collect();
    assert_eq!(got, [("typecheck", true), ("lint", false), ("test", true)]);
    assert_eq!(steps[1]["exit_code"], 1);
    assert!(steps[0]["duration_ms"].is_u64());
    assert_eq!(fx.log().len(), 3);

    let o = fx.jig(&["check"]);
    let out = text(&o.stdout);
    assert!(out.contains("✗ lint") && out.contains("1 failed"), "{out}");
}

#[test]
fn check_only_filters_and_rejects_unknown_names() {
    let fx = Fx::new(&["pnpm"], &[("package.json", PKG), ("pnpm-lock.yaml", "")]);
    assert!(fx.jig(&["check", "--only", "lint,test"]).status.success());
    assert_eq!(fx.log(), ["pnpm run lint", "pnpm run test"]);

    let o = fx.jig(&["--json", "check", "--only", "nope"]);
    assert_eq!(o.status.code(), Some(2));
    let e = &json(&o)["error"];
    assert_eq!(e["code"], "usage");
    let m = e["message"].as_str().unwrap();
    assert!(
        m.contains("typecheck") && m.contains("lint") && m.contains("test"),
        "{m}"
    );
    assert_eq!(fx.log().len(), 2);
}

#[test]
fn project_check_entries_are_labelled_and_indexed() {
    let fx = Fx::new(
        &["pnpm"],
        &[(
            "jig.toml",
            "check = [\"pnpm typecheck\", \"pnpm run lint\", \"pnpm test boom\"]\n",
        )],
    );
    assert!(fx.jig(&["--yes", "trust"]).status.success());
    assert!(fx.jig(&["check", "--only", "typecheck,2"]).status.success());
    assert_eq!(fx.log(), ["pnpm typecheck", "pnpm run lint"]);
    let o = fx.jig(&["check", "--only", "test"]);
    assert_eq!(o.status.code(), Some(1));
}

#[test]
fn build_stops_at_the_first_failing_step_with_its_exit_code() {
    let fx = Fx::new(
        &["mytool"],
        &[("jig.toml", "build = [\"mytool boom\", \"mytool two\"]\n")],
    );
    assert!(fx.jig(&["--yes", "trust"]).status.success());
    let o = fx.jig(&["build"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(fx.log(), ["mytool boom"]);
}

#[test]
fn announces_each_command_on_stderr_and_json_stdout_stays_one_document() {
    let fx = Fx::new(&["pnpm"], &[("package.json", PKG), ("pnpm-lock.yaml", "")]);
    let o = fx.jig(&["--json", "check"]);
    let err = text(&o.stderr);
    assert!(
        err.contains("$ pnpm run typecheck\n") && err.contains("$ pnpm run test\n"),
        "{err}"
    );
    assert_eq!(json(&o)["ok"], true);
    let o = fx.jig(&["run"]);
    assert!(
        text(&o.stderr).contains("$ pnpm run dev\n"),
        "{}",
        text(&o.stderr)
    );
}

#[test]
fn dry_run_honours_only() {
    let fx = Fx::new(&["pnpm"], &[("package.json", PKG), ("pnpm-lock.yaml", "")]);
    let o = fx.jig(&["check", "--dry-run", "--only", "lint"]);
    assert_eq!(text(&o.stdout).trim(), "pnpm run lint");
    assert_eq!(
        fx.jig(&["check", "--dry-run", "--only", "x"]).status.code(),
        Some(2)
    );
}

#[test]
fn empty_array_is_a_config_error() {
    let fx = Fx::new(&[], &[("jig.toml", "check = []\n")]);
    assert!(fx.jig(&["--yes", "trust"]).status.success());
    let e = json(&fx.jig(&["--json", "check"]))["error"].clone();
    assert_eq!(e["code"], "invalid_config");
    assert!(e["message"].as_str().unwrap().contains("check"));
}

#[test]
fn no_port_block_unless_the_command_uses_one() {
    let fx = Fx::new(&["cargo"], &[("Cargo.toml", "")]);
    assert!(fx.jig(&["build"]).status.success());
    assert!(fx.jig(&["check"]).status.success());
    assert!(!fx.env_log().contains("PORT=4"), "{}", fx.env_log());
    assert!(
        fx.env_log().lines().all(|l| l.starts_with("PORT= ")),
        "{}",
        fx.env_log()
    );
}

#[test]
fn duplicate_labels_are_suffixed() {
    let fx = Fx::new(
        &["pnpm"],
        &[("jig.toml", "check = [\"pnpm lint a\", \"pnpm lint b\"]\n")],
    );
    assert!(fx.jig(&["--yes", "trust"]).status.success());
    assert!(fx.jig(&["check", "--only", "lint-2"]).status.success());
    assert_eq!(fx.log(), ["pnpm lint b"]);
}

#[test]
fn gnumakefile_wins_over_makefile() {
    let fx = Fx::new(
        &["make"],
        &[("GNUmakefile", "build:\n"), ("Makefile", "test:\n")],
    );
    assert!(fx.jig(&["build"]).status.success());
    assert!(!fx.jig(&["test"]).status.success());
}

#[test]
fn port_allocation_failure_is_an_error_when_the_command_needs_a_port() {
    let fx = Fx::new(
        &["mytool"],
        &[("jig.toml", "build = \"mytool {{port}}\"\n")],
    );
    assert!(fx.jig(&["--yes", "trust"]).status.success());
    fs::write(fx.tmp.path().join("state/ports.json"), "not json").unwrap();
    let o = fx.jig(&["build"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(fx.log().is_empty());
}
