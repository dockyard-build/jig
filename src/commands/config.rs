//! Settings in TOML. Global file: $JIG_CONFIG, else <config dir>/jig/config.toml.
//! A `jig.toml` in the current directory overrides global values when reading.

use std::path::{Path, PathBuf};

use crate::brand;
use crate::output::{Ctx, JigError, emit};
use anyhow::{Context, Result, anyhow, bail};
use clap::Subcommand;
use toml::{Table, Value};

#[derive(Subcommand)]
pub enum Action {
    /// Print a value (project jig.toml first, then global)
    Get {
        /// Dotted key, e.g. deploy.provider
        key: String,
    },
    /// Set a value in the global config
    Set {
        /// Dotted key, e.g. editor or deploy.provider
        key: String,
        /// Value (stored as a string)
        value: String,
    },
    /// Remove a key from the global config
    Unset {
        /// Dotted key
        key: String,
    },
    /// Print all global settings
    List,
    /// Print the global config file path
    Path,
}

pub fn run(ctx: &Ctx, action: Action) -> Result<()> {
    let path = global_path()?;
    match action {
        Action::Get { key } => {
            let value = get(&key)?
                .ok_or_else(|| JigError::new("not_found", format!("`{key}` is not set")))?;
            emit(
                ctx,
                &serde_json::json!({ "key": key, "value": value }),
                || format!("{value}\n"),
            )?;
        }
        Action::Set { key, value } => {
            let mut table = load(&path)?;
            set(&mut table, &key, Value::String(value))?;
            save(&path, &table)?;
        }
        Action::Unset { key } => {
            let mut table = load(&path)?;
            if !unset(&mut table, &key)? {
                bail!("`{key}` is not set");
            }
            save(&path, &table)?;
        }
        Action::List => {
            let mut out = Vec::new();
            flatten("", &load(&path)?, &mut out);
            for (k, v) in out {
                println!("{k} = {v}");
            }
        }
        Action::Path => println!("{}", path.display()),
    }
    Ok(())
}

/// Look up a dotted key, project `jig.toml` first, then the global config.
/// Never use this for values that name a program or its arguments: a cloned repo controls
/// its jig.toml. Use [`get_global`] or validate against a fixed allowlist instead.
pub fn get(key: &str) -> Result<Option<String>> {
    get_from(&[PathBuf::from(brand::PROJECT_FILE), global_path()?], key)
}

/// Look up a dotted key in the global config only (safe for program names).
pub fn get_global(key: &str) -> Result<Option<String>> {
    get_from(&[global_path()?], key)
}

fn get_from(paths: &[PathBuf], key: &str) -> Result<Option<String>> {
    for path in paths {
        if let Some(v) = lookup(&load(path)?, key)? {
            return Ok(Some(display(v)));
        }
    }
    Ok(None)
}

fn global_path() -> Result<PathBuf> {
    let var = format!("{}CONFIG", brand::ENV_PREFIX);
    if let Some(p) = std::env::var_os(&var) {
        return Ok(p.into());
    }
    let dir =
        dirs::config_dir().with_context(|| format!("can't find a config directory; set ${var}"))?;
    Ok(dir.join(brand::DIR).join("config.toml"))
}

fn load(path: &Path) -> Result<Table> {
    match std::fs::read_to_string(path) {
        Ok(s) => s
            .parse()
            .with_context(|| format!("parsing {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Table::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save(path: &Path, table: &Table) -> Result<()> {
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    std::fs::write(path, toml::to_string(table)?)
        .with_context(|| format!("writing {}", path.display()))
}

fn parts(key: &str) -> Result<Vec<&str>> {
    let parts: Vec<&str> = key.split('.').collect();
    if parts.iter().any(|p| p.is_empty()) {
        bail!("invalid key `{key}`");
    }
    Ok(parts)
}

fn lookup<'a>(table: &'a Table, key: &str) -> Result<Option<&'a Value>> {
    let parts = parts(key)?;
    let mut cur = table;
    for (i, part) in parts.iter().enumerate() {
        match cur.get(*part) {
            None => return Ok(None),
            Some(v) if i == parts.len() - 1 => return Ok(Some(v)),
            Some(Value::Table(t)) => cur = t,
            Some(_) => return Ok(None),
        }
    }
    unreachable!("split always yields at least one part")
}

fn set(table: &mut Table, key: &str, value: Value) -> Result<()> {
    let parts = parts(key)?;
    let (last, parents) = parts.split_last().expect("at least one part");
    let mut cur = table;
    for part in parents {
        let entry = cur
            .entry(part.to_string())
            .or_insert_with(|| Value::Table(Table::new()));
        cur = entry
            .as_table_mut()
            .ok_or_else(|| anyhow!("`{part}` is a value, not a table"))?;
    }
    cur.insert(last.to_string(), value);
    Ok(())
}

/// Remove a key; drops parent tables left empty. Returns whether anything was removed.
fn unset(table: &mut Table, key: &str) -> Result<bool> {
    fn go(table: &mut Table, parts: &[&str]) -> bool {
        match parts {
            [last] => table.remove(*last).is_some(),
            [first, rest @ ..] => {
                let Some(Value::Table(child)) = table.get_mut(*first) else {
                    return false;
                };
                let removed = go(child, rest);
                if child.is_empty() {
                    table.remove(*first);
                }
                removed
            }
            [] => false,
        }
    }
    Ok(go(table, &parts(key)?))
}

fn flatten(prefix: &str, table: &Table, out: &mut Vec<(String, String)>) {
    for (k, v) in table {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            Value::Table(t) => flatten(&key, t, out),
            _ => out.push((key, v.to_string())),
        }
    }
}

/// Strings print raw; everything else in TOML syntax.
fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn set_get_unset_roundtrip() {
        let mut t = Table::new();
        set(
            &mut t,
            "deploy.provider",
            Value::String("netlify \"x\"".into()),
        )
        .unwrap();
        set(&mut t, "deploy.provider", Value::String("netlify".into())).unwrap();
        set(&mut t, "editor", Value::String("nvim".into())).unwrap();
        let text = toml::to_string(&t).unwrap();
        let back: Table = text.parse().unwrap();
        assert_eq!(
            lookup(&back, "deploy.provider").unwrap(),
            Some(&Value::String("netlify".into()))
        );
        assert!(set(&mut t, "editor.x", Value::String("y".into())).is_err());
        assert!(unset(&mut t, "deploy.provider").unwrap());
        assert!(t.get("deploy").is_none());
        assert!(!unset(&mut t, "nope.nope").unwrap());
        assert!(parts("a..b").is_err());
    }
}
