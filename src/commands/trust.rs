//! `jig trust`: review and approve the commands a project's jig.toml defines.

use anyhow::Result;
use clap::Args;

use crate::output::{Ctx, emit};
use crate::paths;
use crate::trust::{self, TrustStatus};

#[derive(Args)]
pub struct Opts {
    /// Print the commands and trust state without changing anything
    #[arg(long, conflicts_with = "revoke")]
    show: bool,
    /// Forget trust for this project
    #[arg(long)]
    revoke: bool,
}

pub fn run(ctx: &Ctx, opts: Opts) -> Result<()> {
    let project = paths::project(&std::env::current_dir()?)?;
    let key = trust::key(&project);

    if opts.revoke {
        let revoked = trust::revoke(&project)?;
        return emit(
            ctx,
            &serde_json::json!({ "revoked": revoked, "key": key }),
            || {
                if revoked {
                    "Trust revoked\n".into()
                } else {
                    "Nothing to revoke\n".into()
                }
            },
        );
    }

    let table = trust::load_toml(&project)?;
    let (mut trusted, commands) = match trust::status_of(&project, &table)? {
        TrustStatus::NotNeeded => (true, vec![]),
        TrustStatus::Trusted => (true, trust::command_lines(&table)),
        TrustStatus::Untrusted { commands } | TrustStatus::Changed { commands } => {
            (false, commands)
        }
    };

    if !trusted && !opts.show {
        if !ctx.yes
            && !(ctx.interactive && trust::confirm(&commands, &mut std::io::stdin().lock())?)
        {
            return Err(trust::untrusted_error());
        }
        if ctx.yes && !ctx.json {
            eprintln!("Trusting:\n\n{}\n", commands.join("\n\n"));
        }
        trust::record(&project, &table)?;
        trusted = true;
    }

    emit(
        ctx,
        &serde_json::json!({ "trusted": trusted, "key": key, "commands": commands }),
        || {
            if commands.is_empty() {
                return "No project commands to trust\n".into();
            }
            let head = if trusted { "Trusted" } else { "Not trusted" };
            format!("{head}:\n\n{}\n", commands.join("\n\n"))
        },
    )
}
