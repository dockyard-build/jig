//! `jig deploy`: run the `deploy` provider (built-in vercel/netlify/fly, a template or a plugin).

use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::config::{self, Config, Scope};
use crate::output::{Ctx, JigError, emit};
use crate::paths;
use crate::providers::builtin::deploy as builtin;
use crate::providers::{self, Context, Kind, Request};
use crate::util::parse_duration;

#[derive(Args)]
pub struct Opts {
    /// Provider to use; overrides config `deploy.provider`
    #[arg(long, global = true)]
    provider: Option<String>,
    /// Environment to target (passed to the provider as `env`)
    #[arg(long, global = true)]
    env: Option<String>,
    /// Deploy to production
    #[arg(long, global = true, conflicts_with = "env")]
    prod: bool,
    /// Print the command that would run and stop
    #[arg(long, global = true)]
    dry_run: bool,
    #[command(subcommand)]
    action: Option<Action>,
    /// Extra arguments passed to the provider (after `--`)
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Subcommand)]
pub enum Action {
    /// Show a deployment's state (ready, building, error or unknown)
    Status { target: Option<String> },
    /// Poll until a deployment is ready (exit 0), failed (1) or the timeout passes (1)
    Wait {
        target: Option<String>,
        /// Give up after this long (500ms, 10s, 10m, 1h)
        #[arg(long, default_value = "10m", value_parser = parse_duration)]
        timeout: Duration,
        /// Time between polls
        #[arg(long, default_value = "5s", value_parser = parse_duration)]
        interval: Duration,
    },
    /// Show logs, optionally for one deployment
    Logs { target: Option<String> },
    /// Roll back, optionally to one deployment
    Rollback { target: Option<String> },
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
    let (op, target) = match &o.action {
        None => ("deploy", None),
        Some(Action::Status { target } | Action::Wait { target, .. }) => ("status", target.clone()),
        Some(Action::Logs { target }) => ("logs", target.clone()),
        Some(Action::Rollback { target }) => ("rollback", target.clone()),
    };
    let project = paths::project(&std::env::current_dir()?)?;
    let mut cfg = Config::load(&project)?;
    let name = match o.provider {
        Some(p) => p,
        None => {
            let names: Vec<String> = providers::list(&cfg, &project, Some(Kind::Deploy))
                .into_iter()
                .map(|(_, n, _)| n)
                .collect();
            config::ensure(
                ctx,
                &mut cfg,
                &project,
                "deploy.provider",
                "Which deploy provider should this project use?",
                &names,
                Scope::Project,
            )?
        }
    };
    let (provider, _) = providers::resolve(&cfg, &project, ctx, Kind::Deploy, &name)?;

    let mut params = json!({ "args": o.args });
    if let Some(env) = &o.env {
        params["env"] = json!(env);
    }
    if let Some(t) = &target {
        params["target"] = json!(t);
    }
    // Providers that define `deploy_prod` / `deploy_env` get them; others see `params.prod` / `env`.
    let mut op = op;
    if op == "deploy" {
        let has = |v: &str| provider.ops().iter().any(|p| p == v);
        if o.prod {
            params["prod"] = json!(true);
            if has("deploy_prod") {
                op = "deploy_prod";
            }
        } else if o.env.is_some() && has("deploy_env") {
            op = "deploy_env";
        }
    }
    let call = |op: &str| -> Result<(Value, Vec<Value>)> {
        let req = Request::new(
            Kind::Deploy,
            op,
            params.clone(),
            Context::new(ctx, &project, o.dry_run),
        );
        let called = provider.call(&req);
        let events = provider.take_events();
        let result = called?;
        if !o.dry_run {
            check_exit(&name, op, &result)?;
        }
        Ok((result, events))
    };
    if !o.dry_run {
        eprintln!("Running {op} with {name}...");
    }

    if let (
        false,
        Some(Action::Wait {
            timeout, interval, ..
        }),
    ) = (o.dry_run, &o.action)
    {
        return wait(ctx, &name, call, *timeout, *interval);
    }
    let (result, events) = call(op)?;

    if o.dry_run {
        let argv = result.get("argv").cloned();
        let doc = json!({ "provider": name, "argv": argv });
        return emit(ctx, &doc, || {
            match argv.as_ref().and_then(Value::as_array) {
                Some(a) => format!(
                    "{}\n",
                    shlex::try_join(a.iter().filter_map(Value::as_str)).unwrap_or_default()
                ),
                None => format!("{result:#}\n"),
            }
        });
    }

    if op == "status" {
        let (state, raw) = state_of(&name, &result);
        let doc = json!({ "provider": name, "state": state, "raw": raw });
        return emit(ctx, &doc, || {
            match result.get("stdout").and_then(Value::as_str) {
                Some(out) => format!("state: {state}\n{}\n", out.trim_end()),
                None => format!("state: {state}\n"),
            }
        });
    }
    if ctx.json {
        emit(
            ctx,
            &json!({ "provider": name, "op": op, "result": result, "events": events }),
            String::new,
        )?;
    } else if let Some(url) = result.get("url").and_then(Value::as_str) {
        println!("{url}");
    }
    Ok(())
}

/// A template or built-in reports the CLI's exit status; a failing CLI fails jig.
fn check_exit(name: &str, op: &str, result: &Value) -> Result<()> {
    if let Some(code) = result.get("exit_code") {
        if code != &json!(0) {
            let how = code
                .as_i64()
                .map_or("was killed by a signal".to_string(), |c| {
                    format!("exited with {c}")
                });
            bail!(JigError::new(
                "provider_failed",
                format!("deploy provider `{name}` op `{op}` {how}")
            ));
        }
    }
    Ok(())
}

/// The normalised state and the raw output (parsed JSON when it is JSON) of a `status` result.
/// Exec providers answer `state` themselves; built-ins are mapped from their CLI's output;
/// anything else is `unknown`.
fn state_of(name: &str, result: &Value) -> (&'static str, Value) {
    let norm = |s: &str| match s.to_ascii_lowercase().as_str() {
        "ready" => "ready",
        "building" => "building",
        "error" => "error",
        _ => "unknown",
    };
    let Some(out) = result.get("stdout").and_then(Value::as_str) else {
        let state = result
            .get("state")
            .and_then(Value::as_str)
            .map_or("unknown", norm);
        return (state, result.clone());
    };
    let parsed = serde_json::from_str::<Value>(out);
    let state = if matches!(name, "vercel" | "netlify" | "fly") {
        builtin::state(name, out)
    } else {
        parsed
            .as_ref()
            .ok()
            .and_then(|v| v.get("state")?.as_str())
            .map_or("unknown", norm)
    };
    (state, parsed.unwrap_or_else(|_| json!(out)))
}

/// Poll `status` until ready, failed or out of time. Progress goes to stderr.
fn wait(
    ctx: &Ctx,
    name: &str,
    call: impl Fn(&str) -> Result<(Value, Vec<Value>)>,
    timeout: Duration,
    interval: Duration,
) -> Result<()> {
    let start = Instant::now();
    loop {
        let (result, _) = call("status")?;
        let (state, _) = state_of(name, &result);
        let elapsed = start.elapsed();
        eprintln!("{name}: {state} ({}s)", elapsed.as_secs());
        match state {
            "ready" => {
                let doc = json!({
                    "provider": name,
                    "state": state,
                    "elapsed_ms": u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                });
                return emit(ctx, &doc, || format!("state: {state}\n"));
            }
            "error" => bail!(JigError::new(
                "deploy_failed",
                format!("deployment failed on `{name}`")
            )),
            _ if elapsed >= timeout => bail!(JigError::new(
                "timeout",
                format!(
                    "deployment on `{name}` was still {state} after {}",
                    humantime(timeout)
                )
            )),
            _ => std::thread::sleep(interval.min(timeout - elapsed)),
        }
    }
}

fn humantime(d: Duration) -> String {
    match d.as_secs() {
        0 => format!("{}ms", d.as_millis()),
        s => format!("{s}s"),
    }
}
