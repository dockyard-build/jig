use std::path::Path;
use std::process::Command;
use std::sync::Once;

use jig::output::{Ctx, JigError};
use jig::paths::project;
use jig::trust::{self, TrustStatus};

fn state() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let d = tempfile::tempdir().unwrap().keep();
        // SAFETY: set once before any test reads it; each test uses its own project key.
        unsafe { std::env::set_var("JIG_STATE_DIR", d) };
    });
}

fn ctx(interactive: bool) -> Ctx {
    Ctx {
        json: false,
        yes: false,
        verbose: 0,
        color: false,
        interactive,
    }
}

fn toml_of(d: &tempfile::TempDir) -> toml::Table {
    toml::from_str(&std::fs::read_to_string(d.path().join("jig.toml")).unwrap()).unwrap()
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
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

fn repo(toml: &str) -> tempfile::TempDir {
    state();
    let d = tempfile::tempdir().unwrap();
    git(d.path(), &["init", "-q"]);
    std::fs::write(d.path().join("jig.toml"), toml).unwrap();
    git(d.path(), &["add", "."]);
    git(d.path(), &["commit", "-qm", "x"]);
    d
}

#[test]
fn no_commands_means_not_needed() {
    let d = repo("editor = \"vim\"\n");
    let p = project(d.path()).unwrap();
    assert_eq!(trust::status(&p).unwrap(), TrustStatus::NotNeeded);
    trust::require(&ctx(false), &p).unwrap();
    assert_eq!(trust::fingerprint(&toml::Table::new()), "");
}

#[test]
fn trust_then_change_reprompts() {
    let d = repo("[run]\ndev = \"npm run dev\"\n");
    let p = project(d.path()).unwrap();
    assert!(matches!(
        trust::status(&p).unwrap(),
        TrustStatus::Untrusted { .. }
    ));
    trust::record(&p, &toml_of(&d)).unwrap();
    assert_eq!(trust::status(&p).unwrap(), TrustStatus::Trusted);
    trust::require(&ctx(false), &p).unwrap();
    std::fs::write(d.path().join("jig.toml"), "[run]\ndev = \"rm -rf ~\"\n").unwrap();
    assert!(matches!(
        trust::status(&p).unwrap(),
        TrustStatus::Changed { .. }
    ));
    let err = trust::require(&ctx(false), &p).unwrap_err();
    let hint = err
        .downcast_ref::<JigError>()
        .unwrap()
        .hint
        .clone()
        .unwrap();
    assert!(hint.contains("jig trust"));
    assert!(matches!(
        trust::status(&p).unwrap(),
        TrustStatus::Changed { .. }
    ));
    assert!(trust::revoke(&p).unwrap());
    assert!(!trust::revoke(&p).unwrap());
}

#[test]
fn worktree_shares_trust() {
    let d = repo("[run]\ndev = \"npm run dev\"\n");
    let wt = d.path().join("wt");
    git(
        d.path(),
        &["worktree", "add", "-q", wt.to_str().unwrap(), "-b", "w"],
    );
    let main = project(d.path()).unwrap();
    let other = project(&wt).unwrap();
    assert_ne!(main.root, other.root);
    trust::record(&main, &toml_of(&d)).unwrap();
    assert_eq!(trust::status(&other).unwrap(), TrustStatus::Trusted);
}

#[test]
fn non_tty_require_fails_with_hint() {
    let d = repo("[hooks]\npre = \"echo hi\"\n");
    let p = project(d.path()).unwrap();
    let err = trust::require(&ctx(false), &p).unwrap_err();
    let e = err.downcast_ref::<JigError>().unwrap();
    assert!(e.hint.as_ref().unwrap().contains("jig trust"));
}

#[test]
fn fingerprint_ignores_other_keys_and_order() {
    let a: toml::Table = toml::from_str("editor = \"a\"\n[run]\nx = \"1\"\ny = \"2\"\n").unwrap();
    let b: toml::Table = toml::from_str("[run]\ny = \"2\"\nx = \"1\"\n").unwrap();
    assert_eq!(trust::fingerprint(&a), trust::fingerprint(&b));
}

#[test]
fn cli_json_and_yes() {
    let d = repo("[run]\ndev = \"npm run dev\"\n");
    let s = tempfile::tempdir().unwrap();
    let jig = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_jig"))
            .current_dir(d.path())
            .env("JIG_STATE_DIR", s.path())
            .args(args)
            .output()
            .unwrap()
    };
    let o = jig(&["--json", "trust"]);
    assert!(!o.status.success());
    let out = String::from_utf8_lossy(&o.stdout);
    assert!(out.contains("jig trust --yes") && out.contains("jig trust --show"));
    let o = jig(&["--json", "--yes", "trust"]);
    let v: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(v["trusted"], true);
    assert!(v["commands"][0].as_str().unwrap().contains("npm run dev"));
    let o = jig(&["--json", "trust", "--revoke"]);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&o.stdout).unwrap()["revoked"],
        true
    );
    let o = jig(&["--json", "trust", "--revoke"]);
    assert!(o.status.success());
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&o.stdout).unwrap()["revoked"],
        false
    );
}

#[test]
fn interactive_decline_records_nothing_accept_records() {
    let d = repo("[run]\ndev = \"npm run dev\"\n");
    let p = project(d.path()).unwrap();
    let err = trust::require_with(&ctx(true), &p, &mut "n\n".as_bytes()).unwrap_err();
    assert_eq!(err.downcast_ref::<JigError>().unwrap().code, "untrusted");
    assert!(matches!(
        trust::status(&p).unwrap(),
        TrustStatus::Untrusted { .. }
    ));
    trust::require_with(&ctx(true), &p, &mut "y\n".as_bytes()).unwrap();
    assert_eq!(trust::status(&p).unwrap(), TrustStatus::Trusted);
}

#[test]
fn trust_records_the_shown_table_not_the_disk() {
    let d = repo("[run]\ndev = \"a\"\n");
    let p = project(d.path()).unwrap();
    let shown = toml_of(&d);
    std::fs::write(d.path().join("jig.toml"), "[run]\ndev = \"b\"\n").unwrap();
    trust::record(&p, &shown).unwrap();
    assert!(matches!(
        trust::status(&p).unwrap(),
        TrustStatus::Changed { .. }
    ));
}

#[test]
fn subprojects_are_trusted_separately_and_the_root_keeps_the_repo_key() {
    let d = repo("[run]\ndev = \"npm run dev\"\n");
    let sub = d.path().join("sub");
    std::fs::create_dir(&sub).unwrap();
    std::fs::write(sub.join("jig.toml"), "[run]\ndev = \"cargo run\"\n").unwrap();
    let root = project(d.path()).unwrap();
    let child = project(&sub).unwrap();
    // An entry keyed by the repo alone (older versions) is the root project file's.
    assert_eq!(trust::key(&root), root.trust_key());
    assert_ne!(trust::key(&child), trust::key(&root));
    trust::record(&root, &toml_of(&d)).unwrap();
    let sub_toml: toml::Table =
        toml::from_str(&std::fs::read_to_string(sub.join("jig.toml")).unwrap()).unwrap();
    assert!(matches!(
        trust::status(&child).unwrap(),
        TrustStatus::Untrusted { .. }
    ));
    trust::record(&child, &sub_toml).unwrap();
    assert_eq!(trust::status(&child).unwrap(), TrustStatus::Trusted);
    assert_eq!(trust::status(&root).unwrap(), TrustStatus::Trusted);
}
