//! `jig mcp`: jig's read-only commands (and, opted in, a few writes) as MCP tools over stdio.
//!
//! Each tool runs the matching command in-process under `--json` with no prompts and no
//! `--yes`: anything that needs trust or confirmation fails with its normal coded error, which
//! the client gets as a tool result with `isError`. stdout is the protocol channel, so command
//! output is captured (see [`output::capture`]) and children never inherit it.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use anyhow::{Result, anyhow};
use clap::Parser;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, Implementation, JsonObject,
    ListToolsResult, PaginatedRequestParams, ServerCapabilities, ServerConfig, Tool,
    ToolAnnotations,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt};
use serde_json::{Value, json};

use crate::cli::{self, Cli};
use crate::config::{Config, Source};
use crate::output::{self, Ctx, JigError};
use crate::{brand, paths};

/// Tools that only read.
const READ: &[(&str, &str)] = &[
    (
        "status",
        "Branch, distance from upstream, and changed files grouped by area",
    ),
    (
        "wt_ls",
        "Worktrees with their branch, changes, distance from base and port block",
    ),
    (
        "agent_ls",
        "Coding agents with their status, changes, ports and age",
    ),
    (
        "ports",
        "Listening ports owned by this repo's worktrees (all: every listening port) and port blocks",
    ),
    (
        "doctor",
        "Whether the tools this project needs are installed at the right versions",
    ),
    (
        "sys",
        "Disk, memory, CPU, top processes and stale dev clutter (report only)",
    ),
];

/// Tools that write, offered only with global `mcp.allow_writes = true`.
const WRITE: &[(&str, &str)] = &[
    (
        "save",
        "Commit tracked changes (all: untracked files too) with a message",
    ),
    (
        "wt_new",
        "Create a worktree on a branch (from: start ref) and run its setup; jig.toml setup needs a trusted repo, detected installs (package lifecycle scripts) run without trust",
    ),
    (
        "agent_new",
        "Start a coding agent on a task in a new worktree; needs a trusted repo and agent.default or agent",
    ),
];

/// Tools change the process cwd while they run, so they run one at a time.
static RUNNING: Mutex<()> = Mutex::new(());

pub fn run(_ctx: &Ctx) -> Result<()> {
    // `wt new` would otherwise write its cd target into the launching shell's file.
    // SAFETY: no other thread exists yet (the runtime is built below).
    unsafe { std::env::remove_var(format!("{}CD_FILE", brand::ENV_PREFIX)) };
    let server = Server {
        allow_writes: allow_writes()?,
        home: std::env::current_dir()?,
    };
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let service = server
                .serve(rmcp::transport::stdio())
                .await
                .map_err(|e| anyhow!("mcp: {e}"))?;
            service.waiting().await?;
            Ok(())
        })
}

/// `mcp.allow_writes` from the global config file only: a repo or its environment can't opt in.
fn allow_writes() -> Result<bool> {
    let cfg = Config::from_parts(paths::config_file()?, None, Default::default())?;
    Ok(cfg
        .table("mcp", Source::Global)
        .and_then(|t| t.get("allow_writes")?.as_bool())
        .unwrap_or(false))
}

#[derive(Clone)]
struct Server {
    allow_writes: bool,
    /// Where the server started: the default `cwd`.
    home: PathBuf,
}

fn schema(props: Value, required: &[&str]) -> Arc<JsonObject> {
    let mut p = json!({
        "cwd": { "type": "string", "description": "Directory to run in (default: the server's)" }
    });
    p.as_object_mut()
        .unwrap()
        .extend(props.as_object().cloned().unwrap_or_default());
    let s = json!({ "type": "object", "properties": p, "required": required });
    Arc::new(s.as_object().cloned().unwrap())
}

fn tool_schema(name: &str) -> Arc<JsonObject> {
    let s = |d: &str| json!({ "type": "string", "description": d });
    let b = |d: &str| json!({ "type": "boolean", "description": d });
    match name {
        "ports" => schema(json!({ "all": b("Every listening port") }), &[]),
        "save" => schema(
            json!({ "message": s("Commit message"), "all": b("Also stage untracked files") }),
            &["message"],
        ),
        "wt_new" => schema(
            json!({ "name": s("Branch and worktree name"), "from": s("Start a new branch from this ref") }),
            &["name"],
        ),
        "agent_new" => schema(
            json!({
                "task": s("What the agent should do"),
                "agent": s("Agent provider (default: config agent.default)"),
                "auto": b("Run unattended with the agent's headless mode"),
                "from": s("Start the branch from this ref"),
                "name": s("Name for the agent"),
            }),
            &["task"],
        ),
        _ => schema(json!({}), &[]),
    }
}

impl Server {
    fn tools(&self) -> Vec<Tool> {
        let read = READ.iter().map(|(n, d)| {
            Tool::new(*n, *d, tool_schema(n)).with_annotations(ToolAnnotations::from_raw(
                None,
                Some(true),
                None,
                None,
                None,
            ))
        });
        let write = WRITE
            .iter()
            .filter(|_| self.allow_writes)
            .map(|(n, d)| Tool::new(*n, *d, tool_schema(n)));
        read.chain(write).collect()
    }

    /// Run one tool to its JSON document and whether its command succeeded, or the coded error.
    fn call(&self, name: &str, args: &JsonObject) -> Result<(Value, bool)> {
        let is_write = WRITE.iter().any(|(n, _)| *n == name);
        if is_write && !self.allow_writes {
            return Err(JigError::new(
                "writes_disabled",
                format!("`{name}` is a write tool and writes are off"),
            )
            .with_hint(format!(
                "set it in the global config: {} config set mcp.allow_writes true",
                brand::BIN
            ))
            .into());
        }
        let argv = argv(name, args)?;
        let cwd = match args.get("cwd") {
            None | Some(Value::Null) => self.home.clone(),
            Some(Value::String(s)) => self.home.join(s),
            Some(_) => return Err(usage("`cwd` must be a string")),
        };
        if !cwd.is_dir() {
            return Err(usage(format!("`cwd` {} is not a directory", cwd.display())));
        }
        let cli = Cli::try_parse_from(argv).map_err(|e| usage(e.to_string()))?;
        // ponytail: one process-wide cwd, so tool calls are serialised; per-call cwd would
        // need every command to take its directory as an argument.
        let _guard = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        in_dir(&cwd, || {
            let (res, doc) = output::capture(|| cli::run(cli));
            res.map(|code| (doc.unwrap_or_else(|| json!({})), code == ExitCode::SUCCESS))
        })
    }
}

fn usage(msg: impl Into<String>) -> anyhow::Error {
    JigError::new("usage", msg).into()
}

/// Run `f` with the process cwd set to `dir`; the old cwd comes back even if `f` panics.
fn in_dir<R>(dir: &Path, f: impl FnOnce() -> Result<R>) -> Result<R> {
    struct Restore(PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            if let Err(e) = std::env::set_current_dir(&self.0) {
                eprintln!("warning: could not return to {}: {e}", self.0.display());
            }
        }
    }
    let _back = Restore(std::env::current_dir()?);
    std::env::set_current_dir(dir)?;
    f()
}

/// The jig command line for a tool call. Values go in `--flag=value` form and positionals after
/// `--`, so no argument can turn into a flag.
fn argv(name: &str, args: &JsonObject) -> Result<Vec<String>> {
    let str_arg = |k: &str| -> Result<Option<String>> {
        match args.get(k) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) => Ok(Some(s.clone())),
            Some(_) => Err(usage(format!("`{k}` must be a string"))),
        }
    };
    let flag = |k: &str| -> Result<bool> {
        match args.get(k) {
            None | Some(Value::Null) => Ok(false),
            Some(Value::Bool(b)) => Ok(*b),
            Some(_) => Err(usage(format!("`{k}` must be a boolean"))),
        }
    };
    let required = |k: &str| str_arg(k)?.ok_or_else(|| usage(format!("`{k}` is required")));
    let opt = |k: &str| -> Result<Vec<String>> {
        Ok(str_arg(k)?
            .map(|v| format!("--{k}={v}"))
            .into_iter()
            .collect())
    };
    let switch = |k: &str| -> Result<Vec<String>> {
        Ok(if flag(k)? {
            vec![format!("--{k}")]
        } else {
            vec![]
        })
    };
    let words = |w: &[&str]| w.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mut v = words(&[brand::BIN, "--json"]);
    match name {
        "status" | "doctor" | "sys" => v.push(name.into()),
        "wt_ls" => v.extend(words(&["wt", "ls"])),
        "agent_ls" => v.extend(words(&["agent", "ls"])),
        "ports" => {
            v.push("ports".into());
            v.extend(switch("all")?);
        }
        "save" => {
            v.push("save".into());
            v.extend(switch("all")?);
            v.extend(["--".into(), required("message")?]);
        }
        "wt_new" => {
            v.extend(words(&["wt", "new"]));
            v.extend(opt("from")?);
            v.extend(["--".into(), required("name")?]);
        }
        "agent_new" => {
            v.extend(words(&["agent", "new"]));
            for k in ["agent", "from", "name"] {
                v.extend(opt(k)?);
            }
            v.extend(switch("auto")?);
            v.extend(["--".into(), required("task")?]);
        }
        _ => {
            return Err(JigError::new("unknown_tool", format!("no tool named `{name}`")).into());
        }
    }
    Ok(v)
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(brand::BIN, env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
                "{} dev tools. Every tool takes an optional `cwd` (the project directory) and returns {}'s JSON document; errors carry {{\"error\":{{message,code,hint}}}}.",
                brand::BIN,
                brand::BIN
            ))
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools()))
    }

    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools().into_iter().find(|t| t.name == name)
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let server = self.clone();
        let name = request.name.to_string();
        let args = request.arguments.unwrap_or_default();
        let res = tokio::task::spawn_blocking(move || server.call(&name, &args))
            .await
            .map_err(|e| ErrorData::internal_error(e.to_string(), None))?;
        Ok(match res {
            Ok((doc, true)) => CallToolResult::structured(doc),
            Ok((doc, false)) => CallToolResult::structured_error(doc),
            Err(e) => CallToolResult::structured_error(output::error_doc(&e)),
        }
        .into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(v: Value) -> JsonObject {
        v.as_object().cloned().unwrap()
    }

    #[test]
    fn values_never_become_flags() {
        let v = argv(
            "agent_new",
            &obj(json!({"task": "--yes", "from": "-x", "auto": true})),
        )
        .unwrap();
        assert_eq!(
            v,
            [
                "jig",
                "--json",
                "agent",
                "new",
                "--from=-x",
                "--auto",
                "--",
                "--yes"
            ]
        );
        let e = argv("save", &obj(json!({}))).unwrap_err();
        assert_eq!(output::error_doc(&e)["error"]["code"], "usage");
        assert!(argv("ports", &obj(json!({"all": "yes"}))).is_err());
    }
}
