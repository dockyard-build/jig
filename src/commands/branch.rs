use anyhow::Result;
use clap::Subcommand;
use serde_json::json;

use crate::git;
use crate::output::{Ctx, JigError, cancelled, confirm, emit};
use crate::ui::Paint;
use crate::util::git as run_git;

#[derive(Subcommand)]
pub enum Action {
    /// Create a branch and switch to it
    New {
        /// Branch name
        name: String,
        /// Start from this ref (default: the base branch)
        #[arg(long)]
        from: Option<String>,
        /// Validate and show the branch, create nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Delete local branches that are merged into the base branch or whose PR is merged
    Clean {
        /// Only list what would be deleted
        #[arg(long)]
        dry_run: bool,
    },
}

pub fn run(ctx: &Ctx, action: Action) -> Result<()> {
    let root = git::repo_root(&std::env::current_dir()?)?;
    match action {
        Action::New {
            name,
            from,
            dry_run,
        } => {
            if name.starts_with('-')
                || name.contains("@{")
                || !git::git_ok(&root, &["check-ref-format", "--branch", &name])?
            {
                return Err(JigError::new(
                    "invalid_branch_name",
                    format!("`{name}` is not a valid branch name"),
                )
                .with_hint("avoid spaces, `..`, `~`, `^`, `:` and a leading `-`")
                .into());
            }
            if from.as_deref().is_some_and(|f| f.starts_with('-')) {
                return Err(JigError::new("usage", "--from must be a ref, not an option").into());
            }
            let from = match from {
                Some(f) => f,
                None => git::base_branch(&root)?,
            };
            if dry_run {
                return emit(
                    ctx,
                    &json!({"dry_run": true, "would_create": name, "from": from}),
                    || {
                        let p = Paint::out();
                        format!(
                            "{}\n  {name} from {from}\n\n  {}\n",
                            p.title("branch new", "dry run"),
                            p.next(&format!("{} branch new {name}", crate::brand::BIN))
                        )
                    },
                );
            }
            run_git(&["switch", "-c", &name, &from], &root)?;
            emit(ctx, &json!({"branch": name, "from": from}), || {
                format!("{name}\n")
            })
        }
        Action::Clean { dry_run } => clean(ctx, &root, dry_run),
    }
}

/// A branch to delete, and whether only the PR (not git) says it is merged.
struct Candidate {
    name: String,
    squash: bool,
}

fn clean(ctx: &Ctx, root: &std::path::Path, dry_run: bool) -> Result<()> {
    let base = git::base_branch(root)?;
    let current = git::current_branch(root)?;
    let gh = git::gh_available();
    let base_tip = git::rev_parse(root, &format!("refs/heads/{base}"))?;
    let (mut doomed, mut kept) = (Vec::new(), Vec::new());
    for b in git::local_branches(root)? {
        if b == base || Some(&b) == current.as_ref() {
            continue;
        }
        let tip = git::rev_parse(root, &format!("refs/heads/{b}"))?;
        if tip == base_tip {
            continue; // no commits of its own, not merged work
        }
        if git::is_merged(root, &b, &base)? {
            doomed.push(Candidate {
                name: b,
                squash: false,
            });
        } else if gh && git::pr_merged(root, &b, &tip) {
            doomed.push(Candidate {
                name: b,
                squash: true,
            });
        } else {
            kept.push(b);
        }
    }
    let names: Vec<&str> = doomed.iter().map(|c| c.name.as_str()).collect();

    if dry_run {
        return emit(ctx, &json!({"would_delete": names}), || {
            let p = Paint::out();
            if names.is_empty() {
                return format!("{}\n", p.title("branch clean", "nothing to delete"));
            }
            let mut s = format!(
                "{}\n",
                p.title("branch clean", &format!("would delete {}", names.len()))
            );
            for n in &names {
                s += &format!("  {n}\n");
            }
            s += &format!(
                "\n  {}\n",
                p.next(&format!("{} branch clean", crate::brand::BIN))
            );
            s
        });
    }
    if doomed.is_empty() {
        eprintln!("{}", Paint::err().dim("nothing to clean"));
        return emit(ctx, &json!({"deleted": names, "kept": kept}), String::new);
    }
    if ctx.interactive && !ctx.yes {
        for n in &names {
            eprintln!("  {n}");
        }
    }
    if !confirm(ctx, "Delete these branches")? {
        return Err(cancelled());
    }
    let mut deleted = Vec::new();
    for c in &doomed {
        // -D only where a squash merge hides the merge from git; otherwise git double-checks.
        match run_git(
            &["branch", if c.squash { "-D" } else { "-d" }, &c.name],
            root,
        ) {
            Ok(_) => deleted.push(c.name.clone()),
            Err(e) => {
                eprintln!("{} kept {}: {e:#}", Paint::err().mark_warn(), c.name);
                kept.push(c.name.clone());
            }
        }
    }
    emit(ctx, &json!({"deleted": deleted, "kept": kept}), || {
        let p = Paint::out();
        deleted
            .iter()
            .map(|n| format!("{} deleted {n}\n", p.mark_ok()))
            .collect()
    })
}
