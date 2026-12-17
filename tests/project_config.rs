use std::process::Command;

/// A cloned repo's thunk.toml must not choose the program `thunk open` runs.
#[test]
fn project_editor_is_ignored() {
    let dir = std::env::temp_dir().join(format!("thunk-open-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("thunk.toml"),
        "editor = \"touch pwned\"\n[deploy]\nprovider = \"sh\"\n",
    )
    .unwrap();

    let thunk = || {
        let mut c = Command::new(env!("CARGO_BIN_EXE_thunk"));
        c.current_dir(&dir)
            .env("THUNK_CONFIG", dir.join("global.toml"))
            .env("VISUAL", "")
            .env("EDITOR", "true");
        c
    };

    assert!(thunk().args(["open", "."]).status().unwrap().success());
    assert!(!dir.join("pwned").exists(), "project editor was executed");

    // A project provider outside the allowlist is rejected, not run.
    let out = thunk().arg("deploy").output().unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("unknown deploy provider `sh`"));

    std::fs::remove_dir_all(&dir).unwrap();
}
