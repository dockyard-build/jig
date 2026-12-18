//! Coding agents running in their own worktrees: the state jig keeps about them, their names,
//! and where their logs go. `launch` turns a provider into a command, `runtime` runs and stops
//! it, `status` says how it is doing.

pub mod hooks;
pub mod launch;
pub mod runtime;
pub mod status;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::output::JigError;
use crate::paths::{self, Project};
use crate::{brand, state, worktree};

const STORE: &str = "agents";
const SLUG_MAX: usize = 40;

/// trust_key -> name -> record.
type Registry = BTreeMap<String, BTreeMap<String, Record>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    pub agent: String,
    pub mode: launch::Mode,
    pub branch: String,
    pub worktree: PathBuf,
    /// The tmux session, or None when running detached.
    pub session: Option<String>,
    pub pid: Option<u32>,
    /// `ps` start time + command of `pid` at launch: a pid is only signalled while it matches.
    #[serde(default)]
    pub pid_id: Option<String>,
    pub log: PathBuf,
    /// RFC 3339, UTC.
    pub created_at: String,
    #[serde(default)]
    pub created_unix: u64,
    pub task: String,
    pub from: String,
}

impl Record {
    /// Where the runtime writes the agent's exit code.
    pub fn exit_file(&self) -> PathBuf {
        self.log.with_extension("exit")
    }
}

/// `<state>/agents/<first 12 hex of sha256(trust key)>`: one directory per repo.
pub fn dir(project: &Project) -> Result<PathBuf> {
    let hash: String = Sha256::digest(project.trust_key().as_bytes())
        .iter()
        .take(6)
        .map(|b| format!("{b:02x}"))
        .collect();
    Ok(paths::state_dir()?.join("agents").join(hash))
}

pub fn branch_for(name: &str) -> String {
    format!("agent/{name}")
}

/// A name from free text: lowercase `[a-z0-9-]`, at most 40 characters.
pub fn slug(task: &str) -> String {
    let mut s = String::new();
    for c in task.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_alphanumeric() {
            s.push(c);
        } else if !s.is_empty() && !s.ends_with('-') {
            s.push('-');
        }
    }
    s.truncate(SLUG_MAX);
    let s = s.trim_end_matches('-');
    if s.is_empty() {
        "agent".into()
    } else {
        s.into()
    }
}

pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= SLUG_MAX
        && !name.starts_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// `<bin>-<repo>-<name>`, limited to `[A-Za-z0-9_-]`.
pub fn session_name(project: &Project, name: &str) -> String {
    let root = worktree::main_root(project);
    let repo = root
        .file_name()
        .map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned());
    format!("{}-{repo}-{name}", brand::BIN)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// This project's agents by name.
pub fn all(project: &Project) -> Result<BTreeMap<String, Record>> {
    let mut r: Registry = state::read(STORE)?;
    Ok(r.remove(&project.trust_key()).unwrap_or_default())
}

pub fn get(project: &Project, name: &str) -> Result<Record> {
    let mut all = all(project)?;
    if let Some(r) = all.remove(name) {
        return Ok(r);
    }
    let names: Vec<&str> = all.keys().map(String::as_str).collect();
    let hint = if names.is_empty() {
        format!("no agents yet: `{} agent new \"<task>\"`", brand::BIN)
    } else {
        format!("agents: {}", names.join(", "))
    };
    Err(
        JigError::new("unknown_agent", format!("no agent called `{name}`"))
            .with_hint(hint)
            .into(),
    )
}

pub fn insert(project: &Project, name: &str, rec: &Record) -> Result<()> {
    state::update(STORE, |m: &mut Registry| {
        m.entry(project.trust_key())
            .or_default()
            .insert(name.to_string(), rec.clone());
        Ok(())
    })
}

pub fn remove(project: &Project, name: &str) -> Result<()> {
    state::update(STORE, |m: &mut Registry| {
        if let Some(r) = m.get_mut(&project.trust_key()) {
            r.remove(name);
        }
        Ok(())
    })
}

/// Every agent of every project: (trust key, name, record).
pub fn all_entries() -> Result<Vec<(String, String, Record)>> {
    let r: Registry = state::read(STORE)?;
    Ok(r.into_iter()
        .flat_map(|(k, m)| m.into_iter().map(move |(n, a)| (k.clone(), n, a)))
        .collect())
}

/// Drop one agent's state entry (`sys clean`); nothing is signalled.
pub fn forget(trust_key: &str, name: &str) -> Result<()> {
    state::update(STORE, |m: &mut Registry| {
        if let Some(r) = m.get_mut(trust_key) {
            r.remove(name);
        }
        Ok(())
    })
}

/// The agent whose worktree is `path`, if any (for `wt ls`).
pub fn by_worktree<'a>(
    agents: &'a BTreeMap<String, Record>,
    path: &Path,
) -> Option<(&'a str, &'a Record)> {
    agents
        .iter()
        .find(|(_, r)| r.worktree == path)
        .map(|(n, r)| (n.as_str(), r))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        assert_eq!(slug("Fix the login bug!"), "fix-the-login-bug");
        assert_eq!(slug("  --Ünïcode ok?? "), "n-code-ok");
        assert_eq!(slug("$(rm -rf /)"), "rm-rf");
        assert_eq!(slug("!!!"), "agent");
        let long = slug(&"word ".repeat(20));
        assert!(long.len() <= 40 && !long.ends_with('-'), "{long}");
        assert!(valid_name("fix-2") && !valid_name("Fix") && !valid_name("-x") && !valid_name(""));
    }
}
