//! `jig provider`: list providers, scaffold a new one, call an op directly.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context as _, Result, bail};
use clap::{Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::brand;
use crate::config::Config;
use crate::output::{Ctx, emit, error_doc};
use crate::paths;
use crate::providers::{self, Context, Kind, Origin, Provider, Request};
use crate::ui::{self, Paint};

const PROTOCOL_DOC: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/blob/prod/docs/protocol.md");

#[derive(Subcommand)]
pub enum Action {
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
            json!({ "kind": k, "name": name, "origin": origin.label(), "path": path, "ops": ops })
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
                ["kind", "name", "origin", "path"]
                    .map(|k| r[k].as_str().unwrap_or("").to_string())
                    .to_vec()
            })
            .collect();
        format!(
            "{}\n\n{}\n",
            p.title("providers", &rows.len().to_string()),
            ui::indent(&ui::table(p, &["kind", "name", "origin", "path"], &cells))
        )
    })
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
