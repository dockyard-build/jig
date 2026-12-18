//! From an agent provider to the command jig runs: which agent, which mode, and the launch spec.

use std::fmt;
use std::path::PathBuf;

use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::config::{self, Config, Scope};
use crate::output::{Ctx, JigError};
use crate::paths::Project;
use crate::providers::{self, Context, Kind, Origin, Provider, Request};
use crate::{brand, plugins};

const BUILTINS: &[&str] = &["claude", "codex", "aider"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Supervised,
    Auto,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Mode::Supervised => "supervised",
            Mode::Auto => "auto",
        })
    }
}

/// What the provider asked jig to run.
#[derive(Debug, Clone, Serialize)]
pub struct Spec {
    pub argv: Vec<String>,
    pub env: Vec<(String, String)>,
    pub cwd: Option<PathBuf>,
    /// Write the prompt to a file and pass its path as `JIG_PROMPT_FILE`.
    pub prompt_file: bool,
}

pub fn on_path(prog: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|p| std::env::split_paths(&p).any(|d| plugins::is_executable(&d.join(prog))))
}

/// `agent.default`, asking in a TTY (offering the built-ins that are installed).
pub fn default_agent(ctx: &Ctx, cfg: &mut Config, project: &Project) -> Result<String> {
    if let Some(v) = cfg.get_str("agent.default") {
        return Ok(v);
    }
    if !ctx.interactive {
        return Err(JigError::new("config_missing", "no default agent is set")
            .with_hint(format!("{} config set agent.default <name>", brand::BIN))
            .into());
    }
    let installed: Vec<String> = BUILTINS
        .iter()
        .filter(|b| on_path(b))
        .map(|b| b.to_string())
        .collect();
    let options = if installed.is_empty() {
        BUILTINS.iter().map(|b| b.to_string()).collect()
    } else {
        installed
    };
    config::ensure(
        ctx,
        cfg,
        project,
        "agent.default",
        &format!(
            "Which coding agent should {} launch by default?",
            brand::BIN
        ),
        &options,
        Scope::Global,
    )
}

/// `--auto`, else `agent.<name>.auto = true` in global config.
pub fn mode(cfg: &Config, name: &str, auto: bool) -> Mode {
    let configured = cfg
        .get_global(&format!("agent.{name}.auto"))
        .is_some_and(|v| v.as_bool() == Some(true) || v.as_str() == Some("true"));
    if auto || configured {
        Mode::Auto
    } else {
        Mode::Supervised
    }
}

fn unsupported_mode(name: &str, mode: Mode) -> anyhow::Error {
    JigError::new(
        "unsupported_mode",
        format!("agent provider `{name}` doesn't support {mode} mode"),
    )
    .into()
}

/// Fails early (before anything is created) when a template provider lacks the mode.
pub fn check_mode(provider: &dyn Provider, mode: Mode) -> Result<()> {
    if provider.as_template().is_some() && !provider.ops().contains(&format!("launch_{mode}")) {
        return Err(unsupported_mode(provider.name(), mode));
    }
    Ok(())
}

/// Ask the provider for its launch spec. `port` is None only for a dry run.
#[allow(clippy::too_many_arguments)]
pub fn spec(
    ctx: &Ctx,
    cfg: &Config,
    project: &Project,
    provider: &dyn Provider,
    origin: &Origin,
    prompt: &str,
    mode: Mode,
    worktree: &std::path::Path,
    port: Option<u32>,
    dry_run: bool,
) -> Result<Spec> {
    let name = provider.name().to_string();
    let params = json!({ "prompt": prompt, "mode": mode, "worktree": worktree, "port": port });
    let context = Context::new(ctx, project, dry_run);
    let mut spec = match provider.as_template() {
        Some(t) => {
            check_mode(provider, mode)?;
            let req = Request::new(Kind::Agent, &format!("launch_{mode}"), params, context);
            Spec {
                argv: t.plan(&req)?,
                env: t.env(&req)?,
                cwd: None,
                prompt_file: false,
            }
        }
        None => {
            let req = Request::new(Kind::Agent, "launch", params, context);
            let called = provider.call(&req);
            let _ = provider.take_events();
            parse(&name, &called?)?
        }
    };
    if spec.argv.is_empty() {
        bail!("agent provider `{name}` returned an empty argv");
    }
    // `agent.<name>.cmd` (global only) picks the program for a built-in.
    if *origin == Origin::Builtin
        && let Some(cmd) = cfg.get_global_str(&format!("agent.{name}.cmd"))
    {
        spec.argv[0] = cmd;
    }
    Ok(spec)
}

fn parse(name: &str, v: &Value) -> Result<Spec> {
    let bad = |what: &str| anyhow!("agent provider `{name}` launch result: {what}");
    let argv = v["argv"]
        .as_array()
        .ok_or_else(|| bad("`argv` must be an array of strings"))?
        .iter()
        .map(|a| a.as_str().map(String::from))
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| bad("`argv` must be an array of strings"))?;
    let env = match &v["env"] {
        Value::Null => vec![],
        Value::Object(m) => m
            .iter()
            .map(|(k, x)| x.as_str().map(|x| (k.clone(), x.to_string())))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| bad("`env` values must be strings"))?,
        _ => return Err(bad("`env` must be an object")),
    };
    // Names reach `env NAME=value …`: anything else could be read as an option or command.
    let ok_name = |k: &str| {
        let mut c = k.chars();
        c.next()
            .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
            && c.all(|x| x.is_ascii_alphanumeric() || x == '_')
    };
    if let Some((k, _)) = env.iter().find(|(k, _)| !ok_name(k)) {
        return Err(bad(&format!(
            "`{k}` is not a valid environment variable name"
        )));
    }
    let cwd = match &v["cwd"] {
        Value::Null => None,
        Value::String(s) => Some(PathBuf::from(s)),
        _ => return Err(bad("`cwd` must be a string")),
    };
    Ok(Spec {
        argv,
        env,
        cwd,
        prompt_file: v["prompt_file"].as_bool().unwrap_or(false),
    })
}

/// Resolve the agent provider `name`.
pub fn resolve(
    ctx: &Ctx,
    cfg: &Config,
    project: &Project,
    name: &str,
) -> Result<(Box<dyn Provider>, Origin)> {
    providers::resolve(cfg, project, ctx, Kind::Agent, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_launch_results() {
        let s = parse(
            "x",
            &json!({"argv": ["a", "b c"], "env": {"K": "v"}, "cwd": "/w", "prompt_file": true}),
        )
        .unwrap();
        assert_eq!(s.argv, ["a", "b c"]);
        assert_eq!(s.env, [("K".to_string(), "v".to_string())]);
        assert_eq!(s.cwd, Some(PathBuf::from("/w")));
        assert!(s.prompt_file);
        assert!(parse("x", &json!({"argv": "a"})).is_err());
        assert!(parse("x", &json!({"argv": ["a"], "env": {"K": 1}})).is_err());
        assert!(parse("x", &json!({"argv": ["a"], "env": {"-i": "x"}})).is_err());
        assert!(parse("x", &json!({"argv": ["a"], "env": {"A=B": "x"}})).is_err());
    }
}
