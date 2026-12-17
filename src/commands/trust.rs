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
    let key = project.trust_key();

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

    let (mut trusted, commands) = match trust::status(&project)? {
        TrustStatus::NotNeeded => (true, vec![]),
        TrustStatus::Trusted => (true, trust::command_lines(&trust::load_toml(&project)?)),
        TrustStatus::Untrusted { commands } | TrustStatus::Changed { commands } => {
            (false, commands)
        }
    };

    if !trusted && !opts.show {
        if !ctx.yes {
            if !ctx.interactive {
                return Err(crate::output::hint(
                    crate::output::JigError::new("untrusted", "not interactive; can't ask").into(),
                    format!("pass --yes: `{} trust --yes`", crate::brand::BIN),
                ));
            }
            if !trust::confirm(&commands)? {
                eprintln!("Not trusted");
                return emit(
                    ctx,
                    &serde_json::json!({ "trusted": false, "key": key, "commands": commands }),
                    String::new,
                );
            }
        }
        trust::record(&project)?;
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
