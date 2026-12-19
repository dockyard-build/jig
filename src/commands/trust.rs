//! `jig trust`: review and approve the commands a project's jig.toml defines.

use anyhow::Result;
use clap::Args;

use crate::output::{Ctx, emit};
use crate::paths;
use crate::trust::{self, TrustStatus};
use crate::ui::Paint;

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
                let p = Paint::out();
                if revoked {
                    format!("{} trust revoked\n", p.mark_ok())
                } else {
                    format!("{}\n", p.title("trust", "nothing to revoke"))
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
            eprintln!(
                "{}\n\n{}\n",
                Paint::err().heading("Trusting"),
                commands.join("\n\n")
            );
        }
        trust::record(&project, &table)?;
        trusted = true;
    }

    emit(
        ctx,
        &serde_json::json!({ "trusted": trusted, "key": key, "commands": commands }),
        || {
            let p = Paint::out();
            if commands.is_empty() {
                return format!("{}\n", p.title("trust", "no project commands to trust"));
            }
            let (mark, head) = if trusted {
                (p.mark_ok(), "trusted")
            } else {
                (p.mark_warn(), "not trusted")
            };
            let mut s = format!("{}\n", p.title("trust", head));
            for c in &commands {
                s += &format!("\n  {mark} {}", c.replace('\n', "\n    "));
            }
            s.push('\n');
            if !trusted {
                s += &format!("\n  {}\n", p.next(&format!("{} trust", crate::brand::BIN)));
            }
            s
        },
    )
}
