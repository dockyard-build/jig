#![cfg(unix)]
//! Agent integration: `jig hook <event>` (the agent's JSON on stdin) and
//! `jig agent hooks install|uninstall|status`. HOME is a temp dir; the agent binary is a fake.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as Std;

use assert_cmd::Command;
use serde_json::{Value, json};

struct Fx {
    tmp: tempfile::TempDir,
}

impl Fx {
    fn new() -> Fx {
        let fx = Fx {
            tmp: tempfile::tempdir().unwrap(),
        };
        let b = fx.base();
        for d in ["work", "bin", "home"] {
            fs::create_dir_all(b.join(d)).unwrap();
        }
        fs::write(b.join("gitconfig"), "").unwrap();
        fs::write(
            b.join("config.toml"),
            format!(
                "[sys]\nscan_roots = [{:?}]\n",
                b.join("work").to_str().unwrap()
            ),
        )
        .unwrap();
        fx.fake("gh", "echo '[]'");
        fx.fake("lsof", "true");
        fx
    }

    fn base(&self) -> PathBuf {
        self.tmp.path().canonicalize().unwrap()
    }

    fn home(&self) -> PathBuf {
        self.base().join("home")
    }

    fn fake(&self, name: &str, body: &str) {
        let p = self.base().join("bin").join(name);
        fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn git(&self, dir: &Path, args: &[&str]) -> String {
        let out = Std::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", self.base().join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// `work/app`, pushed to a bare remote.
    fn repo(&self) -> PathBuf {
        let r = self.base().join("work/app");
        fs::create_dir_all(&r).unwrap();
        self.git(&r, &["init", "-q", "-b", "main"]);
        fs::write(r.join(".gitignore"), ".next\nnode_modules\n").unwrap();
        fs::write(r.join("index.js"), "x").unwrap();
        self.git(&r, &["add", "-A"]);
        self.git(&r, &["commit", "-q", "-m", "init"]);
        let bare = self.base().join("app.git");
        fs::create_dir_all(&bare).unwrap();
        self.git(&bare, &["init", "-q", "--bare", "-b", "main"]);
        self.git(&r, &["remote", "add", "origin", bare.to_str().unwrap()]);
        self.git(&r, &["push", "-q", "-u", "origin", "main"]);
        self.git(&r, &["remote", "set-head", "origin", "main"]);
        r
    }

    fn jig(&self, dir: &Path) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        let b = self.base();
        c.current_dir(dir)
            .env("HOME", self.home())
            .env_remove("CODEX_HOME")
            .env("JIG_STATE_DIR", b.join("state"))
            .env("JIG_CONFIG", b.join("config.toml"))
            .env("JIG_DATA_DIR", b.join("data"))
            .env("GIT_CONFIG_GLOBAL", b.join("gitconfig"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("JIG_FAKE_FREE_BYTES", "100000000000")
            .env("PATH", format!("{}:/usr/bin:/bin", b.join("bin").display()))
            .env_remove("JIG_CD_FILE");
        c
    }

    fn hook(&self, dir: &Path, event: &str, input: &str) -> std::process::Output {
        self.jig(dir)
            .args(["hook", event, "--agent", "claude"])
            .write_stdin(input)
            .output()
            .unwrap()
    }

    /// A worktree made through the WorktreeCreate hook.
    fn agent_wt(&self, repo: &Path, name: &str) -> PathBuf {
        let input = json!({"name": name, "cwd": repo, "session_id": "s1",
            "hook_event_name": "WorktreeCreate"});
        let out = self.hook(repo, "worktree-create", &input.to_string());
        assert!(out.status.success(), "{}", err(&out));
        last_line(&out)
    }

    fn read_json(&self, p: &Path) -> Value {
        serde_json::from_str(&fs::read_to_string(p).unwrap()).unwrap()
    }
}

fn err(o: &std::process::Output) -> String {
    format!(
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&o.stdout),
        String::from_utf8_lossy(&o.stderr)
    )
}

fn last_line(o: &std::process::Output) -> PathBuf {
    PathBuf::from(
        String::from_utf8_lossy(&o.stdout)
            .lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim(),
    )
}

#[test]
fn worktree_create_prints_only_the_path() {
    let fx = Fx::new();
    let repo = fx.repo();
    let input = json!({"name": "bold-oak", "cwd": repo, "session_id": "sess-9",
        "transcript_path": "/x", "permission_mode": "default", "hook_event_name": "WorktreeCreate"});
    let out = fx.hook(&repo, "worktree-create", &input.to_string());
    assert!(out.status.success(), "{}", err(&out));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(stdout.trim().lines().count(), 1, "only the path: {stdout}");
    let wt = last_line(&out);
    assert!(wt.is_absolute() && wt.is_dir(), "{wt:?}");
    assert!(
        !wt.starts_with(&repo),
        "inside the repo, which the agent refuses"
    );
    assert_eq!(
        fx.git(&wt, &["branch", "--show-current"]),
        "worktree-bold-oak"
    );
    let reg = fs::read_to_string(fx.base().join("state/worktrees.json")).unwrap();
    assert!(reg.contains(r#""created_by": "agent:claude""#), "{reg}");
    assert!(reg.contains(r#""session": "sess-9""#), "{reg}");
}

#[test]
fn worktree_create_outside_repo_fails_cleanly() {
    let fx = Fx::new();
    let dir = fx.base().join("work/plain");
    fs::create_dir_all(&dir).unwrap();
    let input = json!({"name": "x", "cwd": dir}).to_string();
    let out = fx.hook(&dir, "worktree-create", &input);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "{}", err(&out));
    assert!(!out.stderr.is_empty());

    // A worktrees dir inside the repo is refused before anything is created.
    let repo = fx.repo();
    fs::write(
        fx.base().join("config.toml"),
        "[worktrees]\ndir = \".wt\"\n",
    )
    .unwrap();
    let input = json!({"name": "x", "cwd": repo}).to_string();
    let out = fx.hook(&repo, "worktree-create", &input);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "{}", err(&out));
    assert!(String::from_utf8_lossy(&out.stderr).contains("worktrees.dir"));
    assert!(!repo.join(".wt").exists());
}

#[test]
fn malformed_stdin_fails_cleanly() {
    let fx = Fx::new();
    let repo = fx.repo();
    for input in ["", "not json", r#"{"cwd": 3}"#, r#"{"name": "../evil"}"#] {
        let out = fx.hook(&repo, "worktree-create", input);
        assert!(!out.status.success(), "{input}");
        assert!(out.stdout.is_empty(), "{input}: {}", err(&out));
        assert!(!out.stderr.is_empty(), "{input}");
    }
}

#[test]
fn worktree_remove_keeps_dirty_and_exits_nonzero() {
    let fx = Fx::new();
    let repo = fx.repo();
    let wt = fx.agent_wt(&repo, "dirty-one");
    fs::write(wt.join("notes.txt"), "unsaved").unwrap();
    let out = fx.hook(
        &repo,
        "worktree-remove",
        &json!({"worktree_path": wt}).to_string(),
    );
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("uncommitted"),
        "{}",
        err(&out)
    );
    assert!(wt.join("notes.txt").exists());
}

#[test]
fn worktree_remove_cleans_merged() {
    let fx = Fx::new();
    let repo = fx.repo();
    let wt = fx.agent_wt(&repo, "done-one");
    fs::create_dir_all(wt.join(".next")).unwrap();
    let out = fx.hook(
        &repo,
        "worktree-remove",
        &json!({"worktree_path": wt}).to_string(),
    );
    assert!(out.status.success(), "{}", err(&out));
    assert!(!wt.exists());
    assert!(!fx.git(&repo, &["worktree", "list"]).contains("done-one"));
    assert_eq!(
        fx.git(&repo, &["branch", "--list", "worktree-done-one"]),
        ""
    );

    // Already gone: nothing to do, not a failure.
    let out = fx.hook(
        &repo,
        "worktree-remove",
        &json!({"worktree_path": wt}).to_string(),
    );
    assert!(out.status.success(), "{}", err(&out));
}

#[test]
fn session_start_adds_context() {
    let fx = Fx::new();
    let repo = fx.repo();
    let out = fx.hook(
        &repo,
        "session-start",
        &json!({"cwd": repo, "source": "startup"}).to_string(),
    );
    assert!(out.status.success(), "{}", err(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SessionStart");
    let ctx = v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(
        ctx.contains("jig wt new") && ctx.contains("jig wt done"),
        "{ctx}"
    );

    // Bad input still starts the session.
    let out = fx.hook(&repo, "session-start", "garbage");
    assert!(out.status.success(), "{}", err(&out));
}

#[test]
fn stop_blocks_once_with_reason() {
    let fx = Fx::new();
    let repo = fx.repo();
    let wt = fx.agent_wt(&repo, "busy");
    fs::write(wt.join("notes.txt"), "unsaved").unwrap();
    let input = json!({"session_id": "s1", "cwd": wt, "stop_hook_active": false}).to_string();

    let out = fx.hook(&wt, "stop", &input);
    assert!(out.status.success(), "{}", err(&out));
    let v: Value = serde_json::from_slice(&out.stdout).expect("a decision");
    assert_eq!(v["decision"], "block");
    assert!(v["reason"].as_str().unwrap().contains("uncommitted"), "{v}");

    // Same situation: never the same reminder twice.
    let out = fx.hook(&wt, "stop", &input);
    assert!(out.status.success());
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("block"),
        "{}",
        err(&out)
    );

    // Already continuing because of a stop hook: always allowed.
    fs::write(wt.join("more.txt"), "x").unwrap();
    let active = json!({"session_id": "s1", "cwd": wt, "stop_hook_active": true}).to_string();
    let out = fx.hook(&wt, "stop", &active);
    assert!(out.status.success());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("block"));

    // The main checkout is never nagged.
    let main = json!({"session_id": "s2", "cwd": repo}).to_string();
    fs::write(repo.join("scratch.txt"), "x").unwrap();
    let out = fx.hook(&repo, "stop", &main);
    assert!(!String::from_utf8_lossy(&out.stdout).contains("block"));
}

#[test]
fn stop_allows_on_bad_input() {
    let fx = Fx::new();
    let dir = fx.base().join("work");
    for input in ["", "{", r#"{"cwd": "/nonexistent/x"}"#, r#"[1,2]"#] {
        let out = fx.hook(&dir, "stop", input);
        assert!(out.status.success(), "{input}: {}", err(&out));
        assert!(!String::from_utf8_lossy(&out.stdout).contains("block"));
    }
}

fn commands(hooks: &Value, event: &str) -> Vec<String> {
    hooks[event]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|g| g["hooks"].as_array().cloned().unwrap_or_default())
        .filter_map(|h| h["command"].as_str().map(String::from))
        .collect()
}

#[test]
fn install_claude_writes_plugin_dir() {
    let fx = Fx::new();
    let log = fx.base().join("claude-calls");
    fx.fake(
        "claude",
        &format!("echo \"$@\" >> {}\nexit 0", log.display()),
    );
    let out = fx
        .jig(&fx.base())
        .args(["agent", "hooks", "install", "claude"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", err(&out));
    assert!(
        fs::read_to_string(&log)
            .unwrap()
            .contains("plugin validate")
    );
    let dir = fx.home().join(".claude/skills/jig");
    let manifest = fx.read_json(&dir.join(".claude-plugin/plugin.json"));
    assert_eq!(manifest["name"], "jig");
    let hooks = fx.read_json(&dir.join("hooks/hooks.json"));
    for (event, arg) in [
        ("WorktreeCreate", "worktree-create"),
        ("WorktreeRemove", "worktree-remove"),
        ("SessionStart", "session-start"),
        ("Stop", "stop"),
    ] {
        let cmds = commands(&hooks["hooks"], event);
        assert_eq!(cmds.len(), 1, "{event}: {hooks:#}");
        let (exe, rest) = cmds[0].split_once(" hook ").unwrap();
        assert!(
            Path::new(exe).is_absolute() && exe.ends_with("jig"),
            "{exe}"
        );
        assert_eq!(rest, format!("{arg} --agent claude"));
    }
    let skill = fs::read_to_string(dir.join("skills/jig/SKILL.md")).unwrap();
    assert!(
        skill.starts_with("---\nname: jig\ndescription: "),
        "{skill}"
    );
    assert!(!fx.home().join(".claude/settings.json").exists());

    let st = fx
        .jig(&fx.base())
        .args(["--json", "agent", "hooks", "status"])
        .output()
        .unwrap();
    let v: Value = serde_json::from_slice(&st.stdout).unwrap();
    assert_eq!(v["agents"][0]["agent"], "claude");
    assert_eq!(v["agents"][0]["installed"], true, "{v:#}");
    assert_eq!(v["agents"][1]["installed"], false, "{v:#}");
}

#[test]
fn install_claude_falls_back_to_settings() {
    let fx = Fx::new();
    fx.fake("claude", "echo 'invalid manifest' >&2; exit 1");
    let settings = fx.home().join(".claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let mine = json!({"model": "x", "hooks": {"Stop": [{"hooks": [{"type": "command", "command": "say done"}]}]}});
    fs::write(&settings, serde_json::to_string_pretty(&mine).unwrap()).unwrap();

    for _ in 0..2 {
        let out = fx
            .jig(&fx.base())
            .args(["agent", "hooks", "install", "claude"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", err(&out));
    }
    let v = fx.read_json(&settings);
    assert_eq!(v["model"], "x");
    let stop = commands(&v["hooks"], "Stop");
    assert_eq!(stop.len(), 2, "{v:#}");
    assert_eq!(stop[0], "say done");
    assert_eq!(commands(&v["hooks"], "WorktreeCreate").len(), 1);
    assert!(fx.home().join(".claude/settings.json.bak").exists());
    assert!(!fx.home().join(".claude/skills/jig/.claude-plugin").exists());
    assert!(fx.home().join(".claude/skills/jig/SKILL.md").exists());

    let out = fx
        .jig(&fx.base())
        .args(["agent", "hooks", "uninstall", "claude"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", err(&out));
    assert_eq!(fx.read_json(&settings), mine);
    assert!(!fx.home().join(".claude/skills/jig").exists());
}

#[test]
fn install_codex_merges_hooks_json() {
    let fx = Fx::new();
    let hooks = fx.home().join(".codex/hooks.json");
    fs::create_dir_all(hooks.parent().unwrap()).unwrap();
    let mine = json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "notify"}]}]}});
    fs::write(&hooks, mine.to_string()).unwrap();
    for _ in 0..2 {
        let out = fx
            .jig(&fx.base())
            .args(["agent", "hooks", "install", "codex"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", err(&out));
        assert!(String::from_utf8_lossy(&out.stdout).contains("/hooks"));
    }
    let v = fx.read_json(&hooks);
    assert_eq!(commands(&v["hooks"], "Stop").len(), 2, "{v:#}");
    assert_eq!(commands(&v["hooks"], "Stop")[0], "notify");
    let ss = commands(&v["hooks"], "SessionStart");
    assert_eq!(ss.len(), 1);
    assert!(ss[0].ends_with(" hook session-start --agent codex"));
    assert!(v["hooks"].get("WorktreeCreate").is_none());
    let skill = fs::read_to_string(fx.home().join(".agents/skills/jig/SKILL.md")).unwrap();
    assert!(skill.contains("\nname: jig\n") && skill.contains("\ndescription: "));
}

#[test]
fn uninstall_removes_exactly_ours() {
    let fx = Fx::new();
    let hooks = fx.home().join(".codex/hooks.json");
    fs::create_dir_all(hooks.parent().unwrap()).unwrap();
    let mine = json!({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "notify"}]}]}});
    fs::write(&hooks, mine.to_string()).unwrap();
    fx.fake("claude", "exit 0");
    let run = |args: &[&str]| {
        let out = fx.jig(&fx.base()).args(args).output().unwrap();
        assert!(out.status.success(), "{}", err(&out));
    };
    run(&["agent", "hooks", "install", "all"]);
    // Someone else's file in the skills dir stays.
    fs::write(fx.home().join(".claude/skills/jig/notes.md"), "mine").unwrap();
    run(&["agent", "hooks", "uninstall", "all"]);
    assert_eq!(fx.read_json(&hooks), mine);
    assert!(!fx.home().join(".agents/skills/jig").exists());
    let left: Vec<_> = fs::read_dir(fx.home().join(".claude/skills/jig"))
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, vec!["notes.md"]);
}

#[test]
fn install_dry_run_writes_nothing() {
    let fx = Fx::new();
    let log = fx.base().join("claude-calls");
    fx.fake("claude", &format!("echo \"$@\" >> {}", log.display()));
    let out = fx
        .jig(&fx.base())
        .args(["--json", "agent", "hooks", "install", "all", "--dry-run"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", err(&out));
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(
        !v["installed"][0]["files"].as_array().unwrap().is_empty(),
        "{v:#}"
    );
    assert_eq!(fs::read_dir(fx.home()).unwrap().count(), 0);
    assert!(!log.exists());
}

#[test]
fn repo_has_no_vendor_name() {
    let needle = ["claude", "code"].join(" ");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut hits = vec![];
    fn walk(dir: &Path, needle: &str, hits: &mut Vec<PathBuf>) {
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            let name = e.file_name();
            if [".git", "target"]
                .contains(&name.to_string_lossy().as_ref())
            {
                continue;
            }
            if p.is_dir() {
                walk(&p, needle, hits);
            } else if let Ok(s) = fs::read_to_string(&p)
                && s.to_lowercase().contains(needle)
            {
                hits.push(p);
            }
        }
    }
    walk(root, &needle, &mut hits);
    assert!(hits.is_empty(), "{hits:?}");
}
