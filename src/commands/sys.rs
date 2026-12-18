//! `sys`: what the machine is doing and what dev clutter is eating it; `sys clean` frees it.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Paragraph};
use serde::Serialize;
use serde_json::{Value, json};
use sysinfo::{Disks, MINIMUM_CPU_UPDATE_INTERVAL, ProcessesToUpdate, System};

use crate::agents::{self, runtime};
use crate::clutter::{self, Kind, Scan};
use crate::config::Config;
use crate::output::{Ctx, JigError, emit};
use crate::util::{human_bytes, stdout_within};
use crate::{paths, ports, worktree};

#[derive(Args)]
pub struct Opts {
    /// Live view of disk, memory, CPU and processes (q, Esc or Ctrl-C to quit)
    #[arg(long)]
    pub watch: bool,
    #[command(subcommand)]
    pub action: Option<Action>,
}

#[derive(Subcommand)]
pub enum Action {
    /// Remove stale node_modules/target/.next, orphan worktree entries and dead agent entries
    Clean {
        /// Only list what would be removed
        #[arg(long)]
        dry_run: bool,
        /// Only this kind of thing
        #[arg(long, value_enum)]
        kind: Option<KindArg>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum KindArg {
    #[value(name = "node_modules")]
    NodeModules,
    Target,
    Next,
    Worktrees,
    Agents,
}

impl KindArg {
    fn clutter(self) -> Option<Kind> {
        match self {
            KindArg::NodeModules => Some(Kind::NodeModules),
            KindArg::Target => Some(Kind::Target),
            KindArg::Next => Some(Kind::Next),
            _ => None,
        }
    }
}

struct Settings {
    roots: Vec<PathBuf>,
    depth: usize,
    stale_days: u64,
}

fn number(cfg: &Config, key: &str, default: u64) -> Result<u64> {
    match cfg.get_str(key) {
        None => Ok(default),
        Some(s) => s.trim().parse().map_err(|_| {
            JigError::new(
                "bad_config",
                format!("{key} must be a whole number, got `{s}`"),
            )
            .into()
        }),
    }
}

fn settings(cfg: &Config) -> Result<Settings> {
    use toml::Value as V;
    // Global layer only: this decides where `sys clean` may delete.
    let raw: Vec<String> = match cfg.get_global("sys.scan_roots") {
        None => vec!["~".into()],
        Some(V::String(s)) => vec![s],
        Some(V::Array(a)) => a
            .into_iter()
            .map(|v| match v {
                V::String(s) => Ok(s),
                _ => Err(JigError::new(
                    "bad_config",
                    "sys.scan_roots must be a list of paths",
                )),
            })
            .collect::<Result<_, _>>()?,
        Some(_) => {
            return Err(
                JigError::new("bad_config", "sys.scan_roots must be a list of paths").into(),
            );
        }
    };
    let home = dirs::home_dir();
    let roots = raw
        .iter()
        .filter_map(|r| match r.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => {
                if home.is_none() {
                    eprintln!("warning: can't find your home directory, skipping scan root `{r}`");
                }
                home.as_ref().map(|h| h.join(rest.trim_start_matches('/')))
            }
            _ => Some(PathBuf::from(r)),
        })
        .collect();
    Ok(Settings {
        roots,
        depth: number(cfg, "sys.scan_depth", 6)? as usize,
        stale_days: number(cfg, "sys.stale_days", 30)?,
    })
}

// ---- the machine ----

#[derive(Serialize)]
struct Disk {
    mount: String,
    device: String,
    total: u64,
    used: u64,
    free: u64,
    percent: f64,
}

#[derive(Serialize)]
struct Proc {
    pid: u32,
    name: String,
    cpu: f32,
    memory: u64,
}

#[derive(Serialize)]
struct Machine {
    disks: Vec<Disk>,
    memory: Value,
    cpu: Value,
    top_cpu: Vec<Proc>,
    top_memory: Vec<Proc>,
}

struct Live {
    sys: System,
    disks: Disks,
}

impl Live {
    /// Two samples a beat apart, so CPU percentages mean something.
    fn new() -> Live {
        let mut l = Live {
            sys: System::new(),
            disks: Disks::new_with_refreshed_list(),
        };
        l.refresh();
        std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
        l.refresh();
        l
    }

    fn refresh(&mut self) {
        self.sys.refresh_memory();
        self.sys.refresh_cpu_usage();
        self.sys.refresh_processes(ProcessesToUpdate::All, true);
        self.disks.refresh(true);
    }

    fn machine(&self) -> Machine {
        let mut seen = BTreeSet::new();
        let disks = self
            .disks
            .list()
            .iter()
            .filter(|d| d.total_space() > 0)
            // APFS and bind mounts list one device many times.
            .filter(|d| {
                let dev = d.name().to_string_lossy().into_owned();
                dev.is_empty() || seen.insert(dev)
            })
            .map(|d| {
                let (total, free) = (d.total_space(), d.available_space());
                let used = total.saturating_sub(free);
                Disk {
                    mount: d.mount_point().display().to_string(),
                    device: d.name().to_string_lossy().into_owned(),
                    total,
                    used,
                    free,
                    percent: used as f64 * 100.0 / total as f64,
                }
            })
            .collect();
        let procs: Vec<Proc> = self
            .sys
            .processes()
            .values()
            .map(|p| Proc {
                pid: p.pid().as_u32(),
                name: p.name().to_string_lossy().into_owned(),
                cpu: p.cpu_usage(),
                memory: p.memory(),
            })
            .collect();
        let top = |key: fn(&Proc) -> f64| {
            let mut v: Vec<&Proc> = procs.iter().collect();
            v.sort_by(|a, b| key(b).total_cmp(&key(a)));
            v.into_iter()
                .take(10)
                .map(|p| Proc {
                    pid: p.pid,
                    name: p.name.clone(),
                    cpu: p.cpu,
                    memory: p.memory,
                })
                .collect::<Vec<_>>()
        };
        let load = System::load_average();
        Machine {
            disks,
            memory: json!({
                "total": self.sys.total_memory(), "used": self.sys.used_memory(),
                "swap_total": self.sys.total_swap(), "swap_used": self.sys.used_swap(),
            }),
            cpu: json!({
                "count": self.sys.cpus().len(), "percent": self.sys.global_cpu_usage(),
                "load_average": [load.one, load.five, load.fifteen],
            }),
            top_cpu: top(|p| f64::from(p.cpu)),
            top_memory: top(|p| p.memory as f64),
        }
    }
}

/// `docker system df`, one JSON object per row; None when docker isn't there or doesn't answer.
fn docker() -> Option<Vec<Value>> {
    let out = stdout_within(
        Command::new("docker").args(["system", "df", "--format", "{{json .}}"]),
        Duration::from_secs(5),
    )?;
    let rows: Vec<Value> = out
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    (!rows.is_empty()).then_some(rows)
}

#[derive(Serialize, Clone)]
struct Orphan {
    #[serde(skip)]
    trust_key: String,
    project: String,
    name: String,
    path: PathBuf,
}

fn gone(p: &Path) -> bool {
    matches!(std::fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn project_name(trust_key: &str) -> String {
    let p = Path::new(trust_key);
    let p = if p.file_name().is_some_and(|n| n == ".git") {
        p.parent().unwrap_or(p)
    } else {
        p
    };
    p.file_name()
        .map_or_else(|| trust_key.into(), |n| n.to_string_lossy().into_owned())
}

fn orphan_worktrees() -> Result<Vec<Orphan>> {
    Ok(worktree::all_entries()?
        .into_iter()
        .filter(|(_, _, path)| gone(path))
        .map(|(k, name, path)| Orphan {
            project: project_name(&k),
            trust_key: k,
            name,
            path,
        })
        .collect())
}

#[derive(Serialize, Clone)]
struct DeadAgent {
    #[serde(skip)]
    trust_key: String,
    #[serde(skip_serializing)]
    record: agents::Record,
    project: String,
    name: String,
    pid: Option<u32>,
    session: Option<String>,
}

/// No live process of ours and no tmux session: only its state entry is left.
fn is_dead(r: &agents::Record) -> bool {
    let pid_gone = match (r.pid, r.pid_id.as_deref()) {
        (None, _) => true,
        (Some(_), Some(_)) => !runtime::ours(r.pid, r.pid_id.as_deref()),
        (Some(p), None) => runtime::identity(p).is_none(),
    };
    pid_gone && !r.session.as_deref().is_some_and(runtime::session_alive)
}

fn dead_agents() -> Result<Vec<DeadAgent>> {
    Ok(agents::all_entries()?
        .into_iter()
        .filter(|(_, _, r)| is_dead(r))
        .map(|(k, name, r)| DeadAgent {
            project: project_name(&k),
            trust_key: k,
            name,
            pid: r.pid,
            session: r.session.clone(),
            record: r,
        })
        .collect())
}

// ---- sys ----

fn scan_for(s: &Settings) -> Scan {
    clutter::scan(&s.roots, s.depth, s.stale_days)
}

fn bar(percent: f64, width: usize) -> String {
    let n = ((percent / 100.0) * width as f64)
        .round()
        .clamp(0.0, width as f64) as usize;
    format!("[{}{}]", "#".repeat(n), ".".repeat(width - n))
}

fn mem_line(m: &Machine) -> String {
    let g = |k: &str| m.memory[k].as_u64().unwrap_or(0) as f64;
    format!(
        "memory {} / {}   swap {} / {}",
        human_bytes(g("used")),
        human_bytes(g("total")),
        human_bytes(g("swap_used")),
        human_bytes(g("swap_total")),
    )
}

fn cpu_line(m: &Machine) -> String {
    let l: Vec<String> = m.cpu["load_average"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|v| format!("{:.2}", v.as_f64().unwrap_or(0.0)))
                .collect()
        })
        .unwrap_or_default();
    format!(
        "cpu {:.1}% of {} cores   load {}",
        m.cpu["percent"].as_f64().unwrap_or(0.0),
        m.cpu["count"],
        l.join(" ")
    )
}

fn disk_lines(m: &Machine) -> Vec<String> {
    m.disks
        .iter()
        .map(|d| {
            format!(
                "{} {:>3.0}%  {} free of {}  {}",
                bar(d.percent, 20),
                d.percent,
                human_bytes(d.free as f64),
                human_bytes(d.total as f64),
                d.mount
            )
        })
        .collect()
}

fn proc_lines(v: &[Proc]) -> Vec<String> {
    v.iter()
        .map(|p| {
            format!(
                "{:>7} {:>5.1}% {:>9}  {}",
                p.pid,
                p.cpu,
                human_bytes(p.memory as f64),
                p.name
            )
        })
        .collect()
}

fn clutter_summary(s: &Scan) -> String {
    let total: u64 = s.items.iter().map(|i| i.size).sum();
    format!(
        "{} stale dir(s), {}{}",
        s.items.len(),
        human_bytes(total as f64),
        if s.partial {
            " (sizes partial: scan hit its 5s budget)"
        } else {
            ""
        }
    )
}

fn render(
    m: &Machine,
    s: &Scan,
    docker: &Option<Vec<Value>>,
    o: &[Orphan],
    d: &[DeadAgent],
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Disks");
    for l in disk_lines(m) {
        let _ = writeln!(out, "  {l}");
    }
    let _ = writeln!(out, "\n{}\n{}", mem_line(m), cpu_line(m));
    for (title, v) in [("Top by CPU", &m.top_cpu), ("Top by memory", &m.top_memory)] {
        let _ = writeln!(out, "\n{title}");
        for l in proc_lines(v) {
            let _ = writeln!(out, "  {l}");
        }
    }
    let _ = writeln!(out, "\nDev clutter: {}", clutter_summary(s));
    for i in &s.items {
        let _ = writeln!(
            out,
            "  {:>10}  {:>4}d  {:<12} {}",
            human_bytes(i.size as f64),
            i.age_days,
            serde_json::to_value(i.kind)
                .ok()
                .and_then(|k| k.as_str().map(String::from))
                .unwrap_or_default(),
            i.path.display()
        );
    }
    if let Some(rows) = docker {
        let _ = writeln!(out, "\nDocker");
        for r in rows {
            let f = |k: &str| r[k].as_str().unwrap_or("?").to_string();
            let _ = writeln!(
                out,
                "  {:<14} {:>4} total  {:>10} size  {} reclaimable",
                f("Type"),
                f("TotalCount"),
                f("Size"),
                f("Reclaimable")
            );
        }
    }
    if !o.is_empty() {
        let _ = writeln!(out, "\nOrphan worktrees (directory gone)");
        for w in o {
            let _ = writeln!(out, "  {}/{}  {}", w.project, w.name, w.path.display());
        }
    }
    if !d.is_empty() {
        let _ = writeln!(out, "\nDead agents (no process, no session)");
        for a in d {
            let _ = writeln!(out, "  {}/{}", a.project, a.name);
        }
    }
    if !s.items.is_empty() || !o.is_empty() || !d.is_empty() {
        let _ = writeln!(out, "\nFree it: `{} sys clean`", crate::brand::BIN);
    }
    out
}

pub fn run(ctx: &Ctx, opts: Opts) -> Result<()> {
    let cfg = Config::load_cwd()?;
    let s = settings(&cfg)?;
    match opts.action {
        Some(Action::Clean { dry_run, kind }) => clean(ctx, &s, dry_run, kind),
        None if opts.watch => watch(ctx, &s),
        None => {
            let scan = scan_for(&s);
            let machine = Live::new().machine();
            let docker = docker();
            let (orphans, dead) = (orphan_worktrees()?, dead_agents()?);
            let doc = json!({
                "disks": machine.disks, "memory": machine.memory, "cpu": machine.cpu,
                "top_cpu": machine.top_cpu, "top_memory": machine.top_memory,
                "clutter": { "items": scan.items, "partial": scan.partial, "roots": scan.roots },
                "docker": docker, "orphan_worktrees": orphans, "dead_agents": dead,
            });
            emit(ctx, &doc, || {
                render(&machine, &scan, &docker, &orphans, &dead)
            })
        }
    }
}

// ---- sys --watch ----

fn watch(ctx: &Ctx, s: &Settings) -> Result<()> {
    if ctx.json || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return Err(JigError::new("not_a_tty", "`sys --watch` needs a terminal")
            .with_hint(format!(
                "use `{} sys` (add --json for scripts)",
                crate::brand::BIN
            ))
            .into());
    }
    eprintln!("scanning for dev clutter...");
    let scan = scan_for(s);
    let summary = clutter_summary(&scan);
    let mut live = Live::new();
    // try_init enables raw mode + alternate screen and installs a panic hook that restores the
    // terminal; restore() covers every normal and error return.
    let mut terminal = ratatui::try_init().context("starting the live view")?;
    let result = watch_loop(&mut terminal, &mut live, &summary);
    ratatui::restore();
    result
}

fn watch_loop(
    terminal: &mut ratatui::DefaultTerminal,
    live: &mut Live,
    summary: &str,
) -> Result<()> {
    let every = Duration::from_secs(2);
    let mut last = Instant::now();
    loop {
        let m = live.machine();
        terminal.draw(|f| {
            let rows = Layout::vertical([
                Constraint::Length(m.disks.len() as u16 + 2),
                Constraint::Length(4),
                Constraint::Min(5),
                Constraint::Length(3),
            ])
            .split(f.area());
            let lines =
                |v: Vec<String>| Text::from(v.into_iter().map(Line::from).collect::<Vec<_>>());
            f.render_widget(
                Paragraph::new(lines(disk_lines(&m))).block(Block::bordered().title("Disks")),
                rows[0],
            );
            f.render_widget(
                Paragraph::new(lines(vec![mem_line(&m), cpu_line(&m)]))
                    .block(Block::bordered().title("Memory and CPU")),
                rows[1],
            );
            let cols = Layout::horizontal([Constraint::Percentage(50); 2]).split(rows[2]);
            f.render_widget(
                Paragraph::new(lines(proc_lines(&m.top_cpu)))
                    .block(Block::bordered().title("Top by CPU")),
                cols[0],
            );
            f.render_widget(
                Paragraph::new(lines(proc_lines(&m.top_memory)))
                    .block(Block::bordered().title("Top by memory")),
                cols[1],
            );
            f.render_widget(
                Paragraph::new(format!("{summary}   (scanned once; q quits)"))
                    .block(Block::bordered().title("Dev clutter")),
                rows[3],
            );
        })?;
        while last.elapsed() < every {
            if event::poll(Duration::from_millis(200))?
                && let Event::Key(k) = event::read()?
                && k.kind == KeyEventKind::Press
                && (matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
                    || (k.code == KeyCode::Char('c')
                        && k.modifiers.contains(KeyModifiers::CONTROL)))
            {
                return Ok(());
            }
        }
        last = Instant::now();
        live.refresh();
    }
}

// ---- sys clean ----

/// Files of an agent's that `sys clean` may delete: only ever under the state dir's `agents/`.
fn agent_files(r: &agents::Record) -> Vec<PathBuf> {
    let Ok(base) = paths::state_dir().map(|d| d.join("agents")) else {
        return vec![];
    };
    [r.log.clone(), r.exit_file(), r.log.with_extension("prompt")]
        .into_iter()
        .filter(|p| p.starts_with(&base) && !p.components().any(|c| c.as_os_str() == ".."))
        .collect()
}

fn file_bytes(p: &Path) -> u64 {
    std::fs::symlink_metadata(p)
        .ok()
        .filter(|m| m.is_file())
        .map_or(0, |m| m.len())
}

fn confirm(ctx: &Ctx, what: &str) -> Result<bool> {
    if ctx.yes {
        return Ok(true);
    }
    if !ctx.interactive {
        return Err(JigError::new(
            "confirmation_required",
            format!("{what} needs confirmation"),
        )
        .with_hint("pass --yes (or --dry-run to preview)")
        .into());
    }
    eprint!("Remove these? [y/N] ");
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}

fn clean(ctx: &Ctx, s: &Settings, dry_run: bool, kind: Option<KindArg>) -> Result<()> {
    let want = |k: KindArg| kind.is_none_or(|w| w == k);
    let mut scan = scan_for(s);
    scan.items
        .retain(|i| kind.is_none_or(|w| w.clutter() == Some(i.kind)));
    let orphans = if want(KindArg::Worktrees) {
        orphan_worktrees()?
    } else {
        vec![]
    };
    let dead = if want(KindArg::Agents) {
        dead_agents()?
    } else {
        vec![]
    };
    let agent_bytes = |a: &DeadAgent| {
        agent_files(&a.record)
            .iter()
            .map(|p| file_bytes(p))
            .sum::<u64>()
    };
    let total: u64 =
        scan.items.iter().map(|i| i.size).sum::<u64>() + dead.iter().map(agent_bytes).sum::<u64>();
    let nothing = scan.items.is_empty() && orphans.is_empty() && dead.is_empty();

    if nothing {
        return emit(ctx, &json!({ "removed": [], "freed_bytes": 0 }), || {
            "Nothing to clean\n".into()
        });
    }
    let listing = || {
        let mut out = String::new();
        for i in &scan.items {
            let _ = writeln!(
                out,
                "{:>10}  {}",
                human_bytes(i.size as f64),
                i.path.display()
            );
        }
        for w in &orphans {
            let _ = writeln!(
                out,
                "{:>10}  worktree entry {}/{} ({} is gone)",
                "-",
                w.project,
                w.name,
                w.path.display()
            );
        }
        for a in &dead {
            let _ = writeln!(out, "{:>10}  agent entry {}/{}", "-", a.project, a.name);
        }
        out
    };
    if dry_run {
        let items: Vec<Value> = scan
            .items
            .iter()
            .map(|i| json!({"kind": i.kind, "path": i.path, "bytes": i.size}))
            .collect();
        let doc = json!({
            "dry_run": true, "would_remove": items, "orphan_worktrees": orphans,
            "dead_agents": dead, "bytes": total, "partial": scan.partial,
        });
        return emit(ctx, &doc, || {
            format!("{}would free {}\n", listing(), human_bytes(total as f64))
        });
    }
    if !ctx.json {
        eprint!("{}", listing());
    }
    if !confirm(ctx, "removing these")? {
        bail!("cancelled");
    }

    let (mut removed, mut skipped, mut freed) = (vec![], vec![], 0u64);
    for i in &scan.items {
        match clutter::remove(i, &scan, s.stale_days) {
            Ok(()) => {
                freed += i.size;
                removed.push(json!({"kind": i.kind, "path": i.path, "bytes": i.size}));
            }
            Err(why) => skipped.push(json!({"path": i.path, "reason": why})),
        }
    }
    let mut prune: BTreeSet<String> = BTreeSet::new();
    for w in &orphans {
        if !gone(&w.path) {
            skipped.push(json!({"path": w.path, "reason": "directory is back"}));
            continue;
        }
        worktree::forget(&w.trust_key, &w.name)?;
        ports::release_key(&w.trust_key, &w.name)?;
        prune.insert(w.trust_key.clone());
        removed.push(
            json!({"kind": "worktrees", "project": w.project, "name": w.name, "path": w.path}),
        );
    }
    for key in prune {
        // The trust key is the repo's shared .git directory. Prune is repo-wide: it also forgets
        // any other worktree git sees as gone, not only the entries dropped above.
        if Path::new(&key).is_dir() {
            let ok = Command::new("git")
                .arg("--git-dir")
                .arg(&key)
                .args(["worktree", "prune"])
                .output()
                .is_ok_and(|o| o.status.success());
            if !ok {
                eprintln!("warning: `git worktree prune` failed in {key}");
            }
        }
    }
    // Re-read once: an agent may have been restarted under the same name since the scan.
    let current = agents::all_entries()?;
    for a in &dead {
        let Some((_, _, rec)) = current
            .iter()
            .find(|(k, n, _)| *k == a.trust_key && *n == a.name)
        else {
            continue;
        };
        if !is_dead(rec) {
            skipped.push(json!({"name": a.name, "reason": "agent is running again"}));
            continue;
        }
        let files = agent_files(rec);
        let bytes: u64 = files.iter().map(|p| file_bytes(p)).sum();
        agents::forget(&a.trust_key, &a.name)?;
        for f in files {
            let _ = std::fs::remove_file(f);
        }
        freed += bytes;
        removed
            .push(json!({"kind": "agents", "project": a.project, "name": a.name, "bytes": bytes}));
    }
    emit(
        ctx,
        &json!({ "removed": removed, "freed_bytes": freed, "skipped": skipped }),
        || {
            for s in &skipped {
                eprintln!(
                    "skipped {}: {}",
                    s["path"].as_str().or(s["name"].as_str()).unwrap_or("?"),
                    s["reason"].as_str().unwrap_or("?")
                );
            }
            format!(
                "removed {} item(s), freed {}\n",
                removed.len(),
                human_bytes(freed as f64)
            )
        },
    )
}
