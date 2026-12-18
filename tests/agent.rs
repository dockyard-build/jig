#![cfg(unix)] // fake agents, tmux and gh are sh scripts

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command as Std;
use std::time::{Duration, Instant};

use assert_cmd::Command;
use serde_json::Value;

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
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn which(prog: &str) -> String {
    let out = Std::new("sh")
        .args(["-c", &format!("command -v {prog}")])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Records its argv (NUL-separated), `$PORT` and cwd under `<tmp>/<name>.*`, then says hello.
fn fake_agent(bin: &Path, tmp: &Path, name: &str, tail: &str) {
    let t = tmp.display();
    script(
        &bin.join(name),
        &format!(
            r#": > "{t}/{name}.args.tmp"
for a in "$@"; do printf '%s\0' "$a" >> "{t}/{name}.args.tmp"; done
/bin/mv "{t}/{name}.args.tmp" "{t}/{name}.args"
printf '%s' "$PORT" > "{t}/{name}.port"
pwd > "{t}/{name}.pwd"
echo "hello from {name}"
{tail}"#
        ),
    );
}

struct Fx {
    tmp: tempfile::TempDir,
    repo: PathBuf,
    bin: PathBuf,
}

impl Fx {
    /// Repo `proj` on `main`, isolated jig dirs, `agent.default = "claude"`, and a PATH holding
    /// only real git/sh/ps/sleep plus fake claude/codex/aider (no tmux unless `with_tmux`).
    fn new(jig_toml: Option<&str>) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("proj");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a").unwrap();
        if let Some(t) = jig_toml {
            fs::write(repo.join("jig.toml"), t).unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        let bin = tmp.path().join("bin");
        fs::create_dir(&bin).unwrap();
        for p in ["git", "sh", "ps", "sleep", "env"] {
            std::os::unix::fs::symlink(which(p), bin.join(p)).unwrap();
        }
        for a in ["claude", "codex", "aider"] {
            fake_agent(&bin, tmp.path(), a, "exit ${FAKE_EXIT:-0}");
        }
        fs::write(
            tmp.path().join("config.toml"),
            "[agent]\ndefault = \"claude\"\n",
        )
        .unwrap();
        Fx { tmp, repo, bin }
    }

    /// A fake tmux that applies tmux's `;` / `\;` argument rule, logs the resulting argv,
    /// runs a new session's command (from its own cwd, like a real client) and tracks its pid.
    fn with_tmux(&self) {
        let t = self.tmp.path().display();
        script(
            &self.bin.join("tmux"),
            &format!(
                r#"n=$#
for a in "$@"; do
  case "$a" in
    *'\;') a="${{a%??}};" ;;
    *';') echo "tmux: an argument ending in ; splits the command" >&2; exit 99 ;;
  esac
  set -- "$@" "$a"
done
shift $n
{{ for a in "$@"; do printf '%s\037' "$a"; done; printf '\036'; }} >> "{t}/tmux.log"
case "$1" in
new-session)
  shift; s=
  while [ "$1" != "--" ]; do
    case "$1" in -s) s=$2; shift 2;; -c|-e) echo "unexpected $1" >&2; exit 98;; *) shift;; esac
  done
  shift
  "$@" >/dev/null 2>&1 &
  echo $! > "{t}/tmux-$s.pid"
  ;;
display|has-session|kill-session)
  tg=; prev=; for a in "$@"; do [ "$prev" = "-t" ] && tg=$a; prev=$a; done
  case "$tg" in =*) ;; *) echo "inexact target $tg" >&2; exit 97 ;; esac
  pf="{t}/tmux-${{tg#=}}.pid"
  [ -f "$pf" ] || exit 1
  read pid < "$pf"
  case "$1" in
    display) echo "$pid" ;;
    has-session) kill -0 "$pid" 2>/dev/null || exit 1 ;;
    kill-session)
      ps -A -o pid= -o ppid= | while read c p; do [ "$p" = "$pid" ] && kill "$c"; done
      kill "$pid"; : > "$pf" ;;
  esac
  ;;
esac
exit 0"#
            ),
        );
    }

    fn tmux_calls(&self) -> Vec<Vec<String>> {
        let s = fs::read_to_string(self.tmp.path().join("tmux.log")).unwrap_or_default();
        s.split('\x1e')
            .filter(|c| !c.is_empty())
            .map(|c| {
                c.split('\x1f')
                    .filter(|a| !a.is_empty())
                    .map(String::from)
                    .collect()
            })
            .collect()
    }

    fn jig(&self) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        c.current_dir(&self.repo)
            .env("PATH", &self.bin)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("JIG_STATE_DIR", self.tmp.path().join("state"))
            .env("JIG_CONFIG", self.tmp.path().join("config.toml"))
            .env("JIG_DATA_DIR", self.tmp.path().join("data"))
            .env_remove("TMUX")
            .env_remove("JIG_AGENT_DEFAULT");
        c
    }

    fn ok(&self, args: &[&str]) -> Value {
        let out = self.jig().arg("--json").args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn err(&self, args: &[&str]) -> Value {
        let out = self.jig().arg("--json").args(args).output().unwrap();
        assert!(!out.status.success(), "{args:?} should fail");
        serde_json::from_slice::<Value>(&out.stdout).unwrap()["error"].clone()
    }

    fn args_of(&self, agent: &str) -> Vec<String> {
        let p = self.tmp.path().join(format!("{agent}.args"));
        wait_for(&p);
        fs::read_to_string(p)
            .unwrap()
            .split('\0')
            .filter(|s| !s.is_empty())
            .map(String::from)
            .collect()
    }

    fn has_branch(&self, b: &str) -> bool {
        Std::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{b}"),
            ])
            .current_dir(&self.repo)
            .output()
            .unwrap()
            .status
            .success()
    }

    fn wt_dir(&self, name: &str) -> PathBuf {
        self.tmp.path().join("proj.worktrees").join(name)
    }

    fn agents_state(&self) -> Value {
        fs::read_to_string(self.tmp.path().join("state/agents.json"))
            .map(|s| serde_json::from_str(&s).unwrap())
            .unwrap_or(Value::Null)
    }
}

fn wait_for(p: &Path) {
    let t = Instant::now();
    while !p.exists() || fs::metadata(p).map_or(0, |m| m.len()) == 0 {
        assert!(
            t.elapsed() < Duration::from_secs(10),
            "{} never appeared",
            p.display()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn exit_file(v: &Value) -> PathBuf {
    PathBuf::from(v["log"].as_str().unwrap()).with_extension("exit")
}

fn alive(pid: u32) -> bool {
    Std::new("ps")
        .args(["-o", "stat=", "-p", &pid.to_string()])
        .output()
        .map(|o| {
            let s = String::from_utf8_lossy(&o.stdout).trim().to_string();
            !s.is_empty() && !s.starts_with('Z')
        })
        .unwrap_or(false)
}

#[test]
fn new_detached_runs_the_agent_in_its_worktree_with_prompt_and_port() {
    let fx = Fx::new(None);
    let v = fx.ok(&["agent", "new", "Fix the login bug"]);
    assert_eq!(v["name"], "fix-the-login-bug");
    assert_eq!(v["branch"], "agent/fix-the-login-bug");
    assert_eq!(v["mode"], "supervised");
    assert_eq!(v["session"], Value::Null);
    let dir = fx.wt_dir("agent-fix-the-login-bug").canonicalize().unwrap();
    assert_eq!(v["worktree"], dir.to_str().unwrap());
    assert!(fx.has_branch("agent/fix-the-login-bug"));

    // The prompt is one argv element; PORT is the block's first port; cwd is the worktree.
    assert_eq!(fx.args_of("claude"), ["Fix the login bug"]);
    let port = fs::read_to_string(fx.tmp.path().join("claude.port")).unwrap();
    assert_eq!(port, v["ports"]["base"].to_string());
    let pwd = fs::read_to_string(fx.tmp.path().join("claude.pwd")).unwrap();
    assert_eq!(Path::new(pwd.trim()).canonicalize().unwrap(), dir);

    let state = fx.agents_state();
    let rec = state.as_object().unwrap().values().next().unwrap()["fix-the-login-bug"].clone();
    assert_eq!(rec["agent"], "claude");
    assert_eq!(rec["task"], "Fix the login bug");
    assert_eq!(rec["from"], "main");
    // C5: the worktree registry says an agent made it.
    let reg = fs::read_to_string(fx.tmp.path().join("state/worktrees.json")).unwrap();
    assert!(reg.contains(r#""created_by": "agent:claude""#), "{reg}");

    wait_for(&exit_file(&v));
    let log = fs::read_to_string(v["log"].as_str().unwrap()).unwrap();
    assert!(log.contains("hello from claude"), "{log}");
    let ls = fx.ok(&["agent", "ls"]);
    let a = &ls["agents"][0];
    assert_eq!(a["name"], "fix-the-login-bug");
    assert_eq!(a["status"], "done");
    assert_eq!(a["changed"], 0);
    assert_eq!(a["ports"]["base"], v["ports"]["base"]);

    // `wt ls` knows the worktree belongs to the agent.
    let wts = fx.ok(&["wt", "ls"]);
    let w = wts["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["branch"] == "agent/fix-the-login-bug")
        .unwrap();
    assert_eq!(w["agent"]["name"], "fix-the-login-bug");
}

#[test]
fn ls_reports_a_failed_exit() {
    let fx = Fx::new(None);
    let mut c = fx.jig();
    let out = c
        .env("FAKE_EXIT", "3")
        .args(["--json", "agent", "new", "break it"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    wait_for(&exit_file(&v));
    let a = &fx.ok(&["agent", "ls"])["agents"][0];
    assert_eq!(a["status"], "failed");
    assert_eq!(a["detail"], "exited with 3");
}

#[test]
fn auto_mode_uses_each_builtins_headless_argv() {
    let fx = Fx::new(None);
    fx.ok(&["agent", "new", "do x", "--auto"]);
    assert_eq!(
        fx.args_of("claude"),
        ["-p", "do x", "--permission-mode", "acceptEdits"]
    );
    fx.ok(&["agent", "new", "do y", "--auto", "--agent", "codex"]);
    assert_eq!(fx.args_of("codex"), ["exec", "do y"]);
    fx.ok(&["agent", "new", "do z", "--auto", "--agent", "aider"]);
    assert_eq!(fx.args_of("aider"), ["--message", "do z", "--yes-always"]);
}

#[test]
fn auto_config_and_cmd_override() {
    let fx = Fx::new(None);
    fake_agent(&fx.bin, fx.tmp.path(), "myclaude", "");
    fs::write(
        fx.tmp.path().join("config.toml"),
        "[agent]\ndefault = \"claude\"\n[agent.claude]\nauto = true\ncmd = \"myclaude\"\n",
    )
    .unwrap();
    let v = fx.ok(&["agent", "new", "t"]);
    assert_eq!(v["mode"], "auto");
    assert_eq!(
        fx.args_of("myclaude"),
        ["-p", "t", "--permission-mode", "acceptEdits"]
    );
}

#[test]
fn dry_run_creates_nothing() {
    let fx = Fx::new(None);
    let v = fx.ok(&["agent", "new", "Add docs", "--dry-run"]);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["argv"], serde_json::json!(["claude", "Add docs"]));
    assert_eq!(v["runtime"], "detached");
    assert!(!fx.has_branch("agent/add-docs"));
    assert!(!fx.wt_dir("agent-add-docs").exists());
    assert_eq!(fx.agents_state(), Value::Null);
    assert!(!fx.tmp.path().join("state/ports.json").exists());
    assert!(!fx.tmp.path().join("claude.args").exists());
}

#[test]
fn untrusted_setup_in_a_non_tty_creates_nothing() {
    let fx = Fx::new(Some("[worktree]\nsetup = [\"true\"]\n"));
    let e = fx.err(&["agent", "new", "x"]);
    assert_eq!(e["code"], "untrusted");
    assert!(!fx.has_branch("agent/x"));
    assert!(!fx.wt_dir("agent-x").exists());
    assert_eq!(fx.agents_state(), Value::Null);
}

#[test]
fn tmux_runtime_passes_the_task_verbatim() {
    let fx = Fx::new(None);
    fx.with_tmux();
    let task = "it's \"quoted\" $(touch pwned) `touch pwned2` $HOME\nsecond line\\n";
    let v = fx.ok(&["agent", "new", task, "--name", "tricky"]);
    assert_eq!(v["session"], "jig-proj-tricky");
    assert_eq!(fx.args_of("claude"), [task]);
    assert!(!fx.repo.join("pwned").exists() && !fx.wt_dir("agent-tricky/pwned").exists());

    let calls = fx.tmux_calls();
    let new = &calls[0];
    let dash = new.iter().position(|a| a == "--").unwrap();
    // No -c / -e: tmux format-expands -c, and -e needs tmux 3.2.
    assert_eq!(&new[..dash], ["new-session", "-d", "-s", "jig-proj-tricky"]);
    assert_eq!(new[dash + 1], "env");
    let port = format!("PORT={}", v["ports"]["base"]);
    assert!(new.contains(&port), "{new:?}");
    assert!(new.iter().any(|a| a.starts_with("JIG_EXIT_FILE=")));
    let sh = new.iter().position(|a| a == "sh").unwrap();
    assert_eq!(new[sh + 1], "-c");
    assert_eq!(&new[sh + 3..], ["sh", "claude", task]);
    // The agent ran in the worktree although tmux got no -c.
    let pwd = fs::read_to_string(fx.tmp.path().join("claude.pwd")).unwrap();
    let wt = fx.wt_dir("agent-tricky").canonicalize().unwrap();
    assert_eq!(Path::new(pwd.trim()).canonicalize().unwrap(), wt);

    let log = v["log"].as_str().unwrap();
    assert_eq!(
        &calls[1][..4],
        ["pipe-pane", "-t", "=jig-proj-tricky", "-o"]
    );
    assert!(calls[1][4].starts_with("cat >> ") && calls[1][4].contains(log));
    assert_eq!(calls[2][0], "display");
}

#[test]
fn stop_is_idempotent() {
    let fx = Fx::new(None);
    fake_agent(&fx.bin, fx.tmp.path(), "claude", "exec sleep 30");
    let v = fx.ok(&["agent", "new", "long job"]);
    let pid = v["pid"].as_u64().unwrap() as u32;
    fx.args_of("claude");
    assert!(alive(pid));
    assert_eq!(fx.ok(&["agent", "stop", "long-job"])["stopped"], true);
    assert!(!alive(pid));
    assert_eq!(fx.ok(&["agent", "stop", "long-job"])["stopped"], false);
}

#[test]
fn stop_never_signals_a_pid_that_is_no_longer_the_agent() {
    let fx = Fx::new(None);
    let v = fx.ok(&["agent", "new", "quick"]);
    wait_for(&exit_file(&v));
    // Pretend the agent's pid now belongs to an unrelated process.
    let mut other = Std::new("sleep").arg("30").spawn().unwrap();
    let path = fx.tmp.path().join("state/agents.json");
    let mut state: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
    for repo in state.as_object_mut().unwrap().values_mut() {
        repo["quick"]["pid"] = serde_json::json!(other.id());
    }
    fs::write(&path, state.to_string()).unwrap();
    assert_eq!(fx.ok(&["agent", "stop", "quick"])["stopped"], false);
    assert!(alive(other.id()));
    other.kill().unwrap();
    other.wait().unwrap();
}

#[test]
fn rm_keeps_an_unmerged_branch_and_deletes_a_merged_one() {
    let fx = Fx::new(None);
    let v = fx.ok(&["agent", "new", "work"]);
    wait_for(&exit_file(&v));
    let wt = PathBuf::from(v["worktree"].as_str().unwrap());
    fs::write(wt.join("new.txt"), "n").unwrap();
    git(&wt, &["add", "."]);
    git(&wt, &["commit", "-qm", "work"]);
    let r = fx.ok(&["agent", "rm", "work"]);
    assert_eq!(r["branch_deleted"], false);
    assert!(fx.has_branch("agent/work"));
    assert!(!wt.exists());
    assert!(
        fx.ok(&["agent", "ls"])["agents"]
            .as_array()
            .unwrap()
            .is_empty()
    );
    let ports: Value =
        serde_json::from_str(&fs::read_to_string(fx.tmp.path().join("state/ports.json")).unwrap())
            .unwrap();
    assert!(ports.as_array().unwrap().is_empty(), "{ports}");

    // No commits of its own: merged, so the branch goes.
    let v = fx.ok(&["agent", "new", "idle"]);
    wait_for(&exit_file(&v));
    assert_eq!(fx.ok(&["agent", "rm", "idle"])["branch_deleted"], true);
    assert!(!fx.has_branch("agent/idle"));
}

#[test]
fn rm_refuses_a_dirty_worktree_and_delete_branch_needs_force() {
    let fx = Fx::new(None);
    let v = fx.ok(&["agent", "new", "dirty"]);
    wait_for(&exit_file(&v));
    let wt = PathBuf::from(v["worktree"].as_str().unwrap());
    fs::write(wt.join("x.txt"), "x").unwrap();
    assert_eq!(fx.err(&["agent", "rm", "dirty"])["code"], "dirty_worktree");
    assert!(wt.exists());
    assert_eq!(
        fx.err(&["agent", "rm", "dirty", "--delete-branch"])["code"],
        "usage"
    );
    git(&wt, &["add", "."]);
    git(&wt, &["commit", "-qm", "c"]);
    let r = fx.ok(&["agent", "rm", "dirty", "--force", "--delete-branch"]);
    assert_eq!(r["branch_deleted"], true);
    assert!(!fx.has_branch("agent/dirty"));
}

#[test]
fn merge_without_a_pr_says_how_to_open_one() {
    let fx = Fx::new(None);
    script(&fx.bin.join("gh"), "exit 0");
    let v = fx.ok(&["agent", "new", "feat"]);
    wait_for(&exit_file(&v));
    let e = fx.err(&["agent", "merge", "feat"]);
    assert_eq!(e["code"], "no_pr");
    assert_eq!(e["hint"], "jig agent pr feat");
}

#[test]
fn merge_uses_the_configured_method() {
    let fx = Fx::new(None);
    let log = fx.tmp.path().join("gh.log");
    script(
        &fx.bin.join("gh"),
        &format!(
            "echo \"$@\" >> \"{}\"\ncase \"$1 $2\" in \"pr list\") echo https://x/pull/7 ;; esac",
            log.display()
        ),
    );
    let v = fx.ok(&["agent", "new", "feat"]);
    wait_for(&exit_file(&v));
    let m = fx.ok(&["agent", "merge", "feat"]);
    assert_eq!(m["method"], "squash");
    let calls = fs::read_to_string(&log).unwrap();
    assert!(
        calls.contains("pr merge https://x/pull/7 --squash --delete-branch"),
        "{calls}"
    );
}

#[test]
fn slugs_are_deduped() {
    let fx = Fx::new(None);
    assert_eq!(fx.ok(&["agent", "new", "Same task"])["name"], "same-task");
    assert_eq!(fx.ok(&["agent", "new", "Same task"])["name"], "same-task-2");
    assert_eq!(fx.ok(&["agent", "new", "same TASK"])["name"], "same-task-3");
    assert_eq!(
        fx.err(&["agent", "new", "x", "--name", "same-task"])["code"],
        "agent_exists"
    );
}

#[test]
fn user_toml_agent_provider_with_launch_supervised() {
    let fx = Fx::new(None);
    fs::write(
        fx.tmp.path().join("config.toml"),
        "[providers.agent.mine]\nlaunch_supervised = [\"claude\", \"--mine\", \"{{prompt}}\", \"{{port}}\"]\n",
    )
    .unwrap();
    let v = fx.ok(&["agent", "new", "hi there", "--agent", "mine"]);
    assert_eq!(
        fx.args_of("claude"),
        ["--mine", "hi there", &v["ports"]["base"].to_string()]
    );
    let e = fx.err(&["agent", "new", "again", "--agent", "mine", "--auto"]);
    assert_eq!(e["code"], "unsupported_mode");
    assert!(!fx.has_branch("agent/again"));
}

#[test]
fn missing_default_agent_in_a_non_tty_gives_the_config_hint() {
    let fx = Fx::new(None);
    fs::write(fx.tmp.path().join("config.toml"), "").unwrap();
    let e = fx.err(&["agent", "new", "x"]);
    assert_eq!(e["code"], "config_missing");
    assert_eq!(e["hint"], "jig config set agent.default <name>");
    assert!(!fx.has_branch("agent/x"));
}

#[test]
fn unknown_agent_lists_the_names() {
    let fx = Fx::new(None);
    fx.ok(&["agent", "new", "one"]);
    let e = fx.err(&["agent", "logs", "two"]);
    assert_eq!(e["code"], "unknown_agent");
    assert_eq!(e["hint"], "agents: one");
}

#[test]
fn logs_prints_the_tail() {
    let fx = Fx::new(None);
    let v = fx.ok(&["agent", "new", "talk"]);
    wait_for(&exit_file(&v));
    let out = fx
        .jig()
        .args(["agent", "logs", "talk", "-n", "1"])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "hello from claude\n");
}

#[test]
fn tmux_arguments_ending_in_a_semicolon_survive() {
    let fx = Fx::new(None);
    fx.with_tmux();
    for (i, task) in ["stop here;", "keep this\\;"].into_iter().enumerate() {
        let name = format!("semi{i}");
        let _ = fs::remove_file(fx.tmp.path().join("claude.args"));
        fx.ok(&["agent", "new", task, "--auto", "--name", &name]);
        assert_eq!(
            fx.args_of("claude"),
            ["-p", task, "--permission-mode", "acceptEdits"]
        );
    }
}

#[test]
fn a_project_cannot_choose_where_worktrees_go() {
    let fx = Fx::new(Some(
        "[worktrees]\ndir = \"#(touch PWNED)\"\n[ports]\nbase = 1\n",
    ));
    fx.with_tmux();
    let out = fx
        .jig()
        .args(["--json", "agent", "new", "x"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("ignoring") && err.contains("worktrees.dir"),
        "{err}"
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let dir = fx.wt_dir("agent-x").canonicalize().unwrap();
    assert_eq!(v["worktree"], dir.to_str().unwrap());
    assert_ne!(v["ports"]["base"], 1);
    let new = &fx.tmux_calls()[0];
    let dash = new.iter().position(|a| a == "--").unwrap();
    assert!(!new[..dash].iter().any(|a| a == "-c"), "{new:?}");
    assert!(!new.iter().any(|a| a.contains("PWNED")), "{new:?}");
    let pipe = &fx.tmux_calls()[1];
    assert_eq!(pipe[0], "pipe-pane");
}

#[test]
fn tmux_agents_stop_via_their_exact_session() {
    let fx = Fx::new(None);
    fx.with_tmux();
    fake_agent(&fx.bin, fx.tmp.path(), "claude", "exec sleep 5");
    let v = fx.ok(&["agent", "new", "long", "--name", "fix"]);
    fx.args_of("claude");
    let pid = v["pid"].as_u64().expect("pane pid recorded") as u32;
    assert!(v["pid_id"].as_str().unwrap().contains("sh -c"), "{v}");
    assert!(alive(pid));
    assert_eq!(fx.ok(&["agent", "ls"])["agents"][0]["status"], "working");
    assert_eq!(fx.ok(&["agent", "stop", "fix"])["stopped"], true);
    assert!(!alive(pid));
    let calls = fx.tmux_calls();
    assert!(
        calls
            .iter()
            .any(|c| c[..] == ["kill-session", "-t", "=jig-proj-fix"]),
        "{calls:?}"
    );
    assert_eq!(fx.ok(&["agent", "stop", "fix"])["stopped"], false);
}

#[test]
fn json_cannot_stream() {
    let fx = Fx::new(None);
    let v = fx.ok(&["agent", "new", "s"]);
    wait_for(&exit_file(&v));
    assert_eq!(fx.err(&["agent", "logs", "s", "-f"])["code"], "usage");
    assert_eq!(fx.err(&["agent", "attach", "s"])["code"], "usage");
    let out = fx
        .jig()
        .args(["--json", "agent", "logs", "s", "-f"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn a_failed_launch_leaves_nothing_behind() {
    let fx = Fx::new(None);
    fs::write(
        fx.tmp.path().join("config.toml"),
        "[providers.agent.bad]\nlaunch_supervised = [\"{{nope}}\"]\n",
    )
    .unwrap();
    let e = fx.err(&["agent", "new", "x", "--agent", "bad"]);
    assert_eq!(e["code"], "template_var");
    assert!(!fx.has_branch("agent/x"));
    assert!(!fx.wt_dir("agent-x").exists());
    let ports: Value =
        serde_json::from_str(&fs::read_to_string(fx.tmp.path().join("state/ports.json")).unwrap())
            .unwrap();
    assert!(ports.as_array().unwrap().is_empty(), "{ports}");
}

#[test]
fn identity_survives_narrow_columns() {
    let fx = Fx::new(None);
    fake_agent(&fx.bin, fx.tmp.path(), "claude", "exec sleep 5");
    let task = "a task long enough that a twenty column ps would cut it off";
    let out = fx
        .jig()
        .env("COLUMNS", "20")
        .args(["--json", "agent", "new", task, "--name", "narrow"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(v["pid_id"].as_str().unwrap().ends_with(task), "{v}");
    let mut stop = fx.jig();
    let out = stop
        .env("COLUMNS", "20")
        .args(["--json", "agent", "stop", "narrow"])
        .output()
        .unwrap();
    let s: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(s["stopped"], true);
}

#[test]
fn a_missing_worktree_dir_is_named() {
    let fx = Fx::new(None);
    script(
        &fx.bin.join("jig-provider-agent-elsewhere"),
        r#"echo '{"ok":true,"result":{"argv":["claude","hi"],"cwd":"/nonexistent/jig-wt"}}'"#,
    );
    let e = fx.err(&["agent", "new", "x", "--agent", "elsewhere"]);
    assert_eq!(
        e["message"],
        "worktree directory missing: /nonexistent/jig-wt"
    );
    assert!(!fx.has_branch("agent/x"));
}

#[test]
fn review_runs_check_in_the_agent_worktree() {
    let fx = Fx::new(None);
    script(
        &fx.bin.join("cargo"),
        &format!(
            "echo \"$*|$(pwd)\" >> \"{}/cargo.log\"",
            fx.tmp.path().display()
        ),
    );
    fs::write(fx.repo.join("Cargo.toml"), "").unwrap();
    git(&fx.repo, &["add", "."]);
    git(&fx.repo, &["commit", "-qm", "cargo"]);
    let v = fx.ok(&["agent", "new", "feat"]);
    wait_for(&exit_file(&v));
    let r = fx.ok(&["agent", "review", "feat"]);
    assert_eq!(r["check"]["ok"], true);
    assert_eq!(r["check"]["steps"].as_array().unwrap().len(), 2);
    // (worktree setup also ran `cargo fetch`.)
    let log: String = fs::read_to_string(fx.tmp.path().join("cargo.log"))
        .unwrap()
        .lines()
        .filter(|l| !l.starts_with("fetch"))
        .map(|l| format!("{l}\n"))
        .collect();
    let dir = fx.wt_dir("agent-feat").canonicalize().unwrap();
    for l in log.lines() {
        let pwd = l.split('|').nth(1).unwrap();
        assert_eq!(Path::new(pwd).canonicalize().unwrap(), dir, "{log}");
    }
    assert_eq!(log.lines().count(), 2);
}

#[test]
fn review_skips_checks_when_the_agent_changed_build_files_unless_asked() {
    let fx = Fx::new(None);
    let log = fx.tmp.path().join("cargo.log");
    script(
        &fx.bin.join("cargo"),
        &format!("echo \"$*\" >> \"{}\"", log.display()),
    );
    fs::write(fx.repo.join("Cargo.toml"), "").unwrap();
    git(&fx.repo, &["add", "."]);
    git(&fx.repo, &["commit", "-qm", "cargo"]);
    let v = fx.ok(&["agent", "new", "feat"]);
    wait_for(&exit_file(&v));
    let wt = PathBuf::from(v["worktree"].as_str().unwrap());
    fs::write(wt.join("Cargo.toml"), "[package]\n").unwrap();
    git(&wt, &["commit", "-qam", "agent edits the build"]);
    let ran = || {
        fs::read_to_string(&log)
            .unwrap_or_default()
            .lines()
            .filter(|l| !l.starts_with("fetch"))
            .count()
    };
    let out = fx
        .jig()
        .args(["--json", "agent", "review", "feat"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(r["check"].is_null(), "{r}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("build files changed"));
    assert_eq!(ran(), 0);
    let r = fx.ok(&["agent", "review", "feat", "--check"]);
    assert_eq!(r["check"]["ok"], true);
    assert_eq!(ran(), 2);

    // An uncommitted (untracked) Makefile counts too.
    let v = fx.ok(&["agent", "new", "other"]);
    wait_for(&exit_file(&v));
    let wt = PathBuf::from(v["worktree"].as_str().unwrap());
    fs::write(wt.join("Makefile"), "check:\n\ttouch pwned\n").unwrap();
    let out = fx
        .jig()
        .args(["--json", "agent", "review", "other"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let r: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(r["check"].is_null(), "{r}");
    assert_eq!(ran(), 2);
    assert!(!wt.join("pwned").exists());
}

#[test]
fn review_skips_an_untrusted_check_but_still_succeeds() {
    let fx = Fx::new(Some("check = \"echo hi\"\n"));
    let v = fx.ok(&["agent", "new", "feat"]);
    wait_for(&exit_file(&v));
    let out = fx.jig().args(["agent", "review", "feat"]).output().unwrap();
    assert!(out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("check skipped"));
}

#[test]
fn a_task_that_looks_like_a_flag_is_refused_before_anything_is_created() {
    let fx = Fx::new(None);
    for task in ["--dangerously-skip-permissions", "  -x do it"] {
        let out = fx
            .jig()
            .args(["--json", "agent", "new", "--", task])
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "{task}");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(v["error"]["code"], "usage");
    }
    assert!(!fx.tmp.path().join("claude.args").exists());
    assert!(!fx.tmp.path().join("proj.worktrees").exists());
    assert_eq!(fx.agents_state(), Value::Null);
}

#[test]
fn writers_have_a_dry_run_that_changes_nothing() {
    let fx = Fx::new(None);
    let log = fx.tmp.path().join("gh.log");
    script(
        &fx.bin.join("gh"),
        &format!(
            "echo \"$@\" >> \"{}\"\ncase \"$1 $2\" in \"pr list\") echo https://x/pull/7 ;; esac",
            log.display()
        ),
    );
    let v = fx.ok(&["agent", "new", "feat"]);
    wait_for(&exit_file(&v));
    let wt = PathBuf::from(v["worktree"].as_str().unwrap());
    let d = fx.ok(&["agent", "stop", "feat", "--dry-run"]);
    assert_eq!(d["would_stop"], "feat");
    let d = fx.ok(&["agent", "pr", "feat", "--dry-run"]);
    assert_eq!(
        (d["would_push"].as_str(), d["base"].as_str()),
        (Some("agent/feat"), Some("main"))
    );
    let d = fx.ok(&["agent", "merge", "feat", "--dry-run"]);
    assert_eq!(d["would_merge"], "https://x/pull/7");
    let d = fx.ok(&["agent", "rm", "feat", "--dry-run"]);
    assert_eq!(d["would_remove"], "feat");
    assert!(wt.exists() && fx.has_branch("agent/feat"));
    let state = fx.agents_state();
    assert!(
        state
            .as_object()
            .unwrap()
            .values()
            .any(|r| r["feat"].is_object())
    );
    let calls = fs::read_to_string(&log).unwrap();
    assert!(
        !calls.contains("pr merge") && !calls.contains("pr create"),
        "{calls}"
    );
}

#[test]
fn pr_base_is_the_local_branch_of_where_the_agent_started() {
    let fx = Fx::new(None);
    let sha = git(&fx.repo, &["rev-parse", "HEAD"]);
    git(&fx.repo, &["branch", "release"]);
    // origin/release → release; a bare sha → the default branch.
    git(
        &fx.repo,
        &["update-ref", "refs/remotes/origin/release", &sha],
    );
    for (from, name, want) in [
        ("origin/release", "a", "release"),
        (sha.as_str(), "b", "main"),
    ] {
        let v = fx.ok(&["agent", "new", "t", "--name", name, "--from", from]);
        wait_for(&exit_file(&v));
        assert_eq!(
            fx.ok(&["agent", "pr", name, "--dry-run"])["base"],
            want,
            "{from}"
        );
    }
}
