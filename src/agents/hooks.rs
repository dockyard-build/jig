//! Installing jig into coding agents: hooks that route worktree creation and removal through
//! `jig hook <event>` and remind agents to clean up, plus a skill that says how to use jig.
//!
//! claude: a self-loading plugin folder at `~/.claude/skills/jig/` (checked with
//! `claude plugin validate` when that binary exists), else the handlers merged into
//! `~/.claude/settings.json` with the skill beside them. codex: `~/.agents/skills/jig/SKILL.md`
//! and handlers merged into `$CODEX_HOME/hooks.json` (default `~/.codex`).

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, anyhow};
use serde::Serialize;
use serde_json::{Value, json};

use crate::{brand, guard};

pub const SKILL: &str = include_str!("skill.md");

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
}

/// What install or uninstall did (or, with `dry_run`, would do).
#[derive(Debug, Serialize)]
pub struct Change {
    pub agent: &'static str,
    /// "plugin", "settings" or "hooks.json".
    pub method: &'static str,
    pub files: Vec<PathBuf>,
    /// `claude plugin validate` said yes/no; None when it wasn't run.
    pub validated: Option<bool>,
    pub note: Option<String>,
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub agent: &'static str,
    pub installed: bool,
    pub method: Option<&'static str>,
    pub files: Vec<PathBuf>,
}

fn home() -> Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| anyhow!("can't find your home directory"))
}

fn plugin_dir() -> Result<PathBuf> {
    Ok(home()?.join(".claude/skills").join(brand::DIR))
}

fn settings_file() -> Result<PathBuf> {
    Ok(home()?.join(".claude/settings.json"))
}

fn codex_hooks() -> Result<PathBuf> {
    let dir = match std::env::var_os("CODEX_HOME") {
        Some(d) => PathBuf::from(d),
        None => home()?.join(".codex"),
    };
    Ok(dir.join("hooks.json"))
}

fn codex_skill() -> Result<PathBuf> {
    Ok(home()?
        .join(".agents/skills")
        .join(brand::DIR)
        .join("SKILL.md"))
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

/// `{"hooks": {Event: [{"hooks": [{type, command, timeout}]}]}}` for the agent's events.
fn handlers(exe: &Path, agent: Agent) -> Result<Value> {
    let mut hooks = serde_json::Map::new();
    for (event, arg, timeout) in agent.events() {
        hooks.insert(
            (*event).into(),
            json!([{"hooks": [{"type": "command", "command": command(exe, arg, agent)?,
                "timeout": timeout}]}]),
        );
    }
    Ok(json!({ "hooks": hooks }))
}

/// The plugin folder's files, relative to it.
fn plugin_files(exe: &Path) -> Result<Vec<(PathBuf, String)>> {
    let manifest = json!({
        "name": brand::DIR,
        "description": "Route agent worktrees through jig and remind agents to clean up",
        "version": env!("CARGO_PKG_VERSION"),
        "license": env!("CARGO_PKG_LICENSE"),
    });
    Ok(vec![
        (
            ".claude-plugin/plugin.json".into(),
            serde_json::to_string_pretty(&manifest)? + "\n",
        ),
        (
            "hooks/hooks.json".into(),
            serde_json::to_string_pretty(&handlers(exe, Agent::Claude)?)? + "\n",
        ),
        (
            format!("skills/{}/SKILL.md", brand::DIR).into(),
            SKILL.into(),
        ),
    ])
}

fn write(path: &Path, body: &str) -> Result<()> {
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    fs::write(path, body).with_context(|| format!("writing {}", path.display()))
}

/// Remove `file` if it exists, then every directory above it up to and including `top` that is
/// left empty.
fn remove_file(file: &Path, top: &Path) -> Result<bool> {
    let existed = file.exists();
    if existed {
        fs::remove_file(file).with_context(|| format!("removing {}", file.display()))?;
    }
    for d in file.ancestors().skip(1) {
        if !d.starts_with(top) || fs::remove_dir(d).is_err() {
            break;
        }
    }
    Ok(existed)
}

fn read_json(path: &Path) -> Result<Option<Value>> {
    match fs::read_to_string(path) {
        Ok(s) => serde_json::from_str(&s).map(Some).with_context(|| {
            format!(
                "{} is not valid JSON; fix it and run this again",
                path.display()
            )
        }),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Drop our handlers (and groups and events left empty) from a `{"hooks": ...}` document.
fn strip(v: &mut Value, agent: Agent) {
    let Some(hooks) = v.get_mut("hooks").and_then(Value::as_object_mut) else {
        return;
    };
    for groups in hooks.values_mut() {
        let Some(groups) = groups.as_array_mut() else {
            continue;
        };
        for g in groups.iter_mut() {
            if let Some(hs) = g.get_mut("hooks").and_then(Value::as_array_mut) {
                hs.retain(|h| !h["command"].as_str().is_some_and(|c| ours(c, agent)));
            }
        }
        groups.retain(|g| g["hooks"].as_array().is_none_or(|hs| !hs.is_empty()));
    }
    hooks.retain(|_, g| g.as_array().is_none_or(|a| !a.is_empty()));
    if hooks.is_empty()
        && let Some(o) = v.as_object_mut()
    {
        o.remove("hooks");
    }
}

/// Rewrite the hooks file with ours replaced (`add`) or removed. Strict JSON in and out; the
/// previous contents go to `<file>.bak`. Whether anything changed.
fn edit_hooks_file(path: &Path, agent: Agent, add: Option<&Path>, dry_run: bool) -> Result<bool> {
    let before = read_json(path)?;
    if before.is_none() && add.is_none() {
        return Ok(false);
    }
    let mut v = before.clone().unwrap_or_else(|| json!({}));
    if !v.is_object() || v.get("hooks").is_some_and(|h| !h.is_object()) {
        return Err(anyhow!(
            "{} doesn't look like a settings/hooks file (expected an object with a `hooks` object)",
            path.display()
        ));
    }
    strip(&mut v, agent);
    if let Some(exe) = add {
        let ours = handlers(exe, agent)?;
        let hooks = v
            .as_object_mut()
            .expect("checked above")
            .entry("hooks")
            .or_insert_with(|| json!({}))
            .as_object_mut()
            .expect("checked above");
        for (event, groups) in ours["hooks"].as_object().expect("built above") {
            let slot = hooks.entry(event.clone()).or_insert_with(|| json!([]));
            let Some(list) = slot.as_array_mut() else {
                return Err(anyhow!("{}: hooks.{event} is not a list", path.display()));
            };
            list.extend(groups.as_array().expect("built above").iter().cloned());
        }
    }
    if before.as_ref() == Some(&v) {
        return Ok(false);
    }
    if !dry_run {
        if let Some(old) = &before {
            write(
                &path.with_extension("json.bak"),
                &(serde_json::to_string_pretty(old)? + "\n"),
            )?;
        }
        write(path, &(serde_json::to_string_pretty(&v)? + "\n"))?;
    }
    Ok(true)
}

/// Ask `claude plugin validate` about the plugin, built in a scratch dir. None when there is no
/// `claude` to ask.
fn validate(files: &[(PathBuf, String)]) -> Result<(Option<bool>, Option<String>)> {
    let tmp = std::env::temp_dir().join(format!("{}-plugin-{}", brand::DIR, std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    for (rel, body) in files {
        write(&tmp.join(rel), body)?;
    }
    let out = Command::new("claude")
        .args(["plugin", "validate"])
        .arg(&tmp)
        .output();
    let _ = fs::remove_dir_all(&tmp);
    Ok(match out {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (None, None),
        Err(e) => (Some(false), Some(format!("claude plugin validate: {e}"))),
        Ok(o) if o.status.success() => (Some(true), None),
        Ok(o) => (
            Some(false),
            Some(format!(
                "claude plugin validate rejected the plugin ({}), so the hooks went into settings.json",
                String::from_utf8_lossy(&o.stderr).trim()
            )),
        ),
    })
}

pub fn install(agent: Agent, dry_run: bool) -> Result<Change> {
    let exe = exe()?;
    match agent {
        Agent::Claude => install_claude(&exe, dry_run),
        Agent::Codex => {
            let (hooks, skill) = (codex_hooks()?, codex_skill()?);
            edit_hooks_file(&hooks, agent, Some(&exe), dry_run)?;
            if !dry_run {
                write(&skill, SKILL)?;
            }
            Ok(Change {
                agent: agent.name(),
                method: "hooks.json",
                files: vec![hooks, skill],
                validated: None,
                note: Some(
                    "codex asks you to review and trust new hooks once: run /hooks in codex".into(),
                ),
                dry_run,
            })
        }
    }
}

fn install_claude(exe: &Path, dry_run: bool) -> Result<Change> {
    let dir = plugin_dir()?;
    let settings = settings_file()?;
    let files = plugin_files(exe)?;
    let (validated, note) = if dry_run {
        (None, None)
    } else {
        validate(&files)?
    };
    if validated == Some(false) {
        // Fallback: the skill as a plain skill, the handlers in settings.json.
        if !dry_run {
            for (rel, _) in &files {
                remove_file(&dir.join(rel), &dir)?;
            }
            write(&dir.join("SKILL.md"), SKILL)?;
        }
        edit_hooks_file(&settings, Agent::Claude, Some(exe), dry_run)?;
        return Ok(Change {
            agent: "claude",
            method: "settings",
            files: vec![settings, dir.join("SKILL.md")],
            validated,
            note,
            dry_run,
        });
    }
    if !dry_run {
        for (rel, body) in &files {
            write(&dir.join(rel), body)?;
        }
        // Moving from the fallback: never leave both sets of handlers.
        remove_file(&dir.join("SKILL.md"), &dir)?;
        edit_hooks_file(&settings, Agent::Claude, None, false)?;
    }
    Ok(Change {
        agent: "claude",
        method: "plugin",
        files: files.iter().map(|(rel, _)| dir.join(rel)).collect(),
        validated,
        note: validated
            .is_none()
            .then(|| "no `claude` binary found to validate the plugin with".into()),
        dry_run,
    })
}

pub fn uninstall(agent: Agent, dry_run: bool) -> Result<Change> {
    let mut files = vec![];
    let (method, hooks_file) = match agent {
        Agent::Claude => {
            let dir = plugin_dir()?;
            let rels = [
                ".claude-plugin/plugin.json".to_string(),
                "hooks/hooks.json".into(),
                format!("skills/{}/SKILL.md", brand::DIR),
                "SKILL.md".into(),
            ];
            for rel in rels {
                let f = dir.join(rel);
                if f.exists() && (dry_run || remove_file(&f, &dir)?) {
                    files.push(f);
                }
            }
            ("plugin", settings_file()?)
        }
        Agent::Codex => {
            let skill = codex_skill()?;
            let top = skill.parent().expect("has a parent").to_path_buf();
            if skill.exists() && (dry_run || remove_file(&skill, &top)?) {
                files.push(skill);
            }
            ("hooks.json", codex_hooks()?)
        }
    };
    if edit_hooks_file(&hooks_file, agent, None, dry_run)? {
        files.push(hooks_file);
    }
    Ok(Change {
        agent: agent.name(),
        method,
        files,
        validated: None,
        note: None,
        dry_run,
    })
}

fn has_ours(path: &Path, agent: Agent) -> bool {
    read_json(path).ok().flatten().is_some_and(|v| {
        let mut stripped = v.clone();
        strip(&mut stripped, agent);
        stripped != v
    })
}

pub fn status(agent: Agent) -> Result<Status> {
    let (method, files): (Option<&'static str>, Vec<PathBuf>) = match agent {
        Agent::Claude => {
            let plugin = plugin_dir()?.join("hooks/hooks.json");
            let settings = settings_file()?;
            if has_ours(&plugin, agent) {
                (Some("plugin"), vec![plugin_dir()?])
            } else if has_ours(&settings, agent) {
                (Some("settings"), vec![settings])
            } else {
                (None, vec![])
            }
        }
        Agent::Codex => {
            let hooks = codex_hooks()?;
            if has_ours(&hooks, agent) {
                (Some("hooks.json"), vec![hooks, codex_skill()?])
            } else {
                (None, vec![])
            }
        }
    };
    Ok(Status {
        agent: agent.name(),
        installed: method.is_some(),
        method,
        files,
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
    fn strip_keeps_other_handlers() {
        let mine = json!({"hooks": {"Stop": [{"matcher": "", "hooks": [
            {"type": "command", "command": "say done"}]}]}});
        let mut v = mine.clone();
        let ours = handlers(Path::new("/bin/jig"), Agent::Claude).unwrap();
        for (k, g) in ours["hooks"].as_object().unwrap() {
            let slot = v["hooks"]
                .as_object_mut()
                .unwrap()
                .entry(k.clone())
                .or_insert(json!([]));
            slot.as_array_mut()
                .unwrap()
                .extend(g.as_array().unwrap().clone());
        }
        strip(&mut v, Agent::Claude);
        assert_eq!(v, mine);
    }
}
