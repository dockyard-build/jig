//! `jig reclaim`: report worktrees and build output that could be removed, and how safely.

use std::fmt::Write as _;

use anyhow::Result;
use clap::{Args, ValueEnum};

use crate::config::Config;
use crate::output::{Ctx, emit};
use crate::reclaim::{self, Class, ItemKind, Only, Report, ScanOpts};
use crate::util::{human_bytes, printable};

#[derive(Args)]
pub struct Opts {
    /// Only report worktrees, or only build output
    #[arg(long, value_enum)]
    pub only: Option<OnlyArg>,
}

#[derive(Clone, Copy, ValueEnum)]
pub enum OnlyArg {
    Worktrees,
    Builds,
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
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
    };
    let report = reclaim::scan(&s.roots, s.stale_days, &opts)?;
    emit(ctx, &report, || render(&report))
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
         so they count as 0 reclaimable. Nothing was deleted; this is a report."
    );
    out
}
