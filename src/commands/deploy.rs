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
use crate::ui::Paint;
use crate::util::parse_duration;

#[derive(Args)]
pub struct Opts {
    /// Provider to use; overrides config `deploy.provider`
    #[arg(long, global = true)]
    provider: Option<String>,
    /// Environment to target (passed to the provider as `env`)
    #[arg(long, global = true, value_parser = no_dash)]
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
    Status {
        #[arg(value_parser = no_dash)]
        target: Option<String>,
    },
    /// Poll until a deployment is ready (exit 0), failed (1) or the timeout passes (1)
    Wait {
        #[arg(value_parser = no_dash)]
        target: Option<String>,
        /// Give up after this long (500ms, 10s, 10m, 1h)
        #[arg(long, default_value = "10m", value_parser = parse_duration)]
        timeout: Duration,
        /// Time between polls
        #[arg(long, default_value = "5s", value_parser = parse_duration)]
        interval: Duration,
    },
    /// Show logs, optionally for one deployment
    Logs {
        #[arg(value_parser = no_dash)]
        target: Option<String>,
    },
    /// Roll back, optionally to one deployment
    Rollback {
        #[arg(value_parser = no_dash)]
        target: Option<String>,
    },
}

/// Targets and environments become CLI arguments, so they can't look like flags.
fn no_dash(s: &str) -> Result<String, String> {
    if s.starts_with('-') {
        Err(format!("`{s}` looks like a flag, not a name"))
    } else {
        Ok(s.to_string())
    }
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
    let (provider, origin) = providers::resolve(&cfg, &project, ctx, Kind::Deploy, &name)?;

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
        } else if o.env.is_some()
            && provider
                .as_template()
                .is_some_and(|t| !t.references("deploy", "env"))
        {
            bail!(
                JigError::new(
                    "env_unsupported",
                    format!("deploy provider `{name}` has no way to use --env"),
                )
                .with_hint(
                    "drop --env, or give the provider a `deploy_env` op or an `{{env}}` placeholder"
                )
            );
        }
    }
    let builtin_origin = matches!(origin, providers::Origin::Builtin);
    let call = |op: &str, deadline: Option<Instant>| -> Result<(Value, Vec<Value>)> {
        let mut context = Context::new(ctx, &project, o.dry_run);
        context.deadline = deadline;
        let req = Request::new(Kind::Deploy, op, params.clone(), context);
        let called = provider.call(&req);
        let events = provider.take_events();
        let result = called?;
        if !o.dry_run {
            check_exit(&name, op, &result)?;
        }
        Ok((result, events))
    };
    if !o.dry_run {
        eprintln!(
            "{}",
            Paint::err().dim(&format!("Running {op} with {name}..."))
        );
    }

    if let (
        false,
        Some(Action::Wait {
            timeout, interval, ..
        }),
    ) = (o.dry_run, &o.action)
    {
        return wait(ctx, &name, builtin_origin, call, *timeout, *interval);
    }
    let (result, events) = call(op, None)?;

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
        let (state, raw) = state_of(&name, builtin_origin, &result);
        let doc = json!({ "provider": name, "state": state, "raw": raw });
        return emit(ctx, &doc, || {
            let p = Paint::out();
            let head = format!(
                "{}\n  {}\n",
                p.title("deploy", &name),
                p.row("state", 5, &format!("{} {state}", mark(p, state)))
            );
            match result.get("stdout").and_then(Value::as_str) {
                Some(out) => {
                    let body: String = out
                        .trim_end()
                        .lines()
                        .map(|l| format!("  {}\n", p.dim(l)))
                        .collect();
                    format!("{head}\n{body}")
                }
                None => head,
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
    if let Some(code) = result.get("exit_code")
        && code != &json!(0)
    {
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
    Ok(())
}

/// The normalised state and the raw output (parsed JSON when it is JSON) of a `status` result.
/// Exec providers answer `state` themselves; built-ins are mapped from their CLI's output;
/// anything else is `unknown`.
fn state_of(name: &str, builtin_origin: bool, result: &Value) -> (&'static str, Value) {
    let norm = |s: &str| match s.to_ascii_lowercase().as_str() {
        "ready" => "ready",
        "building" => "building",
        "error" | "failed" | "canceled" | "cancelled" => "error",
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
    let state = if builtin_origin {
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

/// Poll `status` until ready, failed or out of time. Progress goes to stderr. A failed poll
/// counts as `unknown`; three in a row, or a program that can't be started, abort the wait.
fn wait(
    ctx: &Ctx,
    name: &str,
    builtin_origin: bool,
    call: impl Fn(&str, Option<Instant>) -> Result<(Value, Vec<Value>)>,
    timeout: Duration,
    interval: Duration,
) -> Result<()> {
    let start = Instant::now();
    let deadline = start + timeout;
    let mut failures = 0;
    loop {
        let state = match call("status", Some(deadline)) {
            Ok((result, _)) => {
                failures = 0;
                state_of(name, builtin_origin, &result).0
            }
            Err(e) => {
                failures += 1;
                let not_found = e
                    .downcast_ref::<JigError>()
                    .is_some_and(|j| j.code == "program_not_found");
                if not_found || failures >= 3 {
                    bail!(JigError::new("provider_failed", format!("{e:#}")));
                }
                eprintln!(
                    "{} status poll failed ({failures}/3): {e:#}",
                    Paint::err().mark_warn()
                );
                "unknown"
            }
        };
        let elapsed = start.elapsed();
        eprintln!(
            "{}",
            Paint::err().dim(&format!("{name}: {state} ({}s)", elapsed.as_secs()))
        );
        match state {
            "ready" => {
                let doc = json!({
                    "provider": name,
                    "state": state,
                    "elapsed_ms": u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
                });
                return emit(ctx, &doc, || {
                    let p = Paint::out();
                    format!(
                        "{} {}  {}\n",
                        mark(p, state),
                        p.bold(state),
                        p.dim(&format!("{name}, {}s", elapsed.as_secs()))
                    )
                });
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

/// ✓ ready, ✗ error, ! anything still going or unknown.
fn mark(p: Paint, state: &str) -> String {
    match state {
        "ready" => p.mark_ok(),
        "error" => p.mark_bad(),
        _ => p.mark_warn(),
    }
}

fn humantime(d: Duration) -> String {
    match d.as_secs() {
        0 => format!("{}ms", d.as_millis()),
        s => format!("{s}s"),
    }
}
