//! `jig env diff|check|pull`: keep `.env` in step with `.env.example`. Output is key names only,
//! never values.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, Subcommand};
use serde::Serialize;
use serde_json::{Value, json};

use crate::config::{self, Config, Scope};
use crate::dotenv;
use crate::output::{Ctx, JigError, emit};
use crate::paths::{self, Project};
use crate::providers::{self, Context, Kind, Request};
use crate::ui::Paint;

#[derive(Args)]
pub struct Opts {
    #[command(subcommand)]
    action: Action,
}

#[derive(Subcommand)]
pub enum Action {
    /// Compare .env (and .env.local) with .env.example: missing, extra and empty keys
    Diff,
    /// Like diff, but exit 1 when a key from .env.example is missing or empty
    Check,
    /// Fill .env with the keys of .env.example from a secrets provider
    Pull {
        /// Secrets provider; overrides config `secrets.provider`
        #[arg(long)]
        provider: Option<String>,
        /// Environment to pull (passed to the provider as `env`)
        #[arg(long)]
        env: Option<String>,
        /// Replace existing keys whose value differs (default: keep them)
        #[arg(long)]
        overwrite: bool,
        /// Show what would change and write nothing
        #[arg(long)]
        dry_run: bool,
    },
}

const EXAMPLES: [&str; 3] = [".env.example", ".env.sample", ".env.template"];

/// The keys `.env.example` (or `.sample`, `.template`) lists, in order of appearance.
fn example_keys(project: &Project) -> Result<Vec<String>> {
    let Some(path) = EXAMPLES
        .iter()
        .map(|n| project.root.join(n))
        .find(|p| p.is_file())
    else {
        return Err(JigError::new(
            "usage",
            format!(
                "no {} found in {}",
                EXAMPLES.join(", "),
                project.root.display()
            ),
        )
        .into());
    };
    let text = std::fs::read_to_string(&path)?;
    let mut keys = vec![];
    let mut bad = vec![];
    for (i, l) in text.lines().enumerate() {
        match dotenv::parse_line(l) {
            dotenv::Line::Pair(k, _) if !keys.contains(&k) => keys.push(k),
            dotenv::Line::Invalid => bad.push(i + 1),
            _ => {}
        }
    }
    for n in bad {
        eprintln!(
            "{} {} line {n} is not KEY=VALUE, skipped",
            Paint::err().mark_warn(),
            path.display()
        );
    }
    Ok(keys)
}

/// `.env` then `.env.local` merged, later wins.
fn current(project: &Project) -> Result<BTreeMap<String, String>> {
    let mut all = BTreeMap::new();
    for n in [".env", ".env.local"] {
        all.extend(dotenv::read(&project.root.join(n))?.unwrap_or_default());
    }
    Ok(all)
}

#[derive(Serialize)]
struct Diff {
    missing: Vec<String>,
    extra: Vec<String>,
    empty: Vec<String>,
}

fn diff(project: &Project) -> Result<Diff> {
    let keys = example_keys(project)?;
    let have = current(project)?;
    Ok(Diff {
        missing: keys
            .iter()
            .filter(|k| !have.contains_key(*k))
            .cloned()
            .collect(),
        empty: keys
            .iter()
            .filter(|k| have.get(*k).is_some_and(String::is_empty))
            .cloned()
            .collect(),
        extra: have.keys().filter(|k| !keys.contains(k)).cloned().collect(),
    })
}

/// `  <mark> label  A, B` for a non-empty list of key names (never values), else nothing.
fn names(p: Paint, mark: &str, label: &str, v: &[String]) -> String {
    if v.is_empty() {
        String::new()
    } else {
        format!(
            "  {mark} {}  {}\n",
            p.dim(&format!("{label:<13}")),
            v.join(", ")
        )
    }
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<ExitCode> {
    let project = paths::project(&std::env::current_dir()?)?;
    match o.action {
        Action::Diff | Action::Check => {
            let check = matches!(o.action, Action::Check);
            let d = diff(&project)?;
            let ok = d.missing.is_empty() && d.empty.is_empty();
            emit(ctx, &d, || {
                let p = Paint::out();
                let (bad, no) = (p.mark_bad(), " ".to_string());
                let s = names(p, &bad, "missing", &d.missing)
                    + &names(p, &bad, "empty", &d.empty)
                    + &names(p, &no, "extra", &d.extra);
                if s.is_empty() {
                    return format!("{} in sync\n", p.mark_ok());
                }
                let detail = if ok {
                    "in sync, extras only"
                } else {
                    "out of sync"
                };
                let mut s = format!("{}\n{s}", p.title("env", detail));
                if !ok {
                    s += &format!(
                        "\n  {}\n",
                        p.next(&format!("{} env pull", crate::brand::BIN))
                    );
                }
                s
            })?;
            Ok(if check && !ok {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Action::Pull {
            provider,
            env,
            overwrite,
            dry_run,
        } => pull(ctx, &project, provider, env, overwrite, dry_run).map(|()| ExitCode::SUCCESS),
    }
}

fn pull(
    ctx: &Ctx,
    project: &Project,
    provider: Option<String>,
    env: Option<String>,
    overwrite: bool,
    dry_run: bool,
) -> Result<()> {
    let keys = example_keys(project)?;
    let mut cfg = Config::load(project)?;
    let name = match provider {
        Some(p) => p,
        None => {
            let names: Vec<String> = providers::list(&cfg, project, Some(Kind::Secrets))
                .into_iter()
                .map(|(_, n, _)| n)
                .collect();
            config::ensure(
                ctx,
                &mut cfg,
                project,
                "secrets.provider",
                "Which secrets provider should this project use?",
                &names,
                Scope::Project,
            )?
        }
    };
    let (prov, _) = providers::resolve(&cfg, project, ctx, Kind::Secrets, &name)?;
    // A template inherits stdout, so values would reach the terminal and never jig.
    if prov.as_template().is_some() {
        return Err(JigError::new(
            "usage",
            format!(
                "secrets provider `{name}` is a command template; secrets providers must speak the exec protocol; see docs/protocol.md"
            ),
        )
        .into());
    }
    let mut params = json!({ "keys": keys });
    if let Some(e) = &env {
        params["env"] = json!(e);
    }
    let req = Request::new(
        Kind::Secrets,
        "pull",
        params,
        Context::new(ctx, project, dry_run),
    );
    let called = prov.call(&req);
    prov.take_events();
    let result = called?;

    let target: PathBuf = project.root.join(".env");
    dotenv::refuse_symlink(&target)?; // raised before the dry-run too
    let text = dotenv::read_text(&target)?.unwrap_or_default();
    let existing = dotenv::parse_warn(&target, &text);
    let values = result.get("values").and_then(Value::as_object);
    let (mut set, mut added, mut changed, mut unchanged, mut missing) =
        (BTreeMap::new(), vec![], vec![], vec![], vec![]);
    for k in &keys {
        let Some(v) = values.and_then(|m| m.get(k)).and_then(Value::as_str) else {
            missing.push(k.clone());
            continue;
        };
        match existing.get(k) {
            None => added.push(k.clone()),
            Some(old) if old.is_empty() => added.push(k.clone()),
            Some(old) if old == v => {
                unchanged.push(k.clone());
                continue;
            }
            Some(_) => {
                changed.push(k.clone());
                if !overwrite {
                    continue;
                }
            }
        }
        set.insert(k.clone(), v.to_string());
    }
    let written = !dry_run && !set.is_empty();
    if written {
        dotenv::write_private(&target, &dotenv::apply(&text, &set))?;
    }
    let doc = json!({
        "provider": name, "added": added, "changed": changed, "unchanged": unchanged,
        "missing": missing, "overwrite": overwrite, "written": written, "dry_run": dry_run,
    });
    emit(ctx, &doc, || {
        let verb = if dry_run { "would add" } else { "added" };
        let kept = if overwrite {
            "updated"
        } else {
            "differs, kept"
        };
        let p = Paint::out();
        let (okm, warn, no) = (p.mark_ok(), p.mark_warn(), " ".to_string());
        let s = names(p, &okm, verb, &added)
            + &names(p, &warn, kept, &changed)
            + &names(p, &no, "unchanged", &unchanged)
            + &names(p, &warn, "not provided", &missing);
        if s.is_empty() {
            return format!("{}\n", p.title("env pull", "nothing to pull"));
        }
        let mut s = format!("{}\n{s}", p.title("env pull", &name));
        if dry_run {
            s += &format!(
                "\n  {}\n",
                p.next(&format!("{} env pull", crate::brand::BIN))
            );
        }
        s
    })
}
