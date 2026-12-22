//! `jig provider`: list providers, scaffold a new one, call an op directly, and add, update and
//! remove shared providers from a registry.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::brand;
use crate::config::Config;
use crate::output::{self, Ctx, JigError, emit, error_doc};
use crate::paths;
use crate::providers::{self, Context, Kind, Origin, Provider, Request};
use crate::registry::{self, Contents, SharedProvider};
use crate::trust;
use crate::ui::{self, Paint};

const PROTOCOL_DOC: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/blob/prod/docs/protocol.md");

#[derive(Subcommand)]
pub enum Action {
    /// Install TOML providers a registry (`jig-registry.toml`) shares, so they work like your own
    Add {
        /// `gh:owner/repo[/subdir][#ref]`, a git URL (`#ref`, `//subdir`) or a directory in a git repo
        source: String,
        /// Provider items to add (default: every provider the registry lists)
        items: Vec<String>,
        /// Add it under this name instead (one provider only)
        #[arg(long = "as", value_name = "NAME")]
        rename: Option<String>,
        /// Show what would be added and the commands it runs, add nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Move shared providers to the newest commit of their source, showing changed commands first
    Update {
        #[arg(value_enum, requires = "name")]
        kind: Option<Kind>,
        name: Option<String>,
        /// Show what changed, update nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a shared provider and its approval
    Rm {
        #[arg(value_enum)]
        kind: Kind,
        name: String,
        /// Show what would be removed, remove nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// List providers: built-in, from config, and `jig-provider-<kind>-<name>` executables
    Ls {
        /// Only this kind
        #[arg(long, value_enum)]
        kind: Option<Kind>,
    },
    /// Scaffold an executable provider that speaks the JSON protocol
    New {
        #[arg(value_enum)]
        kind: Kind,
        name: String,
        /// Language of the skeleton
        #[arg(long, value_enum, default_value_t = Lang::Sh)]
        lang: Lang,
        /// Directory to write it in
        #[arg(long, default_value = ".")]
        dir: PathBuf,
        /// Print what would be written without writing it
        #[arg(long)]
        dry_run: bool,
    },
    /// Call one op of a provider and print its result (for building and debugging providers)
    Call {
        #[arg(value_enum)]
        kind: Kind,
        name: String,
        op: String,
        /// Params as a JSON object
        #[arg(long)]
        params: Option<String>,
        /// Tell the provider not to change anything
        #[arg(long)]
        dry_run: bool,
        /// Passed as `params.args` (after `--`)
        #[arg(last = true)]
        args: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum Lang {
    Sh,
    Node,
    Python,
    Rust,
}

/// Returns the exit code: `call` reports a failed template command (non-zero or signal) as 1
/// while still printing its result.
pub fn run(ctx: &Ctx, action: Action) -> Result<ExitCode> {
    let ok = |r: Result<()>| r.map(|()| ExitCode::SUCCESS);
    match action {
        Action::Ls { kind } => ok(ls(ctx, kind)),
        Action::Add {
            source,
            items,
            rename,
            dry_run,
        } => ok(add(ctx, &source, &items, rename, dry_run)),
        Action::Update {
            kind,
            name,
            dry_run,
        } => ok(update(ctx, kind.zip(name), dry_run)),
        Action::Rm {
            kind,
            name,
            dry_run,
        } => ok(rm(ctx, kind, &name, dry_run)),
        Action::New {
            kind,
            name,
            lang,
            dir,
            dry_run,
        } => ok(new(ctx, kind, &name, lang, &dir, dry_run)),
        Action::Call {
            kind,
            name,
            op,
            params,
            dry_run,
            args,
        } => call(ctx, kind, &name, &op, params.as_deref(), dry_run, args),
    }
}

fn ls(ctx: &Ctx, kind: Option<Kind>) -> Result<()> {
    let project = paths::project(&std::env::current_dir()?)?;
    let cfg = Config::load(&project)?;
    let rows: Vec<Value> = providers::list(&cfg, &project, kind)
        .into_iter()
        .map(|(k, name, origin)| {
            // Only executables are asked for their ops: templates may need trust to read.
            let (path, ops) = match &origin {
                Origin::Executable(p) => {
                    let ops = providers::exec::Exec::new(k, &name, p.clone()).ops();
                    (Some(p.clone()), ops)
                }
                _ => (None, vec![]),
            };
            let source = match &origin {
                Origin::Shared(s) => Some(s.clone()),
                _ => None,
            };
            let from = source
                .clone()
                .or_else(|| path.as_ref().map(|p| p.display().to_string()));
            json!({
                "kind": k, "name": name, "origin": origin.label(), "path": path,
                "source": source, "from": from, "ops": ops,
            })
        })
        .collect();
    emit(ctx, &rows, || {
        let p = Paint::out();
        if rows.is_empty() {
            return format!("{}\n", p.dim("No providers found"));
        }
        let cells: Vec<Vec<String>> = rows
            .iter()
            .map(|r| {
                ["kind", "name", "origin", "from"]
                    .map(|k| r[k].as_str().unwrap_or("").to_string())
                    .to_vec()
            })
            .collect();
        format!(
            "{}\n{}\n",
            p.title("providers", &rows.len().to_string()),
            ui::indent(&ui::table(p, &["kind", "name", "origin", "from"], &cells))
        )
    })
}

fn bad_item(name: &str, msg: impl std::fmt::Display) -> anyhow::Error {
    JigError::new(
        "bad_registry",
        format!("{}: provider `{name}`: {msg}", registry::INDEX),
    )
    .into()
}

/// The providers a fetched registry offers (the named items, or all of them), checked.
fn provider_items(
    root: &Path,
    label: &str,
    items: &[String],
) -> Result<Vec<(registry::Item, Kind, toml::Table)>> {
    let Contents::Index(idx) = registry::contents(root, label)? else {
        return Err(JigError::new(
            "no_providers",
            format!("`{label}` is a single profile, not a registry that lists providers"),
        )
        .into());
    };
    registry::select(&idx, "provider", items)?
        .into_iter()
        .map(|it| {
            let kind_s = it.kind.clone().unwrap_or_default();
            let kind = Kind::from_str(&kind_s, false)
                .map_err(|_| bad_item(&it.name, format!("unknown kind `{kind_s}`")))?;
            let ops = it.ops.clone().unwrap_or_default();
            providers::template::check_ops(kind, &ops).map_err(|e| bad_item(&it.name, e))?;
            Ok((it.clone(), kind, ops))
        })
        .collect()
}

/// A shared provider may not take a name that already resolves (built in, your global config,
/// an executable, another shared one). Names a project defines are left to that project.
fn check_free(kind: Kind, name: &str) -> Result<()> {
    providers::check_name(name)?;
    let project = paths::project(&std::env::current_dir()?)?;
    let cfg = Config::load(&project)?;
    let found = providers::list(&cfg, &project, Some(kind))
        .into_iter()
        .find(|(_, n, o)| n == name && *o != Origin::Project);
    match found.map(|(_, _, o)| o) {
        Some(Origin::Builtin) => Err(registry::provider_taken(kind, name, "built in")),
        Some(Origin::Global) => Err(registry::provider_taken(kind, name, "in your config")),
        Some(Origin::Executable(p)) => Err(registry::provider_taken(
            kind,
            name,
            &format!("an executable ({})", p.display()),
        )),
        Some(_) => Err(registry::provider_taken(kind, name, "a shared provider")),
        None => Ok(()),
    }
}

fn show_ops(p: Paint, ops: &toml::Table) -> String {
    registry::ops_lines(ops)
        .iter()
        .map(|l| format!("    {}\n", p.dim(l)))
        .collect()
}

fn add(
    ctx: &Ctx,
    source: &str,
    items: &[String],
    rename: Option<String>,
    dry_run: bool,
) -> Result<()> {
    let origin = registry::Origin::parse(source)?;
    let label = origin.label();
    let fetched = origin.fetch(ctx.json)?;
    let commit = fetched.commit.clone().unwrap_or_default();
    let mut picks = provider_items(&fetched.root, &label, items)?;
    if picks.is_empty() {
        return Err(JigError::new("no_providers", format!("`{label}` lists no providers")).into());
    }
    let mut names: Vec<String> = picks.iter().map(|(it, _, _)| it.name.clone()).collect();
    if let Some(n) = rename {
        if picks.len() != 1 {
            return Err(registry::usage(format!(
                "--as names one provider, and `{label}` has {}: name the item to add",
                picks.len()
            )));
        }
        names[0] = n;
    }
    for (i, ((_, kind, _), name)) in picks.iter().zip(&names).enumerate() {
        check_free(*kind, name)?;
        if picks[..i]
            .iter()
            .zip(&names)
            .any(|((_, k, _), n)| k == kind && n == name)
        {
            return Err(registry::provider_taken(*kind, name, "listed twice here"));
        }
    }
    let shared: Vec<SharedProvider> = picks
        .drain(..)
        .zip(names)
        .map(|((it, kind, ops), name)| SharedProvider {
            kind,
            name,
            origin: origin.without_credentials(),
            item: it.name,
            commit: commit.clone(),
            description: it.description,
            ops,
        })
        .collect();
    let rows: Vec<Value> = shared
        .iter()
        .map(|s| {
            json!({
                "kind": s.kind, "name": s.name, "source": label, "commit": s.commit,
                "ops": registry::ops_lines(&s.ops),
            })
        })
        .collect();
    if dry_run {
        return emit(ctx, &json!({ "dry_run": true, "would_add": rows }), || {
            let p = Paint::out();
            shared
                .iter()
                .map(|s| {
                    format!(
                        "would add {} provider `{}`  {}\n{}",
                        s.kind,
                        s.name,
                        p.dim(&label),
                        show_ops(p, &s.ops)
                    )
                })
                .collect()
        });
    }
    for s in &shared {
        registry::save_provider(s.clone(), false)?;
    }
    emit(ctx, &json!({ "added": rows }), || {
        let p = Paint::out();
        let mut out = String::new();
        for s in &shared {
            out += &format!(
                "{} Added {} provider `{}`  {}\n",
                p.mark_ok(),
                s.kind,
                s.name,
                p.dim(&label)
            );
        }
        out += &format!(
            "  {}\n",
            p.dim("You'll be asked to approve its commands the first time it runs.")
        );
        out
    })
}

fn unknown_shared(kind: Kind, name: &str) -> anyhow::Error {
    JigError::new(
        "unknown_provider",
        format!("no shared {kind} provider `{name}` is added"),
    )
    .with_hint(format!("`{} provider ls` lists them", brand::BIN))
    .into()
}

fn update(ctx: &Ctx, which: Option<(Kind, String)>, dry_run: bool) -> Result<()> {
    let all = registry::shared_providers()?;
    let targets: Vec<SharedProvider> = match &which {
        Some((k, n)) => vec![
            all.values()
                .find(|s| s.kind == *k && &s.name == n)
                .cloned()
                .ok_or_else(|| unknown_shared(*k, n))?,
        ],
        None => all.into_values().collect(),
    };
    let (mut reports, mut current, mut moved) = (vec![], vec![], vec![]);
    for old in targets {
        let fetched = old.origin.fetch(ctx.json)?;
        let commit = fetched.commit.clone().unwrap_or_default();
        let id = format!("{} {}", old.kind, old.name);
        if commit == old.commit {
            current.push(id);
            continue;
        }
        let label = old.origin.label();
        let (it, kind, ops) =
            provider_items(&fetched.root, &label, std::slice::from_ref(&old.item))
                .map_err(|e| anyhow::anyhow!("{id}: {e:#}"))?
                .remove(0);
        if kind != old.kind {
            return Err(bad_item(&it.name, format!("its kind changed to {kind}")));
        }
        let new = SharedProvider {
            commit: commit.clone(),
            description: it.description,
            ops,
            ..old.clone()
        };
        let changed = new.ops != old.ops;
        reports.push(json!({
            "kind": old.kind, "name": old.name, "from": old.commit, "to": commit,
            "ops_changed": changed,
            "ops_before": registry::ops_lines(&old.ops), "ops_after": registry::ops_lines(&new.ops),
        }));
        moved.push((old, new, changed));
    }
    let describe = |(old, new, changed): &(SharedProvider, SharedProvider, bool)| {
        let p = Paint::err();
        let short = |c: &str| c[..c.len().min(12)].to_string();
        let mut s = format!(
            "{}\n",
            p.title(
                &format!(
                    "{} `{}` {} → {}",
                    old.kind,
                    old.name,
                    short(&old.commit),
                    short(&new.commit)
                ),
                &old.origin.label()
            )
        );
        if *changed {
            s += &format!("  {} its commands changed:\n", p.mark_warn());
            for l in registry::ops_lines(&old.ops) {
                s += &format!("    - {l}\n");
            }
            for l in registry::ops_lines(&new.ops) {
                s += &format!("    + {l}\n");
            }
        } else {
            s += &format!("  {}\n", p.dim("its commands are unchanged"));
        }
        s
    };
    if dry_run || moved.is_empty() {
        return emit(
            ctx,
            &json!({ "dry_run": dry_run, "updates": reports, "up_to_date": current }),
            || {
                let mut s: String = moved.iter().map(describe).collect();
                for id in &current {
                    s += &format!("{} {id} is up to date\n", Paint::out().mark_ok());
                }
                s
            },
        );
    }
    let mut updated = vec![];
    for m in &moved {
        let (old, new, changed) = m;
        eprint!("{}", describe(m));
        // Unchanged commands need no new approval, so no question either.
        if *changed && !output::confirm(ctx, &format!("Update {} `{}`", old.kind, old.name))? {
            continue;
        }
        registry::save_provider(new.clone(), true)?;
        updated.push(json!({ "kind": new.kind, "name": new.name, "to": new.commit }));
    }
    emit(
        ctx,
        &json!({ "updated": updated, "up_to_date": current }),
        || {
            let p = Paint::out();
            let mut s = String::new();
            for u in &updated {
                s += &format!(
                    "{} Updated {} `{}`\n",
                    p.mark_ok(),
                    u["kind"].as_str().unwrap_or_default(),
                    u["name"].as_str().unwrap_or_default()
                );
            }
            for id in &current {
                s += &format!("{} {id} is up to date\n", p.mark_ok());
            }
            s
        },
    )
}

fn rm(ctx: &Ctx, kind: Kind, name: &str, dry_run: bool) -> Result<()> {
    let sp = registry::shared_provider(kind, name)?.ok_or_else(|| unknown_shared(kind, name))?;
    if dry_run {
        return emit(
            ctx,
            &json!({ "dry_run": true, "would_remove": { "kind": kind, "name": name } }),
            || format!("would remove shared {kind} provider `{name}`\n"),
        );
    }
    registry::forget_provider(kind, name)?;
    trust::forget(&sp.trust_key())?;
    emit(
        ctx,
        &json!({ "removed": { "kind": kind, "name": name } }),
        || {
            format!(
                "{} Removed {kind} provider `{name}`\n",
                Paint::out().mark_ok()
            )
        },
    )
}

fn call(
    ctx: &Ctx,
    kind: Kind,
    name: &str,
    op: &str,
    params: Option<&str>,
    dry_run: bool,
    args: Vec<String>,
) -> Result<ExitCode> {
    let mut params: Value = match params {
        Some(p) => serde_json::from_str(p).context("--params must be JSON")?,
        None => json!({}),
    };
    let Some(obj) = params.as_object_mut() else {
        bail!("--params must be a JSON object");
    };
    if !args.is_empty() {
        obj.insert("args".into(), json!(args));
    }
    let project = paths::project(&std::env::current_dir()?)?;
    let cfg = Config::load(&project)?;
    let (provider, origin) = providers::resolve(&cfg, &project, ctx, kind, name)?;
    let req = Request::new(kind, op, params, Context::new(ctx, &project, dry_run));
    let called = provider.call(&req);
    let events = provider.take_events();
    let result = match called {
        Ok(r) => r,
        // Keep the events the provider sent before failing.
        Err(e) if ctx.json => {
            let mut doc = error_doc(&e);
            doc["events"] = json!(events);
            println!("{doc:#}");
            return Ok(ExitCode::from(1));
        }
        Err(e) => return Err(e),
    };
    emit(ctx, &json!({ "result": result, "events": events }), || {
        format!(
            "{}\n",
            serde_json::to_string_pretty(&result).unwrap_or_default()
        )
    })?;
    let template = !matches!(origin, Origin::Executable(_));
    let code = result.get("exit_code");
    if template && !dry_run && code != Some(&json!(0)) {
        if !ctx.json {
            let how = code
                .and_then(|c| c.as_i64())
                .map_or("was killed by a signal".to_string(), |c| {
                    format!("exited with {c}")
                });
            eprintln!("error: {kind} provider `{name}` op `{op}` {how}");
        }
        return Ok(ExitCode::from(1));
    }
    Ok(ExitCode::SUCCESS)
}

fn new(ctx: &Ctx, kind: Kind, name: &str, lang: Lang, dir: &Path, dry_run: bool) -> Result<()> {
    providers::check_name(name)?;
    let exe = format!("{}{kind}-{name}", brand::PROVIDER_PREFIX);
    let ops = json!(kind.ops()).to_string();
    let files: Vec<(PathBuf, String, bool)> = match lang {
        Lang::Sh => vec![(dir.join(&exe), sh(kind, name, &ops), true)],
        Lang::Python => vec![(dir.join(&exe), python(kind, name, &ops), true)],
        Lang::Node => vec![(dir.join(&exe), node(kind, name, &ops), true)],
        Lang::Rust => {
            let root = dir.join(&exe);
            vec![
                (root.join("Cargo.toml"), cargo_toml(&exe), false),
                (root.join("src/main.rs"), rust(kind, name, &ops), false),
                (root.join("plugin.toml"), plugin_toml(&exe), false),
            ]
        }
    };
    if let Some((p, _, _)) = files.iter().find(|(p, _, _)| p.exists()) {
        bail!("{} already exists", p.display());
    }
    let paths: Vec<&PathBuf> = files.iter().map(|(p, _, _)| p).collect();
    if dry_run {
        for p in &paths {
            eprintln!(
                "{}",
                Paint::err().dim(&format!("would write {}", p.display()))
            );
        }
    } else {
        for (p, body, exec) in &files {
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(p, body).with_context(|| format!("writing {}", p.display()))?;
            if *exec {
                make_executable(p)?;
            }
        }
    }
    let next = match lang {
        Lang::Rust => format!(
            "install it with `{} plugin install {}`",
            brand::BIN,
            dir.join(&exe).display()
        ),
        _ => format!(
            "put it on your PATH, then try `{} provider call {kind} {name} {}`",
            brand::BIN,
            kind.ops()[0]
        ),
    };
    emit(
        ctx,
        &json!({ "created": paths, "dry_run": dry_run }),
        || {
            let p = Paint::out();
            let head = if dry_run {
                p.bold("Would create")
            } else {
                format!("{} {}", p.mark_ok(), p.bold("Created"))
            };
            let list: String = paths
                .iter()
                .map(|f| format!("  {}\n", f.display()))
                .collect();
            format!("{head}\n{list}\n{}\n", p.next(&next))
        },
    )
}

fn make_executable(p: &Path) -> Result<()> {
    #[cfg(unix)]
    std::fs::set_permissions(p, std::os::unix::fs::PermissionsExt::from_mode(0o755))?;
    let _ = p;
    Ok(())
}

fn describe(kind: Kind, name: &str, ops: &str) -> String {
    format!(r#"{{"kind":"{kind}","name":"{name}","ops":{ops},"protocol":1}}"#)
}

fn sh(kind: Kind, name: &str, ops: &str) -> String {
    format!(
        r#"#!/bin/sh
# {kind} provider `{name}` for {bin}. Protocol: {doc}
set -eu
if [ "${{1:-}}" = "{flag}" ]; then
  echo '{describe}'
  exit 0
fi
# One JSON request on stdin: {{"protocol":1,"kind":"{kind}","op":"…","params":{{…}},"context":{{…}}}}
request=$(cat)
# {bin} always writes "op" before "params", so its first occurrence is the op (no jq needed;
# use jq for params, e.g. `printf '%s' "$request" | jq -r .params.target`).
op=${{request#*\"op\":\"}}
op=${{op%%\"*}}
case "$op" in
  {cases})
    # Do the work for "$op" here. Logs go to stderr. Progress events go to stdout before
    # the response, one per line:
    #   echo '{{"event":"progress","message":"working"}}'
    echo '{{"ok":true,"result":{{}}}}'
    ;;
  *)
    echo "{{\"ok\":false,\"error\":{{\"message\":\"{name} does not support $op\",\"code\":\"unsupported\"}}}}"
    exit 1
    ;;
esac
"#,
        bin = brand::BIN,
        flag = brand::DESCRIBE_FLAG,
        doc = PROTOCOL_DOC,
        cases = kind.ops().join("|"),
        describe = describe(kind, name, ops)
    )
}

fn python(kind: Kind, name: &str, ops: &str) -> String {
    format!(
        r#"#!/usr/bin/env python3
"""{kind} provider `{name}` for {bin}. Protocol: {doc}"""
import json
import sys

KIND, NAME, OPS = "{kind}", "{name}", {ops}


def respond(doc, code=0):
    print(json.dumps(doc), flush=True)
    sys.exit(code)


def event(message, **fields):
    print(json.dumps({{"event": "progress", "message": message, **fields}}), flush=True)


if sys.argv[1:] == ["{flag}"]:
    respond({{"kind": KIND, "name": NAME, "ops": OPS, "protocol": 1}})

request = json.load(sys.stdin)
op, params, context = request["op"], request.get("params") or {{}}, request["context"]
if op not in OPS:
    respond({{"ok": False, "error": {{"message": f"{{NAME}} does not support {{op}}", "code": "unsupported"}}}}, 1)

# Do the work for `op` here. Logs go to stderr; honour context["dry_run"].
respond({{"ok": True, "result": {{}}}})
"#,
        bin = brand::BIN,
        flag = brand::DESCRIBE_FLAG,
        doc = PROTOCOL_DOC
    )
}

fn node(kind: Kind, name: &str, ops: &str) -> String {
    format!(
        r#"#!/usr/bin/env node
// {kind} provider `{name}` for {bin}. Protocol: {doc}
const KIND = "{kind}", NAME = "{name}", OPS = {ops};

const respond = (doc, code = 0) => {{
  process.stdout.write(JSON.stringify(doc) + "\n", () => process.exit(code));
}};

if (process.argv[2] === "{flag}") {{
  respond({{ kind: KIND, name: NAME, ops: OPS, protocol: 1 }});
}} else {{
  let input = "";
  process.stdin.on("data", (c) => (input += c));
  process.stdin.on("end", () => {{
    const {{ op, params = {{}}, context }} = JSON.parse(input);
    if (!OPS.includes(op)) {{
      return respond({{ ok: false, error: {{ message: `${{NAME}} does not support ${{op}}`, code: "unsupported" }} }}, 1);
    }}
    // Do the work for `op` here. Logs go to stderr; honour context.dry_run.
    respond({{ ok: true, result: {{}} }});
  }});
}}
"#,
        bin = brand::BIN,
        flag = brand::DESCRIBE_FLAG,
        doc = PROTOCOL_DOC
    )
}

fn cargo_toml(exe: &str) -> String {
    format!(
        r#"[package]
name = "{exe}"
version = "0.1.0"
edition = "2021"

# Its own workspace, so it builds even when generated inside another Cargo project.
[workspace]

[dependencies]
serde_json = "1"
"#
    )
}

fn plugin_toml(exe: &str) -> String {
    format!(
        r#"name = "{exe}"
version = "0.1.0"
protocol = 1
build = ["cargo", "build", "--release"]
bin = ["target/release/{exe}"]
"#
    )
}

fn rust(kind: Kind, name: &str, ops: &str) -> String {
    format!(
        r##"//! {kind} provider `{name}` for {bin}. Protocol: {doc}
use std::io::Read;

use serde_json::{{json, Value}};

const KIND: &str = "{kind}";
const NAME: &str = "{name}";
const OPS: &[&str] = &{ops};

fn respond(doc: Value, code: i32) -> ! {{
    println!("{{doc}}");
    std::process::exit(code)
}}

fn main() {{
    if std::env::args().nth(1).as_deref() == Some("{flag}") {{
        respond(json!({{"kind": KIND, "name": NAME, "ops": OPS, "protocol": 1}}), 0);
    }}
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).expect("read request");
    let request: Value = serde_json::from_str(&input).expect("request is JSON");
    let op = request["op"].as_str().unwrap_or_default();
    if !OPS.contains(&op) {{
        let message = format!("{{NAME}} does not support {{op}}");
        respond(json!({{"ok": false, "error": {{"message": message, "code": "unsupported"}}}}), 1);
    }}
    // Do the work for `op` here. Logs go to stderr; honour request["context"]["dry_run"].
    respond(json!({{"ok": true, "result": {{}}}}), 0);
}}
"##,
        bin = brand::BIN,
        flag = brand::DESCRIBE_FLAG,
        doc = PROTOCOL_DOC
    )
}
