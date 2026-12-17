use anyhow::{Result, anyhow};
use clap::Args;
use serde_json::json;

use crate::git::{self, ChangeKind};
use crate::output::{Ctx, JigError, emit};
use crate::util::git as run_git;

#[derive(Args)]
pub struct Opts {
    /// Show what would happen without changing anything
    #[arg(long)]
    pub dry_run: bool,
}

pub fn sync(ctx: &Ctx, o: Opts) -> Result<()> {
    let root = git::repo_root(&std::env::current_dir()?)?;
    let base = git::base_branch(&root)?;
    let branch = git::current_branch(&root)?.ok_or_else(|| {
        JigError::new("detached_head", "HEAD is detached, nothing to sync")
            .with_hint("git switch <branch>")
    })?;
    let on_base = branch == base;
    let onto = format!("origin/{base}");
    let action = if on_base { "fast-forward" } else { "rebase" };

    if o.dry_run {
        return emit(
            ctx,
            &json!({"dry_run": true, "branch": branch, "base": base, "action": action}),
            || format!("would fetch origin and {action} {branch} onto {onto}\n"),
        );
    }
    if git::changes(&root)?
        .iter()
        .any(|c| c.kind != ChangeKind::Untracked)
    {
        return Err(JigError::new("dirty_tree", "you have uncommitted changes")
            .with_hint(format!("`{} save` or `git stash`", crate::brand::BIN))
            .into());
    }
    eprintln!("fetching origin");
    run_git(&["fetch", "origin"], &root)?;

    let res = if on_base {
        run_git(&["merge", "--ff-only", &onto], &root)
    } else {
        run_git(&["rebase", &onto], &root)
    };
    if let Err(e) = res {
        if git::rebase_in_progress(&root) {
            return Err(
                JigError::new("rebase_conflict", "rebase stopped on a conflict")
                    .with_hint("resolve, then git rebase --continue (or --abort)")
                    .into(),
            );
        }
        if on_base {
            return Err(not_ff());
        }
        return Err(e);
    }
    emit(
        ctx,
        &json!({"branch": branch, "base": base, "action": action}),
        || format!("{branch} is up to date with {onto}\n"),
    )
}

fn not_ff() -> anyhow::Error {
    JigError::new(
        "not_fast_forward",
        "can't fast-forward, the branches have diverged",
    )
    .with_hint(format!("{} sync", crate::brand::BIN))
    .into()
}

pub fn pull(ctx: &Ctx) -> Result<()> {
    let root = git::repo_root(&std::env::current_dir()?)?;
    match run_git(&["pull", "--ff-only"], &root) {
        Ok(_) => emit(ctx, &json!({"pulled": true}), || "up to date\n".into()),
        Err(e) if format!("{e:#}").to_lowercase().contains("fast-forward") => Err(not_ff()),
        Err(e) => Err(anyhow!(e)),
    }
}
