use std::process::ExitCode;

use anyhow::Result;
use clap::Subcommand;
use serde_json::{Value, json};

use crate::commands::shell::cd_into;
use crate::config::Config;
use crate::output::{Ctx, emit};
use crate::paths::{self, Project};
use crate::ports;
use crate::ui::{self, Paint};
use crate::worktree;

#[derive(Subcommand)]
pub enum Action {
    /// Create a worktree on a branch, copy files, run setup and cd into it
    New {
        /// Branch (and worktree) name
        name: String,
        /// Start a new branch from this ref (default: the base branch)
        #[arg(long)]
        from: Option<String>,
        /// Skip `worktree.setup` and the detected dependency install
        #[arg(long)]
        no_setup: bool,
        /// Only show what would be done
        #[arg(long)]
        dry_run: bool,
    },
    /// List worktrees with their branch, changes and distance from the base branch
    Ls,
    /// Remove a worktree (and its branch if merged)
    Rm {
        /// Worktree name
        name: String,
        /// Remove even with uncommitted changes
        #[arg(long)]
        force: bool,
        /// Keep the branch even if it is merged
        #[arg(long)]
        keep_branch: bool,
        /// Only show what would be done
        #[arg(long)]
        dry_run: bool,
    },
    /// Finish a worktree: stop its dev processes, delete its build output, and remove it if
    /// nothing is unsaved and its branch is merged (exit 1 and say what's unsaved otherwise)
    Done {
        /// Worktree name (default: the one you are in)
        name: Option<String>,
        /// Remove it even if its branch isn't merged (never with unsaved work)
        #[arg(long)]
        remove: bool,
        /// Only show what would be done
        #[arg(long)]
        dry_run: bool,
    },
    /// cd into a worktree (needs `jig init`)
    Cd {
        /// Worktree name
        name: String,
    },
    /// Forget worktrees whose directory was deleted
    Prune {
        /// Only list what would be pruned
        #[arg(long)]
        dry_run: bool,
    },
}

fn project() -> Result<Project> {
    paths::project(&std::env::current_dir()?)
}

pub fn run(ctx: &Ctx, action: Action) -> Result<ExitCode> {
    let project = project()?;
    if let Action::Done {
        name,
        remove,
        dry_run,
    } = action
    {
        let d = worktree::done(&project, name.as_deref(), remove, dry_run)?;
        emit(ctx, &d, || done_text(&d))?;
        return Ok(if d.unsaved.is_some() {
            ExitCode::FAILURE
        } else {
            ExitCode::SUCCESS
        });
    }
    run_other(ctx, project, action).map(|()| ExitCode::SUCCESS)
}

fn done_text(d: &worktree::Done) -> String {
    let p = Paint::out();
    let would = |s: &str| {
        if d.dry_run {
            format!("would {s}")
        } else {
            s.to_string()
        }
    };
    let mark = if d.dry_run {
        p.mark_warn()
    } else {
        p.mark_ok()
    };
    let name = d.path.file_name().map_or_else(
        || d.path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let mut s = format!(
        "{}\n",
        p.title(
            &format!("wt done {name}"),
            if d.dry_run { "dry run" } else { "" }
        )
    );
    for q in &d.stopped {
        s += &format!("  {mark} {} {} (pid {})\n", would("stop"), q.name, q.pid);
    }
    for b in &d.builds {
        s += &format!("  {mark} {} {}\n", would("delete"), b.display());
    }
    match &d.unsaved {
        Some(why) => {
            s += &format!("  {} kept {}: {why}\n", p.mark_bad(), d.path.display());
        }
        None => {
            s += &format!("  {mark} {} {}", would("remove"), d.path.display());
            if let (Some(b), true) = (&d.branch, d.branch_deleted) {
                s += &format!(" and branch {b}");
            }
            s += "\n";
        }
    }
    if !d.dry_run && d.freed > 0 {
        s += &format!(
            "\n  {}\n",
            p.dim(&format!(
                "freed {}",
                crate::util::human_bytes(d.freed as f64)
            ))
        );
    }
    s
}

fn run_other(ctx: &Ctx, project: Project, action: Action) -> Result<()> {
    match action {
        Action::Done { .. } => unreachable!("handled in run"),
        Action::New {
            name,
            from,
            no_setup,
            dry_run,
        } => {
            if dry_run {
                let cfg = Config::load(&project)?;
                let p = worktree::plan(&project, &cfg, &name, from.as_deref(), !no_setup)?;
                return emit(ctx, &p, || {
                    let u = Paint::out();
                    let mut s = format!("{}\n", u.title(&format!("wt new {name}"), "dry run"));
                    s += &format!(
                        "  {}\n",
                        u.row("directory", 9, &p.dir.display().to_string())
                    );
                    s += &if p.branch_exists {
                        format!("  git worktree add {} {}\n", p.dir.display(), p.branch)
                    } else {
                        format!(
                            "  git worktree add -b {} {} {}\n",
                            p.branch,
                            p.dir.display(),
                            p.from
                        )
                    };
                    for c in &p.copies {
                        s += &format!("  copy {c}\n");
                    }
                    for c in &p.setup {
                        s += &format!("  run {}\n", c.join(" "));
                    }
                    s += &format!(
                        "\n  {}\n",
                        u.next(&format!("{} wt new {name}", crate::brand::BIN))
                    );
                    s
                });
            }
            let rec = worktree::create_with(ctx, &project, &name, from.as_deref(), !no_setup)?;
            let block = ports::block_for(&project, &name)?;
            let mut v = serde_json::to_value(&rec)?;
            v["name"] = json!(name);
            v["ports"] = json!(block);
            // Stdout stays the bare path (`cd $(jig wt new x)`); the block goes to stderr.
            if !ctx.json {
                eprintln!("{}", Paint::err().row("ports", 5, &block.range()));
            }
            emit(ctx, &v, || format!("{}\n", rec.path.display()))?;
            cd_into(&rec.path)
        }
        Action::Ls => {
            let all = worktree::list(&project)?;
            emit(ctx, &json!({ "worktrees": all }), || {
                let p = Paint::out();
                let rows: Vec<Vec<String>> = all
                    .iter()
                    .map(|w| {
                        vec![
                            format!("{}{}", w.name, if w.managed { "" } else { " (unmanaged)" }),
                            w.branch.as_deref().unwrap_or("(detached)").to_string(),
                            match w.dirty {
                                Some(0) => "clean".into(),
                                Some(n) => format!("{n} changed"),
                                None => "?".into(),
                            },
                            match (w.ahead, w.behind) {
                                (Some(a), Some(b)) => format!("+{a}/-{b}"),
                                _ => "-".into(),
                            },
                            w.ports.map_or_else(|| "-".into(), |b| b.range()),
                            w.path.display().to_string(),
                        ]
                    })
                    .collect();
                let table = ui::table(
                    p,
                    &["name", "branch", "changes", "vs base", "ports", "path"],
                    &rows,
                );
                format!(
                    "{}\n{}\n",
                    p.title("worktrees", &all.len().to_string()),
                    ui::indent(&table)
                )
            })
        }
        Action::Rm {
            name,
            force,
            keep_branch,
            dry_run,
        } => {
            let r = worktree::remove_with(ctx, &project, &name, force, keep_branch, dry_run)?;
            let key = if dry_run { "would_remove" } else { "removed" };
            emit(ctx, &json!({ key: r }), || {
                let p = Paint::out();
                format!(
                    "{} {} {}{}\n",
                    if dry_run { p.mark_warn() } else { p.mark_ok() },
                    if dry_run { "would remove" } else { "removed" },
                    r.path.display(),
                    match (&r.branch, r.branch_deleted) {
                        (Some(b), true) => format!(" and branch {b}"),
                        _ => String::new(),
                    }
                )
            })
        }
        Action::Cd { name } => {
            let w = worktree::find(&project, &name)?;
            emit(ctx, &json!({"name": w.name, "path": w.path}), || {
                format!("{}\n", w.path.display())
            })?;
            cd_into(&w.path)
        }
        Action::Prune { dry_run } => {
            let pruned = worktree::prune(&project, dry_run)?;
            let v: Value = json!({ "pruned": pruned });
            emit(ctx, &v, || {
                let p = Paint::out();
                pruned
                    .iter()
                    .map(|n| format!("{} pruned {n}\n", p.mark_ok()))
                    .collect()
            })
        }
    }
}
