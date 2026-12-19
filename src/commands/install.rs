//! `jig install <tool>[@version]`: install a tool with a toolchain provider.

use anyhow::Result;
use clap::Args;
use serde_json::json;

use crate::config::Config;
use crate::output::{Ctx, emit};
use crate::paths;
use crate::toolchain;
use crate::ui::Paint;

#[derive(Args)]
pub struct Opts {
    /// Tool to install, optionally pinned: node, node@20, rust@1.85, pnpm@9
    tool: String,
    /// Print what would run and stop
    #[arg(long)]
    dry_run: bool,
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
    let (tool, version) = match o.tool.split_once('@') {
        Some((t, v)) => (t, Some(v)),
        None => (o.tool.as_str(), None),
    };
    let project = paths::project(&std::env::current_dir()?)?;
    let cfg = Config::load(&project)?;
    let install = toolchain::prepare(ctx, &cfg, &project, tool, version)?;
    let steps: Vec<_> = install
        .steps
        .iter()
        .map(|s| json!({ "op": s.op, "argv": s.argv }))
        .collect();
    if o.dry_run {
        return emit(
            ctx,
            &json!({ "tool": tool, "provider": install.name, "steps": steps }),
            || {
                install
                    .steps
                    .iter()
                    .map(|s| format!("{}\n", toolchain::show(s.argv.as_deref())))
                    .collect()
            },
        );
    }
    eprintln!(
        "{}",
        Paint::err().dim(&format!("Installing {tool} with {}...", install.name))
    );
    install.run()?;
    emit(
        ctx,
        &json!({ "tool": tool, "provider": install.name, "steps": steps, "ok": true }),
        || {
            let p = Paint::out();
            format!(
                "{} {}  {}\n",
                p.mark_ok(),
                p.bold(&format!("Installed {tool}")),
                p.dim(&format!("with {}", install.name))
            )
        },
    )
}
