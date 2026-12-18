use std::process::Command;

/// A cloned repo's jig.toml must not choose the program `jig open` runs.
#[test]
fn project_editor_is_ignored() {
    let dir = std::env::temp_dir().join(format!("jig-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("jig.toml"),
        "editor = \"touch pwned\"\n[deploy]\nprovider = \"sh\"\n",
    )
    .unwrap();

    let jig = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_jig"));
        c.current_dir(&dir)
            .env("JIG_CONFIG", dir.join("global.toml"))
            .env("VISUAL", "")
            .env("EDITOR", "true");
        c
    };

    assert!(jig().args(["open", "."]).status().unwrap().success());
    assert!(!dir.join("pwned").exists(), "project editor was executed");

    // A project provider outside the allowlist is rejected, not run.
    let out = jig().arg("deploy").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown deploy provider `sh`"));

    std::fs::remove_dir_all(&dir).unwrap();
}

/// `agent.<name>.auto` is global only: a project value warns and is not used.
#[test]
fn project_agent_auto_is_ignored() {
    let dir = std::env::temp_dir().join(format!("jig-auto-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("jig.toml"), "[agent.claude]\nauto = true\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_jig"))
        .current_dir(&dir)
        .env("JIG_CONFIG", dir.join("global.toml"))
        .args(["config", "get", "agent.claude.auto"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("ignoring agent.claude.auto"), "{err}");
    assert!(!String::from_utf8_lossy(&out.stdout).contains("true"));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Outside git, the jig.toml walk stops at $HOME.
// Windows takes the home folder from the user profile, not $HOME.
#[cfg(unix)]
#[test]
fn walk_outside_git_stops_at_home() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let home = root.join("home");
    std::fs::create_dir_all(home.join("a/b")).unwrap();
    std::fs::write(root.join("jig.toml"), "[deploy]\nprovider = \"above\"\n").unwrap();
    let get = || {
        let out = Command::new(env!("CARGO_BIN_EXE_jig"))
            .current_dir(home.join("a/b"))
            .env("HOME", &home)
            .env("JIG_CONFIG", root.join("global.toml"))
            .args(["--json", "config", "get", "deploy.provider"])
            .output()
            .unwrap();
        serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()
    };
    assert_eq!(get()["error"]["code"], "not_found");
    std::fs::write(home.join("jig.toml"), "[deploy]\nprovider = \"home\"\n").unwrap();
    assert_eq!(get()["value"], "home");
}
