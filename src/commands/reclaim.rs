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
use crate::ui::{self, Paint};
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
        eprintln!(
            "{}",
            Paint::err().dim("scanning worktrees and build output...")
        );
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
                eprintln!("{}", Paint::err().dim("nothing removed"));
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
        eprintln!("{}", Paint::err().dim("nothing is safe to remove"));
        return Ok(None);
    }
    let pe = Paint::err();
    eprintln!(
        "\n{} {}",
        pe.heading("Remove which?"),
        pe.dim("(numbers like 1,3-5, `all`, empty to cancel)")
    );
    for (k, &n) in cands.iter().enumerate() {
        let i = &r.items[n];
        eprintln!(
            "  {:>3}) {:>9}  {}  {}",
            k + 1,
            b(i.reclaimable),
            tag(pe, i.class),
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
    let p = Paint::out();
    let mut out = String::new();
    let _ = writeln!(
        out,
        "\n{}",
        p.heading(if a.dry_run { "Would do" } else { "Done" })
    );
    if a.actions.is_empty() {
        let _ = writeln!(out, "  {}", p.dim("nothing selected"));
    }
    for o in &a.actions {
        let mark = if o.result == "removed" {
            p.mark_ok()
        } else if o.result == "would remove" {
            p.dim("-")
        } else if o.result.starts_with("failed") {
            p.mark_bad()
        } else {
            p.mark_warn()
        };
        let _ = writeln!(
            out,
            "  {mark} {:>9}  {}  {}",
            b(o.estimate),
            printable(&o.result),
            printable(&o.path.display().to_string())
        );
    }
    out.push('\n');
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
            "freed {freed} on disk {}",
            p.dim(&format!(
                "(estimated {}; logged to `{} reclaim log`)",
                b(a.estimate),
                crate::brand::BIN
            ))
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
            return format!("{}\n", Paint::out().dim("nothing removed yet"));
        }
        let rows: Vec<Vec<String>> = lines
            .iter()
            .map(|l| {
                let s = |k: &str| l[k].as_str().unwrap_or("").to_string();
                vec![
                    s("time"),
                    b(l["estimate"].as_u64().unwrap_or(0)),
                    s("kind"),
                    printable(&s("result")).into_owned(),
                    format!(
                        "{}{}",
                        printable(&s("path")),
                        l["branch"]
                            .as_str()
                            .map_or(String::new(), |b| format!(" ({})", printable(b))),
                    ),
                ]
            })
            .collect();
        format!(
            "{}\n",
            ui::table(
                Paint::out(),
                &["time", "estimate", "kind", "result", "path"],
                &rows
            )
        )
    })
}

fn label(c: Class) -> &'static str {
    match c {
        Class::Keep => "keep",
        Class::Review => "review",
        Class::Safe => "safe",
    }
}

/// The class, coloured: safe green, review yellow, keep dim. Padded to six columns.
fn tag(p: Paint, c: Class) -> String {
    let l = label(c);
    let s = match c {
        Class::Safe => p.ok(l),
        Class::Review => p.warn(l),
        Class::Keep => p.dim(l),
    };
    s + &" ".repeat(6 - l.len())
}

fn b(n: u64) -> String {
    human_bytes(n as f64)
}

fn render(r: &Report) -> String {
    let p = Paint::out();
    let mut out = String::new();
    let roots: Vec<String> = r.roots.iter().map(|p| p.display().to_string()).collect();
    let _ = writeln!(
        out,
        "{}",
        p.title(
            "reclaim",
            &format!(
                "{} repo(s) under {} in {}s; idle = untouched for {}+ days",
                r.repos,
                printable(&roots.join(", ")),
                r.seconds,
                r.idle_days
            )
        )
    );
    let _ = writeln!(out, "\n{}", p.heading("Reclaimable"));
    for (c, n, bytes) in reclaim::totals(r) {
        let _ = writeln!(
            out,
            "  {} {:>9}  {}",
            tag(p, c),
            b(bytes),
            p.dim(&format!("({n})"))
        );
    }

    let of = |k: ItemKind| r.items.iter().filter(move |i| i.kind == k);
    let wts: Vec<_> = of(ItemKind::Worktree).collect();
    if !wts.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            p.heading(&format!("Worktrees ({})", wts.len()))
        );
        let rows: Vec<Vec<String>> = wts
            .iter()
            .map(|i| {
                let builds = i
                    .build_bytes
                    .filter(|n| *n > 0)
                    .map_or(String::new(), |n| format!("; build output {}", b(n)));
                vec![
                    b(i.reclaimable),
                    b(i.size),
                    format!("{}d", i.age_days),
                    tag(p, i.class).trim_end().to_string(),
                    printable(i.branch.as_deref().unwrap_or("(detached)")).into_owned(),
                    printable(&i.path.display().to_string()).into_owned(),
                    p.dim(&format!("{}{builds}", printable(&i.reason))),
                ]
            })
            .collect();
        let header = ["reclaim", "size", "age", "class", "branch", "path", "why"];
        out += &indent(&ui::table(p, &header, &rows));
    }
    let builds: Vec<_> = of(ItemKind::Build).collect();
    if !builds.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            p.heading(&format!("Build output ({})", builds.len()))
        );
        let rows: Vec<Vec<String>> = builds
            .iter()
            .map(|i| {
                vec![
                    b(i.reclaimable),
                    b(i.size),
                    format!("{}d", i.age_days),
                    tag(p, i.class).trim_end().to_string(),
                    format!(
                        "{}{}",
                        printable(&i.path.display().to_string()),
                        if i.shared {
                            p.dim("  (shared)")
                        } else {
                            String::new()
                        }
                    ),
                ]
            })
            .collect();
        out += &indent(&ui::table(
            p,
            &["reclaim", "size", "age", "class", "path"],
            &rows,
        ));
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
        let _ = writeln!(out, "\n{}", p.heading("Build output by repo"));
        let rows: Vec<Vec<String>> = per
            .iter()
            .filter(|(_, n, _)| *n > 0)
            .map(|(repo, bytes, wts)| {
                vec![
                    b(*bytes),
                    printable(&repo.display().to_string()).into_owned(),
                    wts.to_string(),
                ]
            })
            .collect();
        out += &indent(&ui::table(p, &["reclaim", "repo", "worktrees"], &rows));
    }
    let stale: Vec<_> = of(ItemKind::StaleRegistration).collect();
    if !stale.is_empty() {
        let _ = writeln!(
            out,
            "\n{}  {}",
            p.heading(&format!("Stale worktree registrations ({})", stale.len())),
            p.dim("`git worktree prune` forgets them")
        );
        for i in stale {
            let _ = writeln!(out, "  {}", printable(&i.path.display().to_string()));
        }
    }
    if !r.findings.is_empty() || !r.notes.is_empty() {
        out.push('\n');
    }
    for f in &r.findings {
        let _ = writeln!(out, "{} {}", p.mark_warn(), printable(f));
    }
    for n in &r.notes {
        let _ = writeln!(out, "{} {}", p.dim("note"), n);
    }
    let _ = writeln!(
        out,
        "\n{}",
        p.dim(
            "node_modules installed by pnpm or bun share disk blocks with the package store (APFS \
             clones or hard links): du counts them in full, but removing them frees almost nothing, \
             so they count as 0 reclaimable."
        )
    );
    out
}

/// Two spaces in front of every line, newline at the end.
fn indent(s: &str) -> String {
    s.lines().map(|l| format!("  {l}\n")).collect()
}
