use std::process::Command;

use anyhow::{Result, bail};

use crate::config::Config;
use crate::output::Ctx;
use crate::util::run_cmd;

pub fn run(_ctx: &Ctx, provider: Option<String>, prod: bool, args: &[String]) -> Result<()> {
    let provider = match provider {
        Some(p) => p,
        None => Config::load_cwd()?
            .get_str("deploy.provider")
            .unwrap_or_else(|| "vercel".into()),
    };
    // The provider may come from a project jig.toml, so it is only ever matched against this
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
