//! `jig config`: read and write settings (model lives in crate::config).

use std::collections::BTreeMap;
use std::process::Command;

use crate::brand;
use crate::config::{self, Config, Scope, Source};
use crate::output::{Ctx, JigError, emit};
use crate::paths;
use crate::ui::{self, Paint};
use crate::util::run_cmd;
use anyhow::{Result, bail};
use clap::{Args, Subcommand};

#[derive(Args)]
pub struct ScopeArgs {
    /// Use the project jig.toml
    #[arg(long, conflicts_with = "global")]
    project: bool,
    /// Use the global config (default)
    #[arg(long)]
    global: bool,
}

impl ScopeArgs {
    fn scope(&self) -> Scope {
        if self.project {
            Scope::Project
        } else {
            Scope::Global
        }
    }
}

#[derive(Subcommand)]
pub enum Action {
    /// Print a value (env, then project jig.toml, then global)
    Get {
        /// Dotted key, e.g. deploy.provider
        key: String,
    },
    /// Set a value (global unless --project); true/false, numbers and arrays keep their type
    Set {
        /// Dotted key, e.g. editor or deploy.provider
        key: String,
        value: String,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Remove a key (global unless --project)
    Unset {
        key: String,
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Print all settings with the layer each comes from
    List,
    /// Print the config file path (global unless --project)
    Path {
        #[command(flatten)]
        scope: ScopeArgs,
    },
    /// Open the global config in your editor
    Edit,
    /// Print the JSON schema of the config
    Schema,
}

pub fn run(ctx: &Ctx, action: Action) -> Result<()> {
    let project = paths::project(&std::env::current_dir()?)?;
    match action {
        Action::Schema => print!("{}", config::SCHEMA),
        Action::Path { scope } => {
            let path = match scope.scope() {
                Scope::Global => paths::config_file()?,
                Scope::Project => project
                    .config
                    .clone()
                    .unwrap_or_else(|| project.root.join(brand::PROJECT_FILE)),
            };
            emit(ctx, &serde_json::json!({ "path": path }), || {
                format!("{}\n", path.display())
            })?;
        }
        Action::Get { key } => {
            let cfg = Config::load(&project)?;
            let (value, source) = cfg
                .get(&key)
                .ok_or_else(|| JigError::new("not_found", format!("`{key}` is not set")))?;
            emit(
                ctx,
                &serde_json::json!({ "key": key, "value": value, "source": source }),
                || format!("{}\n", display(&value)),
            )?;
        }
        Action::Set { key, value, scope } => {
            config::set(scope.scope(), &project, &key, &value)?;
            if ctx.json {
                let scope = if scope.project { "project" } else { "global" };
                emit(
                    ctx,
                    &serde_json::json!({ "key": key, "value": value, "scope": scope }),
                    String::new,
                )?;
            }
        }
        Action::Unset { key, scope } => {
            if !config::unset(scope.scope(), &project, &key)? {
                bail!("`{key}` is not set");
            }
            if ctx.json {
                emit(
                    ctx,
                    &serde_json::json!({ "key": key, "removed": true }),
                    String::new,
                )?;
            }
        }
        Action::List => {
            let all: BTreeMap<String, (toml::Value, Source)> = Config::load(&project)?.list();
            let doc: BTreeMap<_, _> = all
                .iter()
                .map(|(k, (v, s))| (k, serde_json::json!({ "value": v, "source": s })))
                .collect();
            emit(ctx, &doc, || {
                let p = Paint::out();
                let rows: Vec<Vec<String>> = all
                    .iter()
                    .map(|(k, (v, s))| vec![k.clone(), display(v), p.dim(&source_name(*s))])
                    .collect();
                if rows.is_empty() {
                    return format!("{}\n", p.title("config", "nothing set"));
                }
                let t = ui::table(p, &["key", "value", "source"], &rows);
                format!(
                    "{}\n{}\n",
                    p.title("config", &all.len().to_string()),
                    ui::indent(&t)
                )
            })?;
        }
        Action::Edit => {
            let cfg = Config::load(&project)?;
            let path = paths::config_file()?;
            if !path.exists() {
                if let Some(dir) = path.parent() {
                    std::fs::create_dir_all(dir)?;
                }
                std::fs::write(&path, "")?;
            }
            // Limit: whitespace split, so an editor path containing spaces needs a wrapper script.
            let editor = config::editor(&cfg, "vi");
            let mut words = editor.split_whitespace();
            let Some(bin) = words.next() else {
                bail!("editor is empty")
            };
            run_cmd(Command::new(bin).args(words).arg(&path))?;
        }
    }
    Ok(())
}

fn source_name(s: Source) -> String {
    serde_json::to_value(s)
        .ok()
        .and_then(|v| v.as_str().map(String::from))
        .unwrap_or_default()
}

/// Strings print raw; everything else in TOML syntax.
fn display(v: &toml::Value) -> String {
    match v {
        toml::Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}
