//! Installing jig into coding agents: hooks that route worktree creation and removal through
//! `jig hook <event>` and remind agents to clean up, plus a skill that says how to use jig.
//!
//! claude: handlers merged into `~/.claude/settings.json`, skill at `~/.claude/skills/jig/`.
//! codex: handlers merged into `$CODEX_HOME/hooks.json` (default `~/.codex`), skill at
//! `~/.agents/skills/jig/`. Install checks every file before changing any; uninstall removes
//! only our handlers and only a SKILL.md carrying our marker.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{brand, guard};

pub const SKILL: &str = include_str!("skill.md");
/// In [`SKILL`]: a SKILL.md holding this line was written by us and may be replaced or removed.
const MARKER: &str = "<!-- installed by jig";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    Claude,
    Codex,
}

impl Agent {
    pub const ALL: [Agent; 2] = [Agent::Claude, Agent::Codex];

    pub fn name(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
        }
    }

    /// (agent event, `jig hook` event, timeout in seconds).
    fn events(self) -> &'static [(&'static str, &'static str, u64)] {
        match self {
            // Creation runs the dependency install, so it gets the most time.
            Agent::Claude => &[
                ("WorktreeCreate", "worktree-create", 600),
                ("WorktreeRemove", "worktree-remove", 120),
                ("SessionStart", "session-start", 30),
                ("Stop", "stop", 30),
                ("SubagentStop", "stop", 30),
            ],
            Agent::Codex => &[("SessionStart", "session-start", 30), ("Stop", "stop", 30)],
        }
    }

    /// (hooks file, skill file).
    fn files(self) -> Result<(PathBuf, PathBuf)> {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("can't find your home directory"))?;
        Ok(match self {
            Agent::Claude => (
                home.join(".claude/settings.json"),
                home.join(".claude/skills")
                    .join(brand::DIR)
                    .join("SKILL.md"),
            ),
            Agent::Codex => (
                std::env::var_os("CODEX_HOME")
                    .map_or_else(|| home.join(".codex"), PathBuf::from)
                    .join("hooks.json"),
                home.join(".agents/skills")
                    .join(brand::DIR)
                    .join("SKILL.md"),
            ),
        })
    }
}

/// What install or uninstall changed (or, with `dry_run`, would change).
#[derive(Debug, Serialize)]
pub struct Change {
    pub agent: &'static str,
    pub files: Vec<PathBuf>,
    pub note: Option<String>,
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub agent: &'static str,
    /// Our handlers are in the hooks file.
    pub installed: bool,
    /// The hooks file holding our handlers.
    pub hooks: Option<PathBuf>,
    /// Our skill.
    pub skill: Option<PathBuf>,
}

/// jig as the hook command should name it: the PATH entry (e.g. Homebrew's symlink, which
/// survives upgrades) rather than the versioned file behind it.
fn exe() -> Result<PathBuf> {
    Ok(guard::service_exe(
        &std::env::current_exe()?,
        std::env::var_os("PATH").as_deref(),
    ))
}

fn command(exe: &Path, event: &str, agent: Agent) -> Result<String> {
    let exe = exe.to_string_lossy();
    Ok(format!(
        "{} hook {event} --agent {}",
        shlex::try_quote(&exe)?,
        agent.name()
    ))
}

/// A handler this module wrote, whichever jig path it names.
fn ours(cmd: &str, agent: Agent) -> bool {
    shlex::split(cmd).is_some_and(|w| {
        w.len() == 5
            && Path::new(&w[0])
                .file_name()
                .is_some_and(|n| n == brand::BIN)
            && w[1] == "hook"
            && w[3] == "--agent"
            && w[4] == agent.name()
    })
}

fn is_ours(h: &Value, agent: Agent) -> bool {
    h.get("command")
        .and_then(Value::as_str)
        .is_some_and(|c| ours(c, agent))
}

/// Drop our handlers; a group or event is dropped only when removing ours emptied it, and
/// `hooks` only when that emptied it too.
fn strip(v: &mut Value, agent: Agent) {
    let Some(hooks) = v.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    let mut emptied = vec![];
    for (event, groups) in hooks.iter_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };
        let n = groups.len();
        groups.retain_mut(|g| {
            let Some(hs) = g.get_mut("hooks").and_then(Value::as_array_mut) else {
                return true;
            };
            let had = hs.len();
            hs.retain(|h| !is_ours(h, agent));
            !(hs.len() < had && hs.is_empty())
        });
        if groups.len() < n && groups.is_empty() {
            emptied.push(event.clone());
        }
    }
    hooks.retain(|k, _| !emptied.contains(k));
    if !emptied.is_empty()
        && hooks.is_empty()
        && let Some(o) = v.as_object_mut()
    {
        o.shift_remove("hooks");
    }
}

/// `v` with our handlers removed and, with `exe`, added back (once per event, at the end).
/// Refuses a document that isn't an object with an object of lists under `hooks`.
fn merged(path: &Path, mut v: Value, agent: Agent, exe: Option<&Path>) -> Result<Value> {
    let bad = |why: &str| {
        anyhow!(
            "{}: {why}; fix it and run this again (nothing was changed)",
            path.display()
        )
    };
    let Some(top) = v.as_object() else {
        return Err(bad("expected a JSON object"));
    };
    match top.get("hooks") {
        None => {}
        Some(Value::Object(h)) => {
            if h.values().any(|g| !g.is_array()) {
                return Err(bad("every event under `hooks` must be a list"));
            }
        }
        Some(_) => return Err(bad("`hooks` must be an object")),
    }
    strip(&mut v, agent);
    if let Some(exe) = exe {
        let hooks = v
            .as_object_mut()
            .expect("checked above")
            .entry("hooks")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .expect("checked above");
        for (event, arg, timeout) in agent.events() {
            hooks
                .entry(*event)
                .or_insert_with(|| json!([]))
                .as_array_mut()
                .expect("checked above")
                .push(json!({"hooks": [{"type": "command",
                    "command": command(exe, arg, agent)?, "timeout": timeout}]}));
        }
    }
    Ok(v)
}

/// The file's JSON, None when it doesn't exist. Malformed JSON is an error.
fn read_json(path: &Path) -> Result<Option<Value>> {
    match fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).map(Some).with_context(|| {
            format!(
                "{} is not valid JSON; fix it and run this again (nothing was changed)",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn write(path: &Path, body: &str) -> Result<()> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    fs::write(path, body).with_context(|| format!("writing {}", path.display()))
}

/// Replace the hooks file, keeping the previous bytes in `<file>.bak`.
fn write_json(path: &Path, v: &Value) -> Result<()> {
    if path.exists() {
        fs::copy(path, path.with_extension("json.bak"))
            .with_context(|| format!("backing up {}", path.display()))?;
    }
    write(path, &(serde_json::to_string_pretty(v)? + "\n"))
}

/// None: no skill file; Some(true): ours. Any other read error (permissions, not UTF-8) is
/// foreign: never overwritten or removed.
fn skill_is_ours(path: &Path) -> Option<bool> {
    match fs::read_to_string(path) {
        Ok(s) => Some(s.lines().any(|l| l.starts_with(MARKER))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(_) => Some(false),
    }
}

pub fn install(agent: Agent, dry_run: bool) -> Result<Change> {
    let exe = exe()?;
    let (hooks, skill) = agent.files()?;
    // Check everything before changing anything.
    let before = read_json(&hooks)?;
    let after = merged(
        &hooks,
        before.clone().unwrap_or_else(|| json!({})),
        agent,
        Some(&exe),
    )?;
    if skill_is_ours(&skill) == Some(false) {
        return Err(anyhow!(
            "{} exists and wasn't written by {}; move it away and run this again (nothing was changed)",
            skill.display(),
            brand::BIN
        ));
    }
    let mut files = vec![];
    if before.as_ref() != Some(&after) {
        if !dry_run {
            write_json(&hooks, &after)?;
        }
        files.push(hooks);
    }
    if fs::read_to_string(&skill).ok().as_deref() != Some(SKILL) {
        if !dry_run {
            write(&skill, SKILL)?;
        }
        files.push(skill);
    }
    Ok(Change {
        agent: agent.name(),
        files,
        note: (agent == Agent::Codex).then(|| {
            "codex asks you to review and trust new hooks once: run /hooks in codex".into()
        }),
        dry_run,
    })
}

pub fn uninstall(agent: Agent, dry_run: bool) -> Result<Change> {
    let (hooks, skill) = agent.files()?;
    let mut files = vec![];
    if let Some(before) = read_json(&hooks)? {
        let after = merged(&hooks, before.clone(), agent, None)?;
        if after != before {
            if !dry_run {
                write_json(&hooks, &after)?;
            }
            files.push(hooks);
        }
    }
    if skill_is_ours(&skill) == Some(true) {
        if !dry_run {
            fs::remove_file(&skill).with_context(|| format!("removing {}", skill.display()))?;
            // Our directory, if nothing else is in it.
            let _ = fs::remove_dir(skill.parent().expect("has a parent"));
        }
        files.push(skill);
    }
    Ok(Change {
        agent: agent.name(),
        files,
        note: None,
        dry_run,
    })
}

pub fn status(agent: Agent) -> Result<Status> {
    let (hooks, skill) = agent.files()?;
    let has = read_json(&hooks).ok().flatten().is_some_and(|v| {
        let mut s = v.clone();
        strip(&mut s, agent);
        s != v
    });
    Ok(Status {
        agent: agent.name(),
        installed: has,
        hooks: has.then_some(hooks),
        skill: (skill_is_ours(&skill) == Some(true)).then_some(skill),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ours_matches_only_our_commands() {
        let exe = Path::new("/opt/my tools/jig");
        let c = command(exe, "stop", Agent::Claude).unwrap();
        assert!(ours(&c, Agent::Claude));
        assert!(!ours(&c, Agent::Codex));
        assert!(!ours("say done", Agent::Claude));
        assert!(!ours("/bin/other hook stop --agent claude", Agent::Claude));
    }

    #[test]
    fn strip_keeps_other_handlers_and_empty_groups() {
        let p = Path::new("settings.json");
        let mine = json!({"z": 1, "hooks": {
            "Stop": [{"matcher": "", "hooks": [{"type": "command", "command": "say done"}]},
                     {"hooks": []}],
            "Notification": []}, "a": 2});
        let with = merged(p, mine.clone(), Agent::Claude, Some(Path::new("/bin/jig"))).unwrap();
        assert_ne!(with, mine);
        let back = merged(p, with, Agent::Claude, None).unwrap();
        assert_eq!(back, mine);
        // Map equality ignores order, so compare the rendered text.
        assert_eq!(back.to_string(), mine.to_string(), "key order is kept");
    }

    #[test]
    fn unreadable_skill_is_foreign() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("SKILL.md");
        assert_eq!(skill_is_ours(&f), None);
        // Not UTF-8, marker or not: never ours to overwrite or remove.
        fs::write(&f, [MARKER.as_bytes(), b"\n\xff\xfe"].concat()).unwrap();
        assert_eq!(skill_is_ours(&f), Some(false));
        fs::write(&f, format!("{MARKER} -->\n")).unwrap();
        assert_eq!(skill_is_ours(&f), Some(true));
    }

    #[test]
    fn skill_carries_the_marker() {
        assert!(SKILL.lines().any(|l| l.starts_with(MARKER)));
        assert!(SKILL.starts_with("---\nname: jig\ndescription: "));
    }
}
