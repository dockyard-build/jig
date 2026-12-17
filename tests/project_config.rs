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
