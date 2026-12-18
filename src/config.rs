//! Layered settings: env var > project `jig.toml` > global config file.
//!
//! Keys that name a program (`editor`, anything ending in `cmd`) never come from the project
//! file, because a cloned repo controls its jig.toml.

use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use toml::{Table, Value};

use crate::brand;
use crate::output::{Ctx, JigError, hint};
use crate::paths::{self, Project};

pub const SCHEMA: &str = include_str!("../schema/config.schema.json");

/// Env vars with the jig prefix that are settings of jig itself, never config keys.
const RESERVED: [&str; 5] = [
    "CONFIG",
    "STATE_DIR",
    "DATA_DIR",
    "LEGACY_CONFIG",
    "CD_FILE",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Flag,
    Env,
    Project,
    Global,
    Default,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    Global,
    Project,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// Full env var name -> value, non-empty jig-prefixed vars only.
    env: BTreeMap<String, String>,
    project: Table,
    global: Table,
}

fn env_snapshot() -> BTreeMap<String, String> {
    std::env::vars()
        .filter(|(k, v)| {
            !v.is_empty()
                && k.strip_prefix(brand::ENV_PREFIX)
                    .is_some_and(|rest| !RESERVED.contains(&rest))
        })
        .collect()
}

fn env_name(key: &str) -> String {
    format!(
        "{}{}",
        brand::ENV_PREFIX,
        key.to_uppercase().replace('.', "_")
    )
}

/// Keys read from the global layer only: ones naming a program to run, and machine-wide
/// placement (where worktrees go, which ports blocks use) a cloned repo must not steer.
fn is_local_only(key: &str) -> bool {
    matches!(
        key,
        "editor"
            | "worktrees.dir"
            | "ports.base"
            | "ports.block_size"
            | "toolchain.provider"
            | "sys.scan_roots"
            | "sys.stale_days"
            | "templates.sources"
            | "secrets.dotenv-file.path"
            | "mcp.allow_writes"
            | "update.check"
    ) || key.starts_with("templates.sources.")
        || key.starts_with("guard.")
        || key.rsplit('.').next() == Some("cmd")
        || (key.starts_with("agent.") && key.rsplit('.').next() == Some("auto"))
}

/// Every leaf key in `t`, dotted.
fn leaf_keys(prefix: &str, t: &Table, out: &mut Vec<String>) {
    for (k, v) in t {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v.as_table() {
            Some(sub) => leaf_keys(&key, sub, out),
            None => out.push(key),
        }
    }
}

fn split_key(key: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.iter().any(|p| p.is_empty()) {
        bail!("invalid key `{key}`");
    }
    Ok(parts)
}

fn read_table(path: &Path) -> Result<Table> {
    match std::fs::read_to_string(path) {
        Ok(s) => s
            .parse()
            .with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Table::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn lookup<'a>(table: &'a Table, key: &str) -> Option<&'a Value> {
    let mut cur = table;
    let mut parts = key.split('.').peekable();
    while let Some(part) = parts.next() {
        let v = cur.get(part)?;
        if parts.peek().is_none() {
            return Some(v);
        }
        cur = v.as_table()?;
    }
    None
}

/// bool/int/float/array literals keep their type; anything else is a string.
fn parse_literal(raw: &str) -> toml_edit::Value {
    match raw.parse::<toml_edit::Value>() {
        Ok(v) if v.is_bool() || v.is_integer() || v.is_float() || v.is_array() => v,
        _ => raw.into(),
    }
}

fn render(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

impl Config {
    pub fn load(project: &Project) -> Result<Config> {
        let global = paths::config_file()?;
        migrate_legacy(&global)?;
        Config::from_parts(global, project.config.clone(), env_snapshot())
    }

    /// Load for the project containing the current directory.
    pub fn load_cwd() -> Result<Config> {
        Config::load(&paths::project(&std::env::current_dir()?)?)
    }

    pub fn from_parts(
        global: PathBuf,
        project: Option<PathBuf>,
        env: BTreeMap<String, String>,
    ) -> Result<Config> {
        let project_table = project
            .as_deref()
            .map(read_table)
            .transpose()?
            .unwrap_or_default();
        let mut keys = vec![];
        leaf_keys("", &project_table, &mut keys);
        keys.retain(|k| is_local_only(k));
        if !keys.is_empty() {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                eprintln!(
                    "warning: ignoring {} in {}: only your global config can set {}",
                    keys.join(", "),
                    brand::PROJECT_FILE,
                    if keys.len() == 1 { "it" } else { "them" }
                );
            });
        }
        Ok(Config {
            env,
            project: project_table,
            global: read_table(&global)?,
        })
    }

    /// Effective value and where it came from. Never use for a program name unless the key is
    /// local-only (this method already skips the project layer for those).
    pub fn get(&self, key: &str) -> Option<(Value, Source)> {
        if let Some(v) = self.env.get(&env_name(key)) {
            return Some((parse_literal(v).into_value(), Source::Env));
        }
        if !is_local_only(key)
            && let Some(v) = lookup(&self.project, key)
        {
            return Some((v.clone(), Source::Project));
        }
        lookup(&self.global, key).map(|v| (v.clone(), Source::Global))
    }

    /// Env and global only: safe for values that name a program.
    pub fn get_global(&self, key: &str) -> Option<Value> {
        match self.env.get(&env_name(key)) {
            Some(v) => Some(parse_literal(v).into_value()),
            None => lookup(&self.global, key).cloned(),
        }
    }

    pub fn get_str(&self, key: &str) -> Option<String> {
        self.get(key).map(|(v, _)| render(&v))
    }

    pub fn get_global_str(&self, key: &str) -> Option<String> {
        self.get_global(key).map(|v| render(&v))
    }

    /// The table at `key` from one layer (e.g. a provider section).
    pub fn table(&self, key: &str, source: Source) -> Option<Table> {
        let root = match source {
            Source::Project => &self.project,
            Source::Global => &self.global,
            _ => return None,
        };
        lookup(root, key)?.as_table().cloned()
    }

    /// Every key present in either file, with its effective value and source.
    pub fn list(&self) -> BTreeMap<String, (Value, Source)> {
        fn flatten(prefix: &str, t: &Table, out: &mut Vec<String>) {
            for (k, v) in t {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                match v {
                    Value::Table(t) => flatten(&key, t, out),
                    _ => out.push(key),
                }
            }
        }
        let mut keys = Vec::new();
        flatten("", &self.global, &mut keys);
        flatten("", &self.project, &mut keys);
        // Limit: env-only keys are not listed (env names can't be mapped back to dotted keys).
        keys.into_iter()
            .filter_map(|k| self.get(&k).map(|v| (k, v)))
            .collect()
    }
}

trait IntoValue {
    fn into_value(self) -> Value;
}

impl IntoValue for toml_edit::Value {
    fn into_value(self) -> Value {
        // Round-trip through a one-key document: toml_edit values already are valid TOML.
        let doc = format!("v = {self}");
        doc.parse::<Table>()
            .ok()
            .and_then(|mut t| t.remove("v"))
            .unwrap_or_else(|| Value::String(self.to_string()))
    }
}

/// If the global file is missing and a pre-rename config exists, copy it over.
fn migrate_legacy(global: &Path) -> Result<()> {
    if !global.exists()
        && let Some(old) = paths::legacy_config_file().filter(|p| p.is_file())
    {
        if let Some(dir) = global.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::copy(&old, global).with_context(|| format!("copying {}", old.display()))?;
        eprintln!(
            "moved config from {} to {}",
            old.display(),
            global.display()
        );
    }
    Ok(())
}

fn scope_path(scope: Scope, project: &Project) -> Result<PathBuf> {
    Ok(match scope {
        Scope::Global => {
            let p = paths::config_file()?;
            migrate_legacy(&p)?;
            p
        }
        Scope::Project => project
            .config
            .clone()
            .unwrap_or_else(|| project.root.join(brand::PROJECT_FILE)),
    })
}

fn load_doc(path: &Path) -> Result<toml_edit::DocumentMut> {
    let text = match std::fs::read_to_string(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    text.parse()
        .with_context(|| format!("parsing {}", path.display()))
}

fn save_doc(path: &Path, doc: &toml_edit::DocumentMut) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, doc.to_string()).with_context(|| format!("writing {}", path.display()))
}

/// Set `key` in the chosen file, keeping its comments and ordering.
pub fn set(scope: Scope, project: &Project, key: &str, value: &str) -> Result<()> {
    if scope == Scope::Project && is_local_only(key) {
        return Err(hint(
            anyhow!(
                "`{key}` is a personal setting and can't be set in a project {}",
                brand::PROJECT_FILE
            ),
            format!(
                "use `{} config set {key} <value>` for the global config",
                brand::BIN
            ),
        ));
    }
    let parts = split_key(key)?;
    let (last, parents) = parts.split_last().expect("at least one part");
    let path = scope_path(scope, project)?;
    let mut doc = load_doc(&path)?;
    let mut cur: &mut dyn toml_edit::TableLike = doc.as_table_mut();
    for part in parents {
        if cur.get(part).is_none() {
            cur.insert(part, toml_edit::table());
        }
        cur = cur
            .get_mut(part)
            .and_then(|i| i.as_table_like_mut())
            .ok_or_else(|| anyhow!("`{part}` is a value, not a table"))?;
    }
    cur.insert(last, toml_edit::Item::Value(parse_literal(value)));
    save_doc(&path, &doc)
}

/// Remove `key` from the chosen file, dropping parent tables left empty. Returns whether it existed.
pub fn unset(scope: Scope, project: &Project, key: &str) -> Result<bool> {
    fn go(t: &mut dyn toml_edit::TableLike, parts: &[&str]) -> bool {
        match parts {
            [last] => t.remove(last).is_some(),
            [first, rest @ ..] => {
                let Some(child) = t.get_mut(first).and_then(|i| i.as_table_like_mut()) else {
                    return false;
                };
                let removed = go(child, rest);
                if child.is_empty() {
                    t.remove(first);
                }
                removed
            }
            [] => false,
        }
    }
    let parts = split_key(key)?;
    let path = scope_path(scope, project)?;
    if !path.exists() {
        return Ok(false);
    }
    let mut doc = load_doc(&path)?;
    let removed = go(doc.as_table_mut(), &parts);
    if removed {
        save_doc(&path, &doc)?;
    }
    Ok(removed)
}

/// Return the value of `key`; if unset, ask (interactive) and save it to `scope`, or error with a hint.
pub fn ensure(
    ctx: &Ctx,
    cfg: &mut Config,
    project: &Project,
    key: &str,
    question: &str,
    options: &[String],
    scope: Scope,
) -> Result<String> {
    if let Some(v) = cfg.get_str(key) {
        return Ok(v);
    }
    let flag = if scope == Scope::Project {
        " --project"
    } else {
        ""
    };
    let missing = || {
        hint(
            JigError::new("config_missing", format!("`{key}` is not set")).into(),
            format!("{} config set{flag} {key} <value>", brand::BIN),
        )
    };
    if !ctx.interactive {
        return Err(missing());
    }
    eprintln!("{question}");
    for (i, o) in options.iter().enumerate() {
        eprintln!("  {}) {o}", i + 1);
    }
    eprint!("> ");
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let answer = line.trim();
    let value = match answer.parse::<usize>() {
        Ok(n) if (1..=options.len()).contains(&n) => options[n - 1].clone(),
        _ => answer.to_string(),
    };
    if value.is_empty() {
        return Err(missing());
    }
    set(scope, project, key, &value)?;
    *cfg = Config::load(project)?;
    Ok(value)
}

/// Editor command: config `editor` (global only), `$VISUAL`, `$EDITOR`, else `default`.
pub fn editor(cfg: &Config, default: &str) -> String {
    cfg.get_global_str("editor")
        .or_else(|| {
            ["VISUAL", "EDITOR"]
                .iter()
                .filter_map(|v| std::env::var(v).ok())
                .find(|v| !v.trim().is_empty())
        })
        .unwrap_or_else(|| default.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literals_keep_types() {
        assert!(parse_literal("3").is_integer());
        assert!(parse_literal("true").is_bool());
        assert!(parse_literal("[1, 2]").is_array());
        assert_eq!(parse_literal("\"q\"").as_str(), Some("\"q\""));
        assert_eq!(parse_literal("zed").as_str(), Some("zed"));
    }

    #[test]
    fn local_only_keys() {
        assert!(is_local_only("editor"));
        assert!(is_local_only("agent.claude.cmd"));
        assert!(!is_local_only("deploy.provider"));
        assert!(is_local_only("worktrees.dir"));
        assert!(is_local_only("toolchain.provider"));
        assert!(is_local_only("sys.scan_roots") && is_local_only("sys.stale_days"));
        assert!(is_local_only("templates.sources") && is_local_only("templates.sources.web"));
        assert!(is_local_only("ports.base") && is_local_only("ports.block_size"));
        assert!(is_local_only("mcp.allow_writes"));
        assert!(is_local_only("agent.claude.auto") && !is_local_only("agent.default"));
        assert_eq!(env_name("deploy.provider"), "JIG_DEPLOY_PROVIDER");
    }
}
