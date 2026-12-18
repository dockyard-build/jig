//! `jig reclaim`: report worktrees and build output that could be removed, and how safely;
//! `--apply` or an interactive pick removes them.

use std::fmt::Write as _;
use std::io::{BufRead, Write as _};
use std::path::PathBuf;

use anyhow::Result;
use clap::{Args, Subcommand, ValueEnum};
use serde::Serialize;
use serde_json::Value;

use crate::config::Config;
use crate::output::{Ctx, JigError, confirm, emit};
use crate::reclaim::{
    self, Class, ItemKind, Only, Outcome, Pick, Report, ScanOpts, Selection, free_bytes,
};
use crate::util::{human_bytes, printable};

#[derive(Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct Opts {
    #[command(subcommand)]
    pub action: Option<Action>,
    /// Only report worktrees, or only build output
    #[arg(long, value_enum)]
    pub only: Option<OnlyArg>,
    /// Remove every safe item (and each --force'd one); without it this is a report
    #[arg(long)]
    pub apply: bool,
    /// Also remove this review item (repeatable). Kept items are never removed
    #[arg(long, value_name = "PATH")]
    pub force: Vec<PathBuf>,
    /// With --apply: show what would be removed and change nothing
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Subcommand)]
pub enum Action {
    /// Print the log of what reclaim removed
    Log,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum OnlyArg {
    Worktrees,
    Builds,
}

#[derive(Serialize)]
struct Applied<'a> {
    #[serde(flatten)]
    report: &'a Report,
    dry_run: bool,
    actions: Vec<Outcome>,
    /// What the scan estimated the removed items would free.
    estimate: u64,
    /// Change in free bytes across the whole run.
    freed_bytes: i64,
}

fn usage(msg: impl Into<String>) -> anyhow::Error {
    JigError::new("usage", msg).into()
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
    if let Some(Action::Log) = o.action {
        return log(ctx);
    }
    let s = super::sys::settings(&Config::load_cwd()?)?;
    if !ctx.json {
        eprintln!("scanning worktrees and build output...");
    }
    let opts = ScanOpts {
        depth: s.depth,
        only: o.only.map(|o| match o {
            OnlyArg::Worktrees => Only::Worktrees,
            OnlyArg::Builds => Only::Builds,
        }),
        budget: None,
        prs: true,
        cache_sizes: false,
    };
    let report = reclaim::scan(&s.roots, s.stale_days, &opts)?;
    let mut forced = vec![];
    for f in &o.force {
        let p = f.canonicalize().unwrap_or_else(|_| f.clone());
        if !report.items.iter().any(|i| i.path == p) {
            return Err(usage(format!(
                "--force {}: not an item of this report",
                f.display()
            )));
        }
        forced.push(p);
    }
    let mut picked = false; // the report was printed before an interactive pick
    let pick = if o.apply || ctx.yes {
        Pick::AllSafe
    } else if ctx.interactive && !o.dry_run {
        print!("{}", render(&report));
        picked = true;
        match ask_pick(&report, &forced)? {
            Some(p) if !p.is_empty() => Pick::Indices(p),
            _ => {
                eprintln!("nothing removed");
                return Ok(());
            }
        }
    } else {
        return emit(ctx, &report, || render(&report));
    };
    // Running processes can't be checked: only a person at a terminal may say go for the
    // forced items (worktrees and build folders alike).
    let unchecked_ok = !report.in_use_checked
        && !forced.is_empty()
        && ctx.interactive
        && !o.dry_run
        && confirm(
            &Ctx {
                yes: false,
                ..ctx.clone()
            },
            "Running processes can't be listed, so the forced items may be in use. Remove them anyway",
        )?;
    let sel = Selection {
        pick,
        forced,
        unchecked_ok,
    };
    // ponytail: whole-run delta measured on the first root's volume; per-volume sums if roots
    // ever span disks.
    let vol = report.roots.first().cloned();
    let before = vol.as_ref().and_then(|v| free_bytes(v).ok());
    let actions = reclaim::apply(&report, &sel, o.dry_run)?;
    let after = vol.as_ref().and_then(|v| free_bytes(v).ok());
    let done = |a: &&Outcome| a.result == "removed" || a.result == "would remove";
    let applied = Applied {
        report: &report,
        dry_run: o.dry_run,
        estimate: actions.iter().filter(done).map(|a| a.estimate).sum(),
        freed_bytes: match (before, after) {
            (Some(b), Some(a)) => a as i64 - b as i64,
            _ => 0,
        },
        actions,
    };
    emit(ctx, &applied, || {
        let mut out = if picked {
            String::new() // the report was printed before the pick
        } else {
            render(&report)
        };
        out.push_str(&render_actions(&applied));
        out
    })
}

/// Number the safe (and --force'd) items, read a pick on stdin; None/empty = cancel.
fn ask_pick(r: &Report, forced: &[PathBuf]) -> Result<Option<Vec<usize>>> {
    let cands: Vec<usize> = (0..r.items.len())
        .filter(|&n| r.items[n].class == Class::Safe || forced.contains(&r.items[n].path))
        .collect();
    if cands.is_empty() {
        eprintln!("nothing is safe to remove");
        return Ok(None);
    }
    eprintln!("\nRemove which? (numbers like 1,3-5, `all`, empty to cancel)");
    for (k, &n) in cands.iter().enumerate() {
        let i = &r.items[n];
        eprintln!(
            "  {:>3}) {:>9}  {:<6}  {}",
            k + 1,
            b(i.reclaimable),
            label(i.class),
            printable(&i.path.display().to_string())
        );
    }
    eprint!("> ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let picked = reclaim::parse_pick(&line, cands.len())
        .ok_or_else(|| usage(format!("can't read the pick {:?}", line.trim())))?;
    Ok(Some(picked.into_iter().map(|k| cands[k]).collect()))
}

fn render_actions(a: &Applied) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "\n{}", if a.dry_run { "Would do" } else { "Done" });
    if a.actions.is_empty() {
        let _ = writeln!(out, "  nothing selected");
    }
    for o in &a.actions {
        let _ = writeln!(
            out,
            "  {:>9}  {}  {}",
            b(o.estimate),
            printable(&o.result),
            printable(&o.path.display().to_string())
        );
    }
    if a.dry_run {
        let _ = writeln!(out, "would free about {}", b(a.estimate));
    } else {
        let freed = if a.freed_bytes < 0 {
            format!("-{}", b(a.freed_bytes.unsigned_abs()))
        } else {
            b(a.freed_bytes as u64)
        };
        let _ = writeln!(
            out,
            "freed {freed} on disk (estimated {}); logged to `{} reclaim log`",
            b(a.estimate),
            crate::brand::BIN
        );
    }
    out
}

fn log(ctx: &Ctx) -> Result<()> {
    let p = reclaim::log_path()?;
    let text = match std::fs::read_to_string(&p) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let lines: Vec<Value> = text
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    emit(ctx, &lines, || {
        if lines.is_empty() {
            return "nothing removed yet\n".into();
        }
        let mut out = String::new();
        for l in &lines {
            let s = |k: &str| l[k].as_str().unwrap_or("").to_string();
            let _ = writeln!(
                out,
                "{}  {:>9}  {:<18}  {}  {}{}",
                s("time"),
                b(l["estimate"].as_u64().unwrap_or(0)),
                s("kind"),
                printable(&s("result")),
                printable(&s("path")),
                l["branch"]
                    .as_str()
                    .map_or(String::new(), |b| format!(" ({})", printable(b))),
            );
        }
        out
    })
}

fn label(c: Class) -> &'static str {
    match c {
        Class::Keep => "keep",
        Class::Review => "review",
        Class::Safe => "safe",
    }
}

fn b(n: u64) -> String {
    human_bytes(n as f64)
}

fn render(r: &Report) -> String {
    let mut out = String::new();
    let roots: Vec<String> = r.roots.iter().map(|p| p.display().to_string()).collect();
    let _ = writeln!(
        out,
        "{} repo(s) under {} in {}s; idle = untouched for {}+ days",
        r.repos,
        printable(&roots.join(", ")),
        r.seconds,
        r.idle_days
    );
    let totals: Vec<String> = reclaim::totals(r)
        .into_iter()
        .map(|(c, n, bytes)| format!("{} {} ({n})", label(c), b(bytes)))
        .collect();
    let _ = writeln!(out, "reclaimable: {}", totals.join("  ·  "));

    let of = |k: ItemKind| r.items.iter().filter(move |i| i.kind == k);
    let wts: Vec<_> = of(ItemKind::Worktree).collect();
    if !wts.is_empty() {
        let _ = writeln!(out, "\nWorktrees ({})", wts.len());
        let _ = writeln!(
            out,
            "  {:>9} {:>9} {:>5}  {:<6}  BRANCH / PATH",
            "RECLAIM", "SIZE", "AGE", "CLASS"
        );
        for i in wts {
            let _ = writeln!(
                out,
                "  {:>9} {:>9} {:>4}d  {:<6}  {}  {}",
                b(i.reclaimable),
                b(i.size),
                i.age_days,
                label(i.class),
                printable(i.branch.as_deref().unwrap_or("(detached)")),
                printable(&i.path.display().to_string()),
            );
            let builds = i.build_bytes.map_or(String::new(), |n| {
                if n > 0 {
                    format!("; build output {}", b(n))
                } else {
                    String::new()
                }
            });
            let _ = writeln!(out, "  {:>36}{}{}", "", printable(&i.reason), builds);
        }
    }
    let builds: Vec<_> = of(ItemKind::Build).collect();
    if !builds.is_empty() {
        let _ = writeln!(out, "\nBuild output ({})", builds.len());
        let _ = writeln!(
            out,
            "  {:>9} {:>9} {:>5}  {:<6}  PATH",
            "RECLAIM", "SIZE", "AGE", "CLASS"
        );
        for i in builds {
            let _ = writeln!(
                out,
                "  {:>9} {:>9} {:>4}d  {:<6}  {}{}",
                b(i.reclaimable),
                b(i.size),
                i.age_days,
                label(i.class),
                printable(&i.path.display().to_string()),
                if i.shared { "  (shared)" } else { "" },
            );
        }
        // Per repo: what its build output and worktrees could free.
        let mut per: Vec<(&std::path::Path, u64, u64)> = vec![];
        for i in &r.items {
            let bytes = if i.kind == ItemKind::Build {
                i.reclaimable
            } else {
                0
            };
            let wt = if i.kind == ItemKind::Worktree { 1 } else { 0 };
            match per.iter_mut().find(|(p, ..)| *p == i.repo.as_path()) {
                Some(e) => {
                    e.1 += bytes;
                    e.2 += wt;
                }
                None => per.push((&i.repo, bytes, wt)),
            }
        }
        per.sort_by_key(|p| std::cmp::Reverse(p.1));
        let _ = writeln!(out, "\nBuild output by repo");
        for (repo, bytes, wts) in per.iter().filter(|(_, n, _)| *n > 0) {
            let _ = writeln!(
                out,
                "  {:>9}  {} ({wts} worktree(s))",
                b(*bytes),
                printable(&repo.display().to_string())
            );
        }
    }
    let stale: Vec<_> = of(ItemKind::StaleRegistration).collect();
    if !stale.is_empty() {
        let _ = writeln!(
            out,
            "\nStale worktree registrations ({}): `git worktree prune` forgets them",
            stale.len()
        );
        for i in stale {
            let _ = writeln!(out, "  {}", printable(&i.path.display().to_string()));
        }
    }
    for f in &r.findings {
        let _ = writeln!(out, "\nfinding: {}", printable(f));
    }
    for n in &r.notes {
        let _ = writeln!(out, "\nnote: {n}");
    }
    let _ = writeln!(
        out,
        "\nnode_modules installed by pnpm or bun share disk blocks with the package store (APFS \
         clones or hard links): du counts them in full, but removing them frees almost nothing, \
         so they count as 0 reclaimable."
    );
    out
}
