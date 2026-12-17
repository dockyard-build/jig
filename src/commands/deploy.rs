use std::process::Command;

use anyhow::{Result, bail};

use super::{config, run_cmd};
use crate::output::Ctx;

pub fn run(_ctx: &Ctx, provider: Option<String>, prod: bool, args: &[String]) -> Result<()> {
    let provider = match provider {
        Some(p) => p,
        None => config::get("deploy.provider")?.unwrap_or_else(|| "vercel".into()),
    };
    // The provider may come from a project thunk.toml, so it is only ever matched against this
    // fixed allowlist, never run as a free-form command. Both CLIs take `deploy [--prod]`.
    let bin = match provider.as_str() {
        "vercel" | "netlify" => provider.as_str(),
        other => bail!("unknown deploy provider `{other}` (supported: vercel, netlify)"),
    };
    let mut cmd = Command::new(bin);
    cmd.arg("deploy");
    if prod {
        cmd.arg("--prod");
    }
    cmd.args(args);
    eprintln!(
        "Deploying with {bin}{}...",
        if prod { " (production)" } else { "" }
    );
    run_cmd(&mut cmd)
}
