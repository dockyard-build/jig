use anyhow::{Result, anyhow};
use clap::Args;
use serde_json::json;

use crate::git::{self, ChangeKind};
use crate::output::{Ctx, JigError, emit};
use crate::ui::Paint;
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
            || {
                let p = Paint::out();
                format!(
                    "{}\n  fetch origin, then {action} {branch} onto {onto}\n\n  {}\n",
                    p.title("sync", "dry run"),
                    p.next(&format!("{} sync", crate::brand::BIN))
                )
            },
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
    eprintln!("{}", Paint::err().dim("fetching origin"));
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
            return Err(JigError::new(
                "not_fast_forward",
                "can't fast-forward, the branches have diverged",
            )
            .with_hint(format!(
                "your local {base} has diverged from {onto}; rebase or reset it manually"
            ))
            .into());
        }
        return Err(e);
    }
    emit(
        ctx,
        &json!({"branch": branch, "base": base, "action": action}),
        || {
            let p = Paint::out();
            format!("{} {branch} is up to date with {onto}\n", p.mark_ok())
        },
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
    let before = git::rev_parse(&root, "HEAD").ok();
    // LC_ALL=C so the message match below works in any locale.
    let out = crate::util::git_cmd()
        .args(["pull", "--ff-only"])
        .env("LC_ALL", "C")
        .current_dir(&root)
        .output()
        .map_err(|e| anyhow!("failed to run `git`: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        if err.to_lowercase().contains("fast-forward") {
            return Err(not_ff());
        }
        return Err(anyhow!("`git pull --ff-only` failed: {}", err.trim()));
    }
    let updated = before != git::rev_parse(&root, "HEAD").ok();
    emit(ctx, &json!({"pulled": true, "updated": updated}), || {
        let p = Paint::out();
        let msg = if updated { "updated" } else { "up to date" };
        format!("{} {msg}\n", p.mark_ok())
    })
}
