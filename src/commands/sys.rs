//! `sys`: what the machine is doing and what dev clutter is eating it; `sys clean` frees it.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Args, Subcommand, ValueEnum};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{Block, Paragraph};
use serde::Serialize;
use serde_json::{Value, json};
use sysinfo::{Disks, MINIMUM_CPU_UPDATE_INTERVAL, ProcessesToUpdate, System};

use crate::agents::{self, runtime};
use crate::config::Config;
use crate::output::{Ctx, JigError, cancelled, confirm, emit};
use crate::reclaim::{self, Class, Item, ItemKind, Only, Pick, Report, ScanOpts, Selection};
use crate::ui::{self, Paint};
use crate::util::{human_bytes, printable, stdout_within};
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
    /// Remove stale build output (node_modules, target, .next, dist, .turbo, .vercel/output),
    /// orphan worktree entries and dead agent entries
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
    Dist,
    Turbo,
    VercelOutput,
    Worktrees,
    Agents,
}

impl KindArg {
    /// The build kind this selects, as [`build_kind`] names it.
    fn build(self) -> Option<&'static str> {
        match self {
            KindArg::NodeModules => Some("node_modules"),
            KindArg::Target => Some("target"),
            KindArg::Next => Some("next"),
            KindArg::Dist => Some("dist"),
            KindArg::Turbo => Some("turbo"),
            KindArg::VercelOutput => Some("vercel-output"),
            KindArg::Worktrees | KindArg::Agents => None,
        }
    }
}

pub(crate) struct Settings {
    pub(crate) roots: Vec<PathBuf>,
    pub(crate) depth: usize,
    pub(crate) stale_days: u64,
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

pub(crate) fn settings(cfg: &Config) -> Result<Settings> {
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
                    eprintln!(
                        "{} can't find your home directory, skipping scan root `{r}`",
                        Paint::err().mark_warn()
                    );
                }
                home.as_ref().map(|h| h.join(rest.trim_start_matches('/')))
            }
            _ => Some(PathBuf::from(r)),
        })
        .collect();
    Ok(Settings {
        roots,
        depth: number(cfg, "sys.scan_depth", 6)? as usize,
        stale_days: number(cfg, "sys.stale_days", 14)?,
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

/// How long the overview (and `--watch`, and the MCP tool) may spend sizing build output.
const OVERVIEW_BUDGET: Duration = Duration::from_secs(5);

/// Build output under the scan roots, from the reclaim engine; `budget` caps sizing time.
fn scan_for(s: &Settings, budget: Option<Duration>) -> Result<Report> {
    let opts = ScanOpts {
        depth: s.depth,
        only: Some(Only::Builds),
        budget,
        prs: true,
        cache_sizes: false,
    };
    reclaim::scan(&s.roots, s.stale_days, &opts)
}

/// What `sys` calls clutter: build folders the engine says are safe to remove.
fn clutter(r: &Report) -> Vec<&Item> {
    r.items
        .iter()
        .filter(|i| i.kind == ItemKind::Build && i.class == Class::Safe)
        .collect()
}

/// A build folder's kind, named as `sys clean --kind` takes it.
fn build_kind(p: &Path) -> &'static str {
    match p.file_name().and_then(|n| n.to_str()).unwrap_or("") {
        "node_modules" => "node_modules",
        "target" => "target",
        ".next" => "next",
        "dist" => "dist",
        ".turbo" => "turbo",
        _ => "vercel-output", // .vercel/output, the only other build folder
    }
}

fn clutter_json(r: &Report) -> Vec<Value> {
    clutter(r)
        .into_iter()
        .map(|i| {
            json!({"path": i.path, "kind": build_kind(&i.path), "size": i.size,
                "reclaimable": i.reclaimable, "age_days": i.age_days})
        })
        .collect()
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
                printable(&p.name)
            )
        })
        .collect()
}

fn clutter_summary(r: &Report) -> String {
    let c = clutter(r);
    let total: u64 = c.iter().map(|i| i.reclaimable).sum();
    let mut s = format!("{} stale dir(s), {}", c.len(), human_bytes(total as f64));
    if r.partial {
        s.push_str(" (sizes partial: the scan hit its time budget)");
    }
    for n in &r.notes {
        let _ = write!(s, " (note: {n})");
    }
    s
}

fn render(
    m: &Machine,
    s: &Report,
    docker: &Option<Vec<Value>>,
    o: &[Orphan],
    d: &[DeadAgent],
) -> String {
    let p = Paint::out();
    let mut out = String::new();
    let indent = |t: String| -> String { t.lines().map(|l| format!("  {l}\n")).collect() };
    let _ = writeln!(
        out,
        "{}",
        p.title("sys", &format!("{} cores", m.cpu["count"]))
    );
    let _ = writeln!(out, "\n{}", p.heading("Disks"));
    let rows: Vec<Vec<String>> = m
        .disks
        .iter()
        .map(|d| {
            vec![
                bar(d.percent, 20),
                format!("{:.0}%", d.percent),
                human_bytes(d.free as f64),
                human_bytes(d.total as f64),
                d.mount.clone(),
            ]
        })
        .collect();
    out += &indent(ui::table(p, &["used", "", "free", "total", "mount"], &rows));
    let g = |k: &str| m.memory[k].as_u64().unwrap_or(0) as f64;
    let load: Vec<String> = m.cpu["load_average"]
        .as_array()
        .map(|a| {
            a.iter()
                .map(|v| format!("{:.2}", v.as_f64().unwrap_or(0.0)))
                .collect()
        })
        .unwrap_or_default();
    let _ = writeln!(out, "\n{}", p.heading("Memory and CPU"));
    let _ = writeln!(
        out,
        "  {}",
        p.row(
            "memory",
            6,
            &format!("{} / {}", human_bytes(g("used")), human_bytes(g("total")))
        )
    );
    let _ = writeln!(
        out,
        "  {}",
        p.row(
            "swap",
            6,
            &format!(
                "{} / {}",
                human_bytes(g("swap_used")),
                human_bytes(g("swap_total"))
            )
        )
    );
    let _ = writeln!(
        out,
        "  {}",
        p.row(
            "cpu",
            6,
            &format!("{:.1}%", m.cpu["percent"].as_f64().unwrap_or(0.0))
        )
    );
    let _ = writeln!(out, "  {}", p.row("load", 6, &load.join(" ")));
    for (title, v) in [("Top by CPU", &m.top_cpu), ("Top by memory", &m.top_memory)] {
        let _ = writeln!(out, "\n{}", p.heading(title));
        let rows: Vec<Vec<String>> = v
            .iter()
            .map(|x| {
                vec![
                    x.pid.to_string(),
                    format!("{:.1}%", x.cpu),
                    human_bytes(x.memory as f64),
                    printable(&x.name).into_owned(),
                ]
            })
            .collect();
        out += &indent(ui::table(p, &["pid", "cpu", "memory", "name"], &rows));
    }
    let _ = writeln!(
        out,
        "\n{}  {}",
        p.heading("Dev clutter"),
        p.dim(&clutter_summary(s))
    );
    let items = clutter(s);
    if !items.is_empty() {
        let rows: Vec<Vec<String>> = items
            .iter()
            .map(|i| {
                vec![
                    human_bytes(i.reclaimable as f64),
                    format!("{}d", i.age_days),
                    build_kind(&i.path).to_string(),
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
        out += &indent(ui::table(p, &["size", "age", "kind", "path"], &rows));
    }
    if let Some(rows) = docker {
        let _ = writeln!(out, "\n{}", p.heading("Docker"));
        let cells: Vec<Vec<String>> = rows
            .iter()
            .map(|r| {
                let f = |k: &str| r[k].as_str().unwrap_or("?").to_string();
                vec![f("Type"), f("TotalCount"), f("Size"), f("Reclaimable")]
            })
            .collect();
        out += &indent(ui::table(
            p,
            &["type", "total", "size", "reclaimable"],
            &cells,
        ));
    }
    if !o.is_empty() {
        let _ = writeln!(
            out,
            "\n{}  {}",
            p.heading("Orphan worktrees"),
            p.dim("directory gone")
        );
        for w in o {
            let _ = writeln!(
                out,
                "  {}/{}  {}",
                printable(&w.project),
                printable(&w.name),
                p.dim(&printable(&w.path.display().to_string()))
            );
        }
    }
    if !d.is_empty() {
        let _ = writeln!(
            out,
            "\n{}  {}",
            p.heading("Dead agents"),
            p.dim("no process, no session")
        );
        for a in d {
            let _ = writeln!(out, "  {}/{}", printable(&a.project), printable(&a.name));
        }
    }
    if !items.is_empty() || !o.is_empty() || !d.is_empty() {
        let _ = writeln!(
            out,
            "\n{}",
            p.next(&format!("{} sys clean", crate::brand::BIN))
        );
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
            let scan = scan_for(&s, Some(OVERVIEW_BUDGET))?;
            let machine = Live::new().machine();
            let docker = docker();
            let (orphans, dead) = (orphan_worktrees()?, dead_agents()?);
            let doc = json!({
                "disks": machine.disks, "memory": machine.memory, "cpu": machine.cpu,
                "top_cpu": machine.top_cpu, "top_memory": machine.top_memory,
                "clutter": { "items": clutter_json(&scan), "partial": scan.partial, "roots": scan.roots },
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
    eprintln!("{}", Paint::err().dim("scanning for dev clutter..."));
    let scan = scan_for(s, Some(OVERVIEW_BUDGET))?;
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

fn clean(ctx: &Ctx, s: &Settings, dry_run: bool, kind: Option<KindArg>) -> Result<()> {
    let want = |k: KindArg| kind.is_none_or(|w| w == k);
    let builds = kind.is_none_or(|k| k.build().is_some());
    let scan = if builds {
        scan_for(s, None)?
    } else {
        Report {
            roots: vec![],
            idle_days: s.stale_days,
            repos: 0,
            repo_paths: vec![],
            seconds: 0,
            in_use_checked: true,
            partial: false,
            items: vec![],
            findings: vec![],
            notes: vec![],
        }
    };
    // Indices into the report of the safe build folders this run is about.
    let picked: Vec<usize> = (0..scan.items.len())
        .filter(|&n| {
            let i = &scan.items[n];
            i.kind == ItemKind::Build
                && i.class == Class::Safe
                && kind
                    .and_then(KindArg::build)
                    .is_none_or(|b| build_kind(&i.path) == b)
        })
        .collect();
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
    let total: u64 = picked
        .iter()
        .map(|&n| scan.items[n].reclaimable)
        .sum::<u64>()
        + dead.iter().map(agent_bytes).sum::<u64>();
    let nothing = picked.is_empty() && orphans.is_empty() && dead.is_empty();

    if nothing {
        return emit(ctx, &json!({ "removed": [], "freed_bytes": 0 }), || {
            format!("{}\n", Paint::out().dim("Nothing to clean"))
        });
    }
    let listing = |p: Paint| {
        let mut rows: Vec<Vec<String>> = vec![];
        for &n in &picked {
            let i = &scan.items[n];
            rows.push(vec![
                human_bytes(i.reclaimable as f64),
                printable(&i.path.display().to_string()).into_owned(),
            ]);
        }
        for w in &orphans {
            rows.push(vec![
                "-".into(),
                format!(
                    "worktree entry {}/{} ({} is gone)",
                    w.project,
                    w.name,
                    w.path.display()
                ),
            ]);
        }
        for a in &dead {
            rows.push(vec![
                "-".into(),
                format!(
                    "agent entry {}/{}",
                    printable(&a.project),
                    printable(&a.name)
                ),
            ]);
        }
        format!("{}\n", ui::table(p, &["size", "item"], &rows))
    };
    if dry_run {
        let items: Vec<Value> = picked
            .iter()
            .map(|&n| {
                let i = &scan.items[n];
                json!({"kind": build_kind(&i.path), "path": i.path, "bytes": i.reclaimable})
            })
            .collect();
        let doc = json!({
            "dry_run": true, "would_remove": items, "orphan_worktrees": orphans,
            "dead_agents": dead, "bytes": total,
        });
        return emit(ctx, &doc, || {
            let p = Paint::out();
            format!(
                "{}\n{}\n",
                listing(p),
                p.dim(&format!("would free {}", human_bytes(total as f64)))
            )
        });
    }
    if !ctx.json {
        eprintln!("{}", listing(Paint::err()));
    }
    if !confirm(ctx, "Remove these")? {
        return Err(cancelled());
    }

    let (mut removed, mut skipped, mut estimate) = (vec![], vec![], 0u64);
    // Freed space is the real change in free bytes on the scanned volume (or the state dir's).
    let vol = match scan.roots.first() {
        Some(r) => r.clone(),
        None => paths::state_dir()?,
    };
    let before = reclaim::free_bytes(&vol).ok();
    if !picked.is_empty() {
        let sel = Selection {
            pick: Pick::Indices(picked),
            forced: vec![],
            unchecked_ok: false,
        };
        for o in reclaim::apply(&scan, &sel, false)? {
            if o.result == "removed" {
                estimate += o.estimate;
                removed.push(
                    json!({"kind": build_kind(&o.path), "path": o.path, "bytes": o.estimate}),
                );
            } else {
                skipped.push(json!({"path": o.path, "reason": o.result}));
            }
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
            let ok = crate::util::git_cmd()
                .arg("--git-dir")
                .arg(&key)
                .args(["worktree", "prune"])
                .output()
                .is_ok_and(|o| o.status.success());
            if !ok {
                eprintln!(
                    "{} `git worktree prune` failed in {key}",
                    Paint::err().mark_warn()
                );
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
        estimate += bytes;
        removed
            .push(json!({"kind": "agents", "project": a.project, "name": a.name, "bytes": bytes}));
    }
    let freed = match (before, reclaim::free_bytes(&vol).ok()) {
        (Some(b), Some(a)) => a as i64 - b as i64,
        _ => 0,
    };
    emit(
        ctx,
        &json!({ "removed": removed, "freed_bytes": freed, "estimate": estimate, "skipped": skipped }),
        || {
            let pe = Paint::err();
            for s in &skipped {
                eprintln!(
                    "{} skipped {}: {}",
                    pe.mark_warn(),
                    s["path"].as_str().or(s["name"].as_str()).unwrap_or("?"),
                    s["reason"].as_str().unwrap_or("?")
                );
            }
            let p = Paint::out();
            format!(
                "{} removed {} item(s), freed {} on disk {}\n",
                p.mark_ok(),
                removed.len(),
                human_bytes(freed as f64),
                p.dim(&format!("(estimated {})", human_bytes(estimate as f64)))
            )
        },
    )
}
