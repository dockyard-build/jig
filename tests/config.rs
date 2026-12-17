use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use jig::config::{Config, Scope, ensure};
use jig::output::{Ctx, JigError};
use jig::paths::Project;

struct Env {
    dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        Env {
            dir: tempfile::tempdir().unwrap(),
        }
    }
    fn global(&self) -> PathBuf {
        self.dir.path().join("global.toml")
    }
    fn project(&self) -> PathBuf {
        self.dir.path().join("jig.toml")
    }
    fn jig(&self, args: &[&str]) -> Output {
        self.jig_env(args, &[])
    }
    fn jig_env(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_jig"));
        c.current_dir(self.dir.path())
            .env("JIG_CONFIG", self.global())
            .env("JIG_LEGACY_CONFIG", self.dir.path().join("no-legacy.toml"))
            .args(args);
        for (k, v) in env {
            c.env(k, v);
        }
        c.output().unwrap()
    }
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

fn json(o: &Output) -> serde_json::Value {
    assert!(o.status.success(), "{o:?}");
    serde_json::from_slice(&o.stdout).unwrap()
}

#[test]
fn env_beats_project_beats_global() {
    let e = Env::new();
    std::fs::write(e.global(), "[foo]\nbar = \"global\"\n").unwrap();
    let v = json(&e.jig(&["--json", "config", "get", "foo.bar"]));
    assert_eq!(
        (v["value"].as_str(), v["source"].as_str()),
        (Some("global"), Some("global"))
    );

    std::fs::write(e.project(), "[foo]\nbar = \"project\"\n").unwrap();
    let v = json(&e.jig(&["--json", "config", "get", "foo.bar"]));
    assert_eq!(
        (v["value"].as_str(), v["source"].as_str()),
        (Some("project"), Some("project"))
    );

    let o = e.jig_env(
        &["--json", "config", "get", "foo.bar"],
        &[("JIG_FOO_BAR", "env")],
    );
    let v = json(&o);
    assert_eq!(
        (v["value"].as_str(), v["source"].as_str()),
        (Some("env"), Some("env"))
    );

    // An empty variable counts as unset.
    let o = e.jig_env(
        &["--json", "config", "get", "foo.bar"],
        &[("JIG_FOO_BAR", "")],
    );
    assert_eq!(json(&o)["source"], "project");
}

#[test]
fn set_preserves_comments() {
    let e = Env::new();
    std::fs::write(e.global(), "# my editors\nother = 1 # keep me\n").unwrap();
    assert!(e.jig(&["config", "set", "editor", "zed"]).status.success());
    assert!(
        e.jig(&["config", "set", "deploy.provider", "netlify"])
            .status
            .success()
    );
    let text = std::fs::read_to_string(e.global()).unwrap();
    assert!(text.contains("# my editors"), "{text}");
    assert!(text.contains("# keep me"), "{text}");
    assert!(text.contains("editor = \"zed\""), "{text}");
    assert!(text.contains("provider = \"netlify\""), "{text}");
    assert!(
        e.jig(&["config", "unset", "deploy.provider"])
            .status
            .success()
    );
    let text = std::fs::read_to_string(e.global()).unwrap();
    assert!(!text.contains("deploy"), "{text}");
    assert!(text.contains("# my editors"), "{text}");
}

#[test]
fn set_types_literals() {
    let e = Env::new();
    e.jig(&["config", "set", "a.n", "3"]);
    e.jig(&["config", "set", "a.b", "true"]);
    e.jig(&["config", "set", "a.s", "hello world"]);
    let t: toml::Table = std::fs::read_to_string(e.global())
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(t["a"]["n"].as_integer(), Some(3));
    assert_eq!(t["a"]["b"].as_bool(), Some(true));
    assert_eq!(t["a"]["s"].as_str(), Some("hello world"));
}

#[test]
fn set_project_scope_writes_jig_toml() {
    let e = Env::new();
    assert!(
        e.jig(&["config", "set", "--project", "deploy.provider", "netlify"])
            .status
            .success()
    );
    let text = std::fs::read_to_string(e.project()).unwrap();
    assert!(text.contains("provider = \"netlify\""), "{text}");
    assert!(!e.global().exists());
    // Program-naming keys cannot be set in a project file.
    let o = e.jig(&["config", "set", "--project", "editor", "vim"]);
    assert!(!o.status.success());
}

#[test]
fn legacy_config_is_migrated() {
    let e = Env::new();
    let legacy = e.dir.path().join("legacy.toml");
    std::fs::write(&legacy, "editor = \"nvim\"\n").unwrap();
    let o = e.jig_env(
        &["config", "get", "editor"],
        &[("JIG_LEGACY_CONFIG", legacy.to_str().unwrap())],
    );
    assert_eq!(stdout(&o), "nvim\n");
    assert!(String::from_utf8_lossy(&o.stderr).contains("moved config from"));
    assert!(e.global().is_file());
}

fn offline(global: &Path) -> (Project, Config) {
    let project = Project {
        root: global.parent().unwrap().to_path_buf(),
        git_root: None,
        common_dir: None,
        config: None,
    };
    let cfg = Config::from_parts(global.to_path_buf(), None, Default::default()).unwrap();
    (project, cfg)
}

#[test]
fn ensure_non_interactive_errors_with_hint() {
    let e = Env::new();
    let (project, mut cfg) = offline(&e.global());
    let ctx = Ctx {
        json: false,
        yes: false,
        verbose: 0,
        color: false,
        interactive: false,
    };
    let err = ensure(
        &ctx,
        &mut cfg,
        &project,
        "agent.default",
        "Which agent?",
        &["claude".into()],
        Scope::Global,
    )
    .unwrap_err();
    let err = err.downcast_ref::<JigError>().unwrap();
    assert!(
        err.hint.as_deref().unwrap().contains("jig config set"),
        "{err:?}"
    );

    std::fs::write(e.global(), "[agent]\ndefault = \"claude\"\n").unwrap();
    let (project, mut cfg) = offline(&e.global());
    let got = ensure(
        &ctx,
        &mut cfg,
        &project,
        "agent.default",
        "Which agent?",
        &[],
        Scope::Global,
    )
    .unwrap();
    assert_eq!(got, "claude");
}

#[test]
fn list_json_has_sources() {
    let e = Env::new();
    std::fs::write(
        e.global(),
        "editor = \"vim\"\n[deploy]\nprovider = \"vercel\"\n",
    )
    .unwrap();
    std::fs::write(e.project(), "[deploy]\nprovider = \"netlify\"\n").unwrap();
    let v = json(&e.jig(&["--json", "config", "list"]));
    assert_eq!(v["editor"]["source"], "global");
    assert_eq!(v["deploy.provider"]["value"], "netlify");
    assert_eq!(v["deploy.provider"]["source"], "project");
    let text = stdout(&e.jig(&["config", "list"]));
    assert!(
        text.contains("deploy.provider = netlify  (project)"),
        "{text}"
    );
}

#[test]
fn schema_and_path_and_edit() {
    let e = Env::new();
    let v: serde_json::Value =
        serde_json::from_str(&stdout(&e.jig(&["config", "schema"]))).unwrap();
    assert!(v["properties"]["editor"].is_object());
    assert_eq!(
        stdout(&e.jig(&["config", "path"])).trim(),
        e.global().to_str().unwrap()
    );
    assert!(
        e.jig_env(&["config", "edit"], &[("EDITOR", "true"), ("VISUAL", "")])
            .status
            .success()
    );
    assert!(e.global().is_file());
}

#[test]
fn set_migrates_legacy_first() {
    let e = Env::new();
    let legacy = e.dir.path().join("legacy.toml");
    std::fs::write(&legacy, "old = \"keep\"\n").unwrap();
    let o = e.jig_env(
        &["config", "set", "editor", "zed"],
        &[("JIG_LEGACY_CONFIG", legacy.to_str().unwrap())],
    );
    assert!(o.status.success());
    assert!(String::from_utf8_lossy(&o.stderr).contains("moved config from"));
    let text = std::fs::read_to_string(e.global()).unwrap();
    assert!(
        text.contains("old = \"keep\"") && text.contains("editor = \"zed\""),
        "{text}"
    );
}

#[test]
fn json_for_path_set_unset() {
    let e = Env::new();
    let v = json(&e.jig(&["--json", "config", "path"]));
    assert_eq!(v["path"], e.global().to_str().unwrap());
    let v = json(&e.jig(&["--json", "config", "set", "a.b", "1"]));
    assert_eq!(
        (v["key"].as_str(), v["scope"].as_str()),
        (Some("a.b"), Some("global"))
    );
    let v = json(&e.jig(&["--json", "config", "unset", "a.b"]));
    assert_eq!(v["removed"], true);
}

#[test]
fn inline_tables_are_editable() {
    let e = Env::new();
    std::fs::write(e.global(), "deploy = { provider = \"vercel\" }\n").unwrap();
    assert!(
        e.jig(&["config", "set", "deploy.provider", "netlify"])
            .status
            .success()
    );
    assert_eq!(
        stdout(&e.jig(&["config", "get", "deploy.provider"])),
        "netlify\n"
    );
    assert!(
        e.jig(&["config", "unset", "deploy.provider"])
            .status
            .success()
    );
    assert!(
        !e.jig(&["config", "get", "deploy.provider"])
            .status
            .success()
    );
}
