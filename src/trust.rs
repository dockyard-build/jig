//! Trust for project-defined commands: a cloned repo's jig.toml may only run code you've approved.

use std::collections::BTreeMap;
use std::io::{BufRead, Write};

use anyhow::{Context, Result};
use sha2::{Digest, Sha256};

use crate::brand;
use crate::output::{Ctx, JigError, hint};
use crate::paths::Project;
use crate::state;

/// Top-level keys of the project file whose contents can execute.
pub const COMMAND_KEYS: &[&str] = &[
    "run",
    "check",
    "build",
    "test",
    "worktree",
    "providers",
    "hooks",
];

const STORE: &str = "trust";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrustStatus {
    NotNeeded,
    Trusted,
    Untrusted { commands: Vec<String> },
    Changed { commands: Vec<String> },
}

fn command_table(project_toml: &toml::Table) -> toml::Table {
    COMMAND_KEYS
        .iter()
        .filter_map(|k| project_toml.get(*k).map(|v| (k.to_string(), v.clone())))
        .collect()
}

/// sha256 hex of the canonical JSON of the command-bearing entries; empty when there are none.
pub fn fingerprint(project_toml: &toml::Table) -> String {
    let t = command_table(project_toml);
    if t.is_empty() {
        return String::new();
    }
    // Canonical because the input is key-sorted: toml::Table is a BTreeMap (toml's
    // preserve_order is off). serde_json keeps insertion order under preserve_order, so it
    // serialises the keys in that same sorted order.
    sha_hex(&serde_json::to_string(&t).expect("toml table serialises to JSON"))
}

fn sha_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Fingerprint of anything else jig asks approval for (a template's commands, a shared
/// provider). Callers build `v` the same way each time, so its key order is stable.
pub fn fingerprint_of(v: &serde_json::Value) -> String {
    sha_hex(&v.to_string())
}

/// Whether `fp` is what was approved under `key` (e.g. `template:<source>`).
pub fn approved(key: &str, fp: &str) -> Result<bool> {
    let m: BTreeMap<String, String> = state::read(STORE)?;
    Ok(m.get(key).is_some_and(|s| s == fp))
}

/// Ask before running commands from somewhere else (a remote template, a shared provider),
/// unless `fp` is what was approved under `key`. `show` prints what would run. `--yes`
/// approves; without a terminal it fails with `untrusted` (and `hint`). False when declined.
pub fn ask(
    ctx: &Ctx,
    key: &str,
    fp: &str,
    what: &str,
    hint: &str,
    show: impl FnOnce(),
) -> Result<bool> {
    if approved(key, fp)? {
        return Ok(true);
    }
    if !ctx.json || ctx.interactive {
        show();
    }
    if !ctx.yes && !ctx.interactive {
        return Err(JigError::new(
            "untrusted",
            format!("{what} runs commands you haven't approved"),
        )
        .with_hint(hint)
        .into());
    }
    if !crate::output::confirm(ctx, "Run these commands")? {
        return Ok(false);
    }
    approve(key, fp)?;
    Ok(true)
}

/// Forget the approval under `key`; true if there was one.
pub fn forget(key: &str) -> Result<bool> {
    state::update(STORE, |m: &mut BTreeMap<String, String>| {
        Ok(m.remove(key).is_some())
    })
}

/// Record `fp` as approved under `key`.
pub fn approve(key: &str, fp: &str) -> Result<()> {
    state::update(STORE, |m: &mut BTreeMap<String, String>| {
        m.insert(key.to_string(), fp.to_string());
        Ok(())
    })
}

/// Each command-bearing key with its value, rendered as TOML.
pub fn command_lines(project_toml: &toml::Table) -> Vec<String> {
    command_table(project_toml)
        .into_iter()
        .map(|(k, v)| {
            let one: toml::Table = [(k, v)].into_iter().collect();
            toml::to_string(&one)
                .unwrap_or_default()
                .trim_end()
                .to_string()
        })
        .collect()
}

pub fn load_toml(project: &Project) -> Result<toml::Table> {
    let Some(path) = &project.config else {
        return Ok(toml::Table::new());
    };
    let s = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))
}

/// Where a project's trust is recorded: its repo (shared by every worktree) plus the project
/// file's path inside the repo, so subprojects with their own jig.toml are trusted separately.
/// The repo's root project file keeps the bare repo key, which is what older entries used.
pub fn key(project: &Project) -> String {
    let base = project.trust_key();
    let rel = match (&project.config, &project.git_root) {
        (Some(f), Some(g)) => f.strip_prefix(g).ok().map(|r| r.to_path_buf()),
        _ => None,
    };
    match rel {
        Some(r) if r != std::path::Path::new(brand::PROJECT_FILE) => {
            format!("{base}#{}", r.to_string_lossy())
        }
        _ => base,
    }
}

fn stored(project: &Project) -> Result<Option<String>> {
    let mut m: BTreeMap<String, String> = state::read(STORE)?;
    Ok(m.remove(&key(project)))
}

pub fn status(project: &Project) -> Result<TrustStatus> {
    status_of(project, &load_toml(project)?)
}

/// Status of an already-loaded table, so callers act on exactly what they showed.
pub fn status_of(project: &Project, t: &toml::Table) -> Result<TrustStatus> {
    let fp = fingerprint(t);
    if fp.is_empty() {
        return Ok(TrustStatus::NotNeeded);
    }
    Ok(match stored(project)? {
        Some(s) if s == fp => TrustStatus::Trusted,
        Some(_) => TrustStatus::Changed {
            commands: command_lines(t),
        },
        None => TrustStatus::Untrusted {
            commands: command_lines(t),
        },
    })
}

/// Record the commands in `t` (the table that was shown) as trusted.
pub fn record(project: &Project, t: &toml::Table) -> Result<()> {
    let fp = fingerprint(t);
    state::update(STORE, |m: &mut BTreeMap<String, String>| {
        m.insert(key(project), fp);
        Ok(())
    })
}

/// Forget trust for the project; true if there was something to forget.
pub fn revoke(project: &Project) -> Result<bool> {
    state::update(STORE, |m: &mut BTreeMap<String, String>| {
        Ok(m.remove(&key(project)).is_some())
    })
}

pub fn untrusted_error() -> anyhow::Error {
    hint(
        JigError::new(
            "untrusted",
            format!(
                "{} defines commands you haven't trusted",
                brand::PROJECT_FILE
            ),
        )
        .into(),
        format!(
            "review them with `{b} trust --show`, then run `{b} trust` or `{b} trust --yes`",
            b = brand::BIN
        ),
    )
}

/// Ask on stderr; true on yes.
pub fn confirm(commands: &[String], input: &mut impl BufRead) -> Result<bool> {
    eprintln!("{} defines these commands:\n", brand::PROJECT_FILE);
    for c in commands {
        eprintln!("{c}\n");
    }
    eprint!("Trust these commands? [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

/// Gate for anything that runs project-defined commands.
pub fn require(ctx: &Ctx, project: &Project) -> Result<()> {
    require_loaded(ctx, project, &load_toml(project)?)
}

/// [`require`] for a table the caller already loaded.
pub fn require_loaded(ctx: &Ctx, project: &Project, t: &toml::Table) -> Result<()> {
    // Never touch stdin unless asking: under `jig mcp` it is the protocol channel, and its
    // reader holds the stdin lock.
    if !ctx.interactive {
        return require_table(ctx, project, t, &mut std::io::empty());
    }
    require_table(ctx, project, t, &mut std::io::stdin().lock())
}

pub fn require_with(ctx: &Ctx, project: &Project, input: &mut impl BufRead) -> Result<()> {
    require_table(ctx, project, &load_toml(project)?, input)
}

/// [`require_with`] for a table the caller already loaded.
pub fn require_table(
    ctx: &Ctx,
    project: &Project,
    t: &toml::Table,
    input: &mut impl BufRead,
) -> Result<()> {
    match status_of(project, t)? {
        TrustStatus::NotNeeded | TrustStatus::Trusted => Ok(()),
        TrustStatus::Untrusted { commands } | TrustStatus::Changed { commands } => {
            if !ctx.interactive || !confirm(&commands, input)? {
                return Err(untrusted_error());
            }
            record(project, t)
        }
    }
}
