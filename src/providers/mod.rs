//! Providers: pluggable backends for built-in commands (deploy, agent, template, secrets,
//! toolchain). A provider is a built-in, a TOML command template, or a `jig-provider-<kind>-<name>`
//! executable speaking the JSON protocol in docs/protocol.md.

pub mod builtin;
pub mod exec;
pub mod template;

use std::fmt;
use std::path::PathBuf;

use anyhow::Result;
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

use crate::brand;
use crate::config::{Config, Source};
use crate::output::{Ctx, JigError, hint};
use crate::paths::Project;
use crate::plugins;
use crate::trust;

/// The protocol version jig speaks. Additive changes keep it at 1.
pub const PROTOCOL: u32 = 1;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, ValueEnum,
)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Deploy,
    Agent,
    Template,
    Secrets,
    Toolchain,
}

impl Kind {
    /// The operations jig calls on this kind (see docs/protocol.md).
    pub fn ops(self) -> &'static [&'static str] {
        match self {
            Kind::Deploy => &["deploy", "status", "wait", "logs", "rollback"],
            Kind::Agent => &["launch", "status"],
            Kind::Template => &["fetch"],
            Kind::Secrets => &["pull", "list"],
            Kind::Toolchain => &["check", "install"],
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let v = self.to_possible_value().expect("no skipped variants");
        f.write_str(v.get_name())
    }
}

/// What jig tells a provider about where it is running.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Context {
    pub project_root: PathBuf,
    /// The linked worktree jig runs in, if any.
    pub worktree: Option<PathBuf>,
    pub json: bool,
    pub dry_run: bool,
    pub jig_version: String,
    /// When a captured op must be done by (not sent to providers).
    #[serde(skip)]
    pub deadline: Option<std::time::Instant>,
}

impl Context {
    pub fn new(ctx: &Ctx, project: &Project, dry_run: bool) -> Context {
        Context {
            project_root: project.root.clone(),
            worktree: plugins::linked_worktree(project).map(PathBuf::from),
            json: ctx.json,
            dry_run,
            jig_version: env!("CARGO_PKG_VERSION").into(),
            deadline: None,
        }
    }
}

/// One call to a provider operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    pub protocol: u32,
    pub kind: Kind,
    pub op: String,
    pub params: serde_json::Value,
    pub context: Context,
}

impl Request {
    pub fn new(kind: Kind, op: &str, params: serde_json::Value, context: Context) -> Request {
        Request {
            protocol: PROTOCOL,
            kind,
            op: op.into(),
            params,
            context,
        }
    }
}

pub trait Provider {
    fn kind(&self) -> Kind;
    fn name(&self) -> &str;
    fn ops(&self) -> Vec<String>;
    fn call(&self, req: &Request) -> Result<serde_json::Value>;
    /// Events collected during the last `call` when `context.json` is set (else they were printed).
    fn take_events(&self) -> Vec<serde_json::Value> {
        Vec::new()
    }
    /// The template behind this provider, for callers that need its command without running it.
    fn as_template(&self) -> Option<&template::Template> {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    Builtin,
    Global,
    Project,
    Executable(PathBuf),
    /// Installed with `jig provider add`; the (credential-free) source it came from.
    Shared(String),
}

impl Origin {
    pub fn label(&self) -> &'static str {
        match self {
            Origin::Builtin => "builtin",
            Origin::Global => "global",
            Origin::Project => "project",
            Origin::Executable(_) => "executable",
            Origin::Shared(_) => "shared",
        }
    }
}

/// Providers compiled into jig. Built-in providers register here.
fn builtins() -> Vec<Box<dyn Provider>> {
    builtin::all()
}

/// The error for something that isn't an op of the provider.
pub fn unsupported(kind: Kind, name: &str, op: &str) -> anyhow::Error {
    JigError::new(
        "unsupported",
        format!("`{op}` is not supported by {kind} provider `{name}`"),
    )
    .into()
}

/// Provider names select files and config keys, so they are plain words.
pub fn check_name(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if ok {
        Ok(())
    } else {
        Err(JigError::new(
            "invalid_name",
            format!("provider name `{name}` must be letters, digits, `-` or `_`"),
        )
        .into())
    }
}

fn key(kind: Kind, name: &str) -> String {
    format!("providers.{kind}.{name}")
}

pub(crate) fn executables() -> Vec<(Kind, String, PathBuf)> {
    let mut out = vec![];
    for dir in plugins::search_dirs() {
        for (rest, path) in plugins::candidates(&dir, brand::PROVIDER_PREFIX) {
            let Some((kind, name)) = rest.split_once('-') else {
                continue;
            };
            let Ok(kind) = Kind::from_str(kind, false) else {
                continue;
            };
            if check_name(name).is_ok() && plugins::is_executable(&path) {
                out.push((kind, name.to_string(), path));
            }
        }
    }
    out
}

/// Find provider `name` of `kind`: built-in, then global `[providers.<kind>.<name>]`, then the
/// project's (after trust), then a `jig-provider-<kind>-<name>` executable, then a shared one
/// from `jig provider add` (after approval), so a shared provider never shadows one of yours.
pub fn resolve(
    cfg: &Config,
    project: &Project,
    ctx: &Ctx,
    kind: Kind,
    name: &str,
) -> Result<(Box<dyn Provider>, Origin)> {
    check_name(name)?;
    if let Some(p) = builtins()
        .into_iter()
        .find(|p| p.kind() == kind && p.name() == name)
    {
        return Ok((p, Origin::Builtin));
    }
    if let Some(t) = cfg.table(&key(kind, name), Source::Global) {
        return Ok((
            Box::new(template::Template::new(kind, name, t)),
            Origin::Global,
        ));
    }
    if let Some(t) = cfg.table(&key(kind, name), Source::Project) {
        trust::require(ctx, project)?;
        return Ok((
            Box::new(template::Template::new(kind, name, t)),
            Origin::Project,
        ));
    }
    if let Some((_, _, path)) = executables()
        .into_iter()
        .find(|(k, n, _)| *k == kind && n == name)
    {
        let p = exec::Exec::new(kind, name, path.clone());
        return Ok((Box::new(p), Origin::Executable(path)));
    }
    if let Some(sp) = crate::registry::shared_provider(kind, name)? {
        approve_shared(ctx, &sp)?;
        let label = sp.origin.label();
        return Ok((
            Box::new(template::Template::new(kind, name, sp.ops)),
            Origin::Shared(label),
        ));
    }
    let names: Vec<String> = list(cfg, project, Some(kind))
        .into_iter()
        .map(|(_, n, _)| n)
        .collect();
    let available = if names.is_empty() {
        "none installed".to_string()
    } else {
        format!("available: {}", names.join(", "))
    };
    Err(hint(
        JigError::new(
            "unknown_provider",
            format!("unknown {kind} provider `{name}` ({available})"),
        )
        .into(),
        format!("`{} provider new {kind} {name}` scaffolds one", brand::BIN),
    ))
}

/// A shared provider runs commands someone else wrote: ask before its first use, and again
/// whenever its ops change.
fn approve_shared(ctx: &Ctx, sp: &crate::registry::SharedProvider) -> Result<()> {
    let what = format!("{} provider `{}`", sp.kind, sp.name);
    let ok = trust::ask(
        ctx,
        &sp.trust_key(),
        &sp.fingerprint(),
        &what,
        &format!(
            "run it once in a terminal to review and approve it, or pass --yes; `{} provider rm {} {}` removes it",
            brand::BIN,
            sp.kind,
            sp.name
        ),
        || {
            let p = crate::ui::Paint::err();
            eprintln!(
                "{}\n  {}\n  {}\n",
                p.title(&format!("Shared {what} runs commands"), ""),
                p.row("source", 6, &sp.origin.label()),
                p.row("commit", 6, &sp.commit)
            );
            for l in crate::registry::ops_lines(&sp.ops) {
                eprintln!("  {l}");
            }
            eprintln!();
        },
    )?;
    if !ok {
        return Err(JigError::new("untrusted", format!("{what} was not approved")).into());
    }
    Ok(())
}

/// Every provider, in resolution order with shadowed duplicates dropped, sorted by kind and name.
pub fn list(cfg: &Config, _project: &Project, kind: Option<Kind>) -> Vec<(Kind, String, Origin)> {
    let mut all: Vec<(Kind, String, Origin)> = builtins()
        .iter()
        .map(|p| (p.kind(), p.name().to_string(), Origin::Builtin))
        .collect();
    for (source, origin) in [
        (Source::Global, Origin::Global),
        (Source::Project, Origin::Project),
    ] {
        let Some(t) = cfg.table("providers", source) else {
            continue;
        };
        for (k, names) in &t {
            let (Ok(k), Some(names)) = (Kind::from_str(k, false), names.as_table()) else {
                continue;
            };
            for n in names.keys().filter(|n| check_name(n).is_ok()) {
                all.push((k, n.clone(), origin.clone()));
            }
        }
    }
    all.extend(
        executables()
            .into_iter()
            .map(|(k, n, p)| (k, n, Origin::Executable(p))),
    );
    // An unreadable shared-provider record just hides them here; resolving reports the error.
    for sp in crate::registry::shared_providers()
        .unwrap_or_default()
        .into_values()
    {
        all.push((sp.kind, sp.name, Origin::Shared(sp.origin.label())));
    }
    let mut out: Vec<(Kind, String, Origin)> = vec![];
    for row in all {
        if kind.is_none_or(|k| k == row.0) && !out.iter().any(|o| o.0 == row.0 && o.1 == row.1) {
            out.push(row);
        }
    }
    out.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    out
}
