//! `jig deploy`: run the `deploy` provider (built-in vercel/netlify/fly, a template or a plugin).

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use serde_json::{Value, json};

use crate::config::{self, Config, Scope};
use crate::output::{Ctx, JigError, emit};
use crate::paths;
use crate::providers::{self, Context, Kind, Request};

#[derive(Args)]
pub struct Opts {
    /// Provider to use; overrides config `deploy.provider`
    #[arg(long, global = true)]
    provider: Option<String>,
    /// Environment to target (passed to the provider as `env`)
    #[arg(long, global = true)]
    env: Option<String>,
    /// Deploy to production
    #[arg(long)]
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
    /// Show the project's deployments
    Status,
    /// Show logs, optionally for one deployment
    Logs { target: Option<String> },
    /// Roll back, optionally to one deployment
    Rollback { target: Option<String> },
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
    let (op, target) = match &o.action {
        None => ("deploy", None),
        Some(Action::Status) => ("status", None),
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
    // Providers that define `deploy_prod` get it; others see `params.prod`.
    let mut op = op;
    if o.prod && op == "deploy" {
        params["prod"] = json!(true);
        if provider.ops().iter().any(|p| p == "deploy_prod") {
            op = "deploy_prod";
        }
    }
    let req = Request::new(
        Kind::Deploy,
        op,
        params,
        Context::new(ctx, &project, o.dry_run),
    );
    if !o.dry_run {
        eprintln!("Running {op} with {name}...");
    }
    let called = provider.call(&req);
    let events = provider.take_events();
    let result = called?;

    if o.dry_run {
        let argv = result.get("argv").cloned();
        let doc = json!({ "provider": name, "argv": argv, "result": result });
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

    // A template or built-in reports the CLI's exit status; a failing CLI fails jig.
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
    if ctx.json {
        emit(
            ctx,
            &json!({ "provider": name, "op": op, "result": result, "events": events }),
            String::new,
        )?;
    }
    Ok(())
}
