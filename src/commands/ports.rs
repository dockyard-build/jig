use anyhow::Result;
use clap::{Args, Subcommand};
use serde_json::json;

use crate::output::{Ctx, JigError, emit};
use crate::paths;
use crate::ports::{self, Listener};
use crate::worktree;

#[derive(Args)]
pub struct Opts {
    /// Show every listening port, not just this repo's worktrees and port blocks
    #[arg(long)]
    pub all: bool,
    #[command(subcommand)]
    pub action: Option<Action>,
}

#[derive(Subcommand)]
pub enum Action {
    /// Stop whatever is listening on a port (SIGTERM, then SIGKILL after 3s)
    Free {
        port: u32,
        /// Only show what would be stopped
        #[arg(long)]
        dry_run: bool,
    },
    /// Show (allocating if needed) the port block of a worktree (default: the current one)
    Block {
        /// Worktree name
        worktree: Option<String>,
    },
}

/// Block key for a worktree: "." for the main checkout.
fn key(w: &worktree::WorktreeInfo) -> String {
    if w.main { ".".into() } else { w.name.clone() }
}

pub fn run(ctx: &Ctx, opts: Opts) -> Result<()> {
    let project = paths::project(&std::env::current_dir()?)?;
    match opts.action {
        None => list(ctx, &project, opts.all),
        Some(Action::Free { port, dry_run }) => free(ctx, &project, port, dry_run),
        Some(Action::Block { worktree: name }) => {
            let all = worktree::list(&project)?;
            let w = match name {
                Some(n) if n == "." => all
                    .into_iter()
                    .find(|w| w.main)
                    .ok_or_else(|| JigError::new("unknown_worktree", "no main worktree"))?,
                Some(n) => worktree::find(&project, &n)?,
                None => {
                    let cwd = ports_canon(&std::env::current_dir()?);
                    all.into_iter()
                        .filter(|w| cwd.starts_with(&w.path))
                        .max_by_key(|w| w.path.components().count())
                        .ok_or_else(|| JigError::new("unknown_worktree", "not inside a worktree"))?
                }
            };
            let b = ports::block_for(&project, &key(&w))?;
            emit(ctx, &b, || format!("{}\n", b.range()))
        }
    }
}

fn ports_canon(p: &std::path::Path) -> std::path::PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn list(ctx: &Ctx, project: &paths::Project, all: bool) -> Result<()> {
    let wts: Vec<_> = worktree::list(project)?
        .iter()
        .map(|w| (key(w), w.path.clone()))
        .collect();
    let blocks = ports::blocks(project)?;
    let mut rows: Vec<(Listener, Option<String>)> = ports::listeners()?
        .into_iter()
        .map(|l| {
            let o = ports::owner(&l, &wts, &blocks).map(String::from);
            (l, o)
        })
        .filter(|(_, o)| all || o.is_some())
        .collect();
    rows.sort_by_key(|(l, _)| (l.port, l.pid));
    let doc = json!({
        "listeners": rows.iter().map(|(l, o)| json!({
            "port": l.port, "pid": l.pid, "process": l.process, "cwd": l.cwd, "worktree": o,
        })).collect::<Vec<_>>(),
        "blocks": blocks.iter().map(|(n, b)| json!({
            "worktree": n, "index": b.index, "base": b.base, "size": b.size,
        })).collect::<Vec<_>>(),
    });
    emit(ctx, &doc, || {
        let mut s = String::from("PORT\tPID\tPROCESS\tWORKTREE\tCWD\n");
        for (l, o) in &rows {
            s += &format!(
                "{}\t{}\t{}\t{}\t{}\n",
                l.port,
                l.pid,
                l.process,
                o.as_deref().unwrap_or("-"),
                l.cwd
                    .as_ref()
                    .map_or("-".into(), |c| c.display().to_string())
            );
        }
        s
    })
}

fn free(ctx: &Ctx, project: &paths::Project, port: u32, dry_run: bool) -> Result<()> {
    let found: Vec<Listener> = ports::listeners()?
        .into_iter()
        .filter(|l| l.port == port)
        .collect();
    if found.is_empty() {
        return Err(JigError::new("no_listener", format!("nothing is listening on {port}")).into());
    }
    let mut found = found;
    found.sort_by_key(|l| l.pid);
    found.dedup_by_key(|l| l.pid);
    let pids: Vec<u32> = found.iter().map(|l| l.pid).collect();
    let wts: Vec<_> = worktree::list(project)?
        .iter()
        .map(|w| (key(w), w.path.clone()))
        .collect();
    let blocks = ports::blocks(project)?;
    for l in &found {
        eprintln!(
            "{} (pid {}) on port {}, cwd {}, worktree {}",
            l.process,
            l.pid,
            l.port,
            l.cwd
                .as_ref()
                .map_or("-".into(), |c| c.display().to_string()),
            ports::owner(l, &wts, &blocks).unwrap_or("-")
        );
    }
    for p in &pids {
        ports::check_killable(*p)?;
    }
    if dry_run {
        return emit(ctx, &json!({ "would_kill": pids }), || {
            format!("would stop {} process(es)\n", pids.len())
        });
    }
    if !ctx.yes {
        if !ctx.interactive {
            return Err(JigError::new(
                "confirmation_required",
                format!("stopping what is on port {port} needs confirmation"),
            )
            .with_hint("pass --yes (or --dry-run to preview)")
            .into());
        }
        eprint!("Stop {} process(es)? [y/N] ", pids.len());
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if !matches!(line.trim(), "y" | "Y" | "yes") {
            anyhow::bail!("cancelled");
        }
    }
    let (mut killed, mut released) = (vec![], vec![]);
    for l in &found {
        match ports::kill(l)? {
            ports::Freed::Stopped => killed.push(l.pid),
            ports::Freed::Released => {
                eprintln!("pid {} released port {port} but is still running", l.pid);
                released.push(l.pid);
            }
        }
    }
    emit(
        ctx,
        &json!({ "killed": killed, "released": released }),
        || format!("freed port {port}\n"),
    )
}
