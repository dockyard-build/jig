#![cfg(unix)]

use std::process::Output;

use assert_cmd::Command;
use serde_json::Value;

/// Secret values used across the tests; none may ever reach stdout or stderr.
const SECRETS: [&str; 4] = [
    "s3cr3t-alpha",
    "s3cr3t-bravo",
    "s3cr3t-charlie",
    "old-delta-val",
];

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let e = Env {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir(e.proj()).unwrap();
        std::fs::create_dir(e.dir.path().join("bin")).unwrap();
        e
    }
    fn proj(&self) -> std::path::PathBuf {
        self.dir.path().join("proj")
    }
    fn write(&self, name: &str, body: &str) {
        std::fs::write(self.proj().join(name), body).unwrap();
    }
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.proj().join(name)).unwrap()
    }
    fn global(&self, toml: &str) {
        std::fs::write(self.dir.path().join("config.toml"), toml).unwrap();
    }
    fn script(&self, name: &str, body: &str) {
        let p = self.dir.path().join("bin").join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
        std::fs::set_permissions(&p, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    }
    fn jig(&self, args: &[&str]) -> Output {
        let path = std::env::var_os("PATH").unwrap();
        let dirs = std::iter::once(self.dir.path().join("bin")).chain(std::env::split_paths(&path));
        let o = Command::cargo_bin("jig")
            .unwrap()
            .current_dir(self.proj())
            .env("PATH", std::env::join_paths(dirs).unwrap())
            .env("JIG_DATA_DIR", self.dir.path().join("data"))
            .env("JIG_STATE_DIR", self.dir.path().join("state"))
            .env("JIG_CONFIG", self.dir.path().join("config.toml"))
            .args(args)
            .output()
            .unwrap();
        // The invariant under test everywhere: no value is ever printed.
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&o.stdout),
            String::from_utf8_lossy(&o.stderr)
        );
        for s in SECRETS {
            assert!(!all.contains(s), "`{s}` leaked by {args:?}:\n{all}");
        }
        o
    }
}

fn json(o: &Output) -> Value {
    serde_json::from_slice(&o.stdout).unwrap()
}

fn err(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn source(e: &Env, extra: &str) {
    e.write(".env.example", "A=\nB=\nC=\n");
    e.write(
        "source.env",
        "A=s3cr3t-alpha\nB='s3cr3t-bravo'\nC=s3cr3t-charlie\nZ=s3cr3t-zulu\n",
    );
    e.global(&format!(
        "secrets.provider = \"dotenv-file\"\n[secrets.dotenv-file]\npath = \"{}\"\n{extra}",
        e.proj().join("source.env").display()
    ));
}

#[test]
fn diff_and_check() {
    let e = Env::new();
    e.write(".env.example", "A=1\nB=2\nexport C=3\n# D=4\nE=\n");
    e.write(".env", "A=s3cr3t-alpha\nB=\nX=1\n");
    e.write(".env.local", "C=s3cr3t-bravo\nB=\n");
    let o = e.jig(&["--json", "env", "diff"]);
    assert!(o.status.success());
    let v = json(&o);
    assert_eq!(v["missing"], serde_json::json!(["E"]));
    assert_eq!(v["empty"], serde_json::json!(["B"]));
    assert_eq!(v["extra"], serde_json::json!(["X"]));
    let text = String::from_utf8_lossy(&e.jig(&["env", "diff"]).stdout).into_owned();
    assert!(
        text.contains("missing")
            && text.contains(" E\n")
            && text.contains("empty")
            && text.contains(" B\n"),
        "{text}"
    );

    let o = e.jig(&["env", "check"]);
    assert_eq!(o.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&o.stdout).contains("missing"));

    e.write(
        ".env",
        "A=s3cr3t-alpha\nB=s3cr3t-bravo\nC=1\nE=s3cr3t-charlie\nX=1\n",
    );
    e.write(".env.local", "");
    assert!(e.jig(&["env", "check"]).status.success());
    // diff never fails
    e.write(".env", "");
    assert!(e.jig(&["env", "diff"]).status.success());
}

#[test]
fn invalid_lines_warn_by_number_only() {
    let e = Env::new();
    e.write(".env.example", "A=\n");
    e.write(".env", "A=1\nnot valid s3cr3t-alpha\n9X=s3cr3t-bravo\n");
    let o = e.jig(&["env", "diff"]);
    let s = err(&o);
    assert!(s.contains("line 2") && s.contains("line 3"), "{s}");
}

#[test]
fn no_example_is_usage_error() {
    let e = Env::new();
    let o = e.jig(&["env", "diff"]);
    assert_eq!(o.status.code(), Some(2));
}

#[test]
fn pull_dotenv_file_writes_only_example_keys_privately() {
    let e = Env::new();
    source(&e, "");
    e.write(".env", "# mine\nB=old-delta-val\nKEEP=1\n");
    let o = e.jig(&["--json", "env", "pull"]);
    assert!(o.status.success(), "{}", err(&o));
    let v = json(&o);
    assert_eq!(v["added"], serde_json::json!(["A", "C"]));
    assert_eq!(v["changed"], serde_json::json!(["B"]));
    assert_eq!(v["written"], true);
    let env = e.read(".env");
    assert!(env.contains("# mine") && env.contains("KEEP=1"), "{env}");
    assert!(env.contains("B=old-delta-val"), "kept without --overwrite");
    assert!(env.contains("A='s3cr3t-alpha'") && env.contains("C='s3cr3t-charlie'"));
    assert!(!env.contains("zulu"), "only example keys are written");
    let mode = std::fs::metadata(e.proj().join(".env")).unwrap();
    assert_eq!(
        std::os::unix::fs::PermissionsExt::mode(&mode.permissions()) & 0o777,
        0o600
    );
    // nothing temporary is left behind
    let leftovers: Vec<_> = std::fs::read_dir(e.proj())
        .unwrap()
        .filter_map(|f| f.ok()?.file_name().into_string().ok())
        .filter(|n| n.contains("tmp"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    let o = e.jig(&["--json", "env", "pull", "--overwrite"]);
    assert!(o.status.success());
    assert!(e.read(".env").contains("B='s3cr3t-bravo'"));
    assert!(e.read(".env").contains("# mine"));
    // second run: all unchanged, nothing written
    let v = json(&e.jig(&["--json", "env", "pull"]));
    assert_eq!(v["written"], false);
    assert_eq!(v["unchanged"], serde_json::json!(["A", "B", "C"]));
}

#[test]
fn pull_dry_run_writes_nothing() {
    let e = Env::new();
    source(&e, "");
    let o = e.jig(&["env", "pull", "--dry-run"]);
    assert!(o.status.success(), "{}", err(&o));
    assert!(!e.proj().join(".env").exists());
    assert!(String::from_utf8_lossy(&o.stdout).contains("A, B, C"));
    // a leftover .env is untouched too
    e.write(".env", "A=old-delta-val\n");
    e.jig(&["env", "pull", "--dry-run", "--overwrite"]);
    assert_eq!(e.read(".env"), "A=old-delta-val\n");
}

#[test]
fn pull_refuses_symlinked_env() {
    let e = Env::new();
    source(&e, "");
    let target = e.dir.path().join("elsewhere");
    std::fs::write(&target, "keep\n").unwrap();
    std::os::unix::fs::symlink(&target, e.proj().join(".env")).unwrap();
    for args in [&["env", "pull"][..], &["env", "pull", "--dry-run"][..]] {
        let o = e.jig(args);
        assert_eq!(o.status.code(), Some(1));
        assert!(err(&o).contains("symlink"), "{}", err(&o));
    }
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep\n");
}

#[test]
fn dotenv_path_is_global_only() {
    let e = Env::new();
    e.write(".env.example", "A=\n");
    e.write(
        "jig.toml",
        "[secrets]\nprovider = \"dotenv-file\"\n[secrets.dotenv-file]\npath = \"source.env\"\n",
    );
    e.write("source.env", "A=s3cr3t-alpha\n");
    let o = e.jig(&["--json", "env", "pull"]);
    assert_eq!(o.status.code(), Some(1));
    let v = json(&o);
    assert_eq!(v["error"]["code"], "config_missing");
    assert!(!e.proj().join(".env").exists());
}

#[test]
fn pull_from_exec_provider_over_the_protocol() {
    let e = Env::new();
    e.write(".env.example", "A=\nB=\n");
    e.write("jig.toml", "[secrets]\nprovider = \"fake\"\n");
    e.global("");
    // Choosing the provider isn't a command; an executable provider needs no trust.
    e.script(
        "jig-provider-secrets-fake",
        r#"if [ "$1" = "--jig-describe" ]; then echo '{"kind":"secrets","name":"fake","ops":["pull"],"protocol":1}'; exit 0; fi
req=$(cat)
echo "got request" >&2
case "$req" in *'"env":"prod"'*) v=s3cr3t-bravo;; *) v=s3cr3t-alpha;; esac
printf '{"ok":true,"result":{"values":{"A":"%s","NOT_ASKED":"s3cr3t-charlie"}}}\n' "$v"
"#,
    );
    let o = e.jig(&["--json", "env", "pull", "--env", "prod"]);
    assert!(o.status.success(), "{}", err(&o));
    let v = json(&o);
    assert_eq!(v["added"], serde_json::json!(["A"]));
    assert_eq!(v["missing"], serde_json::json!(["B"]));
    let env = e.read(".env");
    assert!(
        env.contains("A='s3cr3t-bravo'") && !env.contains("NOT_ASKED"),
        "{env}"
    );
    // stderr passthrough is the provider's own; values never appear on stdout
    assert!(err(&o).contains("got request"));
}

#[test]
fn provider_garbage_and_errors_never_echo_values() {
    let e = Env::new();
    e.write(".env.example", "A=\n");
    e.global("");
    e.script(
        "jig-provider-secrets-bad",
        r#"if [ "$1" = "--jig-describe" ]; then echo '{"kind":"secrets","name":"bad","ops":["pull"],"protocol":1}'; exit 0; fi
cat >/dev/null
echo 'A=s3cr3t-alpha'
"#,
    );
    let o = e.jig(&["env", "pull", "--provider", "bad"]);
    assert_eq!(o.status.code(), Some(1));
    let o = e.jig(&["--json", "env", "pull", "--provider", "bad"]);
    assert_eq!(o.status.code(), Some(1));
    // non-string values are ignored, not printed
    e.script(
        "jig-provider-secrets-num",
        r#"if [ "$1" = "--jig-describe" ]; then echo '{"kind":"secrets","name":"num","ops":["pull"],"protocol":1}'; exit 0; fi
cat >/dev/null
echo '{"ok":true,"result":{"values":{"A":["s3cr3t-bravo"]}}}'
"#,
    );
    let v = json(&e.jig(&["--json", "env", "pull", "--provider", "num"]));
    assert_eq!(v["missing"], serde_json::json!(["A"]));
    assert!(!e.proj().join(".env").exists());
}

#[test]
fn no_provider_configured_errors_without_a_tty() {
    let e = Env::new();
    e.write(".env.example", "A=\n");
    e.global("");
    let o = e.jig(&["--json", "env", "pull"]);
    assert_eq!(o.status.code(), Some(1));
    assert_eq!(json(&o)["error"]["code"], "config_missing");
}

#[test]
fn template_secrets_provider_is_rejected() {
    let e = Env::new();
    e.write(".env.example", "A=\n");
    e.global("[providers.secrets.tpl]\npull = [\"echo\", \"s3cr3t-alpha\"]\n");
    let o = e.jig(&["--json", "env", "pull", "--provider", "tpl"]);
    assert_eq!(o.status.code(), Some(2));
    let v = json(&o);
    assert_eq!(v["error"]["code"], "usage");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .contains("exec protocol")
    );
    assert!(!e.proj().join(".env").exists());
}

#[test]
fn crlf_input_and_loose_mode_env() {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new();
    e.write(".env.example", "A=\r\nB=\r\n");
    e.write("source.env", "A=s3cr3t-alpha\r\nB=\"s3cr3t-bravo\"\r\n");
    e.global(&format!(
        "secrets.provider = \"dotenv-file\"\n[secrets.dotenv-file]\npath = \"{}\"\n",
        e.proj().join("source.env").display()
    ));
    e.write(".env", "KEEP=1\r\n");
    let p = e.proj().join(".env");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    let v = json(&e.jig(&["--json", "env", "pull"]));
    assert_eq!(v["added"], serde_json::json!(["A", "B"]));
    let env = e.read(".env");
    assert!(
        env.contains("A='s3cr3t-alpha'\n") && env.contains("B='s3cr3t-bravo'\n"),
        "{env:?}"
    );
    assert!(!env.contains('\r') || env.contains("KEEP=1"));
    assert_eq!(
        std::fs::metadata(&p).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let tmp: Vec<_> = std::fs::read_dir(e.proj())
        .unwrap()
        .filter_map(|f| f.ok()?.file_name().into_string().ok())
        .filter(|n| n.contains("jig-tmp"))
        .collect();
    assert!(tmp.is_empty(), "{tmp:?}");
}
