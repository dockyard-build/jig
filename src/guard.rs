//! `jig guard`: a resident watcher that keeps free disk, memory and stray dev processes within
//! budgets. It removes only what `reclaim` classifies `safe` (re-checked by `reclaim::apply`) and
//! stops only what `procs::candidates` picks.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use fs4::FileExt;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(debug_assertions)]
use serde_json::json;

use crate::brand;
use crate::config::Config;
use crate::output::JigError;
use crate::paths::{self, Project};
use crate::procs::{self, History, KillReason, Proc, WorktreeState};
use crate::reclaim::{self, Class, ItemKind, Pick, Report, ScanOpts, Selection};
use crate::util::{LOG_MAX, human_bytes};
use crate::worktree::rfc3339;

const GB: u64 = 1 << 30;
/// An item, process or error acted on is left alone this long before it is tried again.
const COOL_DOWN: Duration = Duration::from_secs(3600);
/// Processes are sampled at most this often (the rules work in minutes and hours), except
/// under memory pressure. ponytail: a constant; make it a budget if anyone needs it tighter.
const PROC_EVERY: Duration = Duration::from_secs(30);
/// A fall in free space this large since the last scan triggers a new one.
const DROP: u64 = 2 * GB;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Auto,
    Notify,
}

/// `[guard]` in the global config.
#[derive(Debug, Clone, Serialize)]
pub struct Budgets {
    pub sample_secs: u64,
    pub scan_mins: u64,
    /// Between scans while free disk is above `disk_warn_gb`.
    pub idle_scan_mins: u64,
    pub disk_warn_gb: u64,
    pub disk_critical_gb: u64,
    pub disk_target_gb: u64,
    pub cpu_percent: u32,
    pub cpu_minutes: u64,
    pub idle_hours: u64,
    pub mode: Mode,
}

impl Default for Budgets {
    fn default() -> Budgets {
        Budgets {
            sample_secs: 5,
            scan_mins: 10,
            idle_scan_mins: 60,
            disk_warn_gb: 20,
            disk_critical_gb: 10,
            disk_target_gb: 30,
            cpu_percent: 90,
            cpu_minutes: 15,
            idle_hours: 24,
            mode: Mode::Auto,
        }
    }
}

fn bad(msg: String) -> anyhow::Error {
    JigError::new("bad_config", msg).into()
}

impl Budgets {
    /// Global layer only (every `guard.*` key is local-only): a cloned repo can't loosen them.
    pub fn load(cfg: &Config) -> Result<Budgets> {
        let d = Budgets::default();
        let num = |k: &str, def: u64| -> Result<u64> {
            match cfg.get_global_str(&format!("guard.{k}")) {
                None => Ok(def),
                Some(s) => s
                    .trim()
                    .parse()
                    .map_err(|_| bad(format!("guard.{k} must be a whole number, got `{s}`"))),
            }
        };
        Ok(Budgets {
            sample_secs: num("sample_secs", d.sample_secs)?.max(1),
            scan_mins: num("scan_mins", d.scan_mins)?.max(1),
            idle_scan_mins: num("idle_scan_mins", d.idle_scan_mins)?.max(1),
            disk_warn_gb: num("disk_warn_gb", d.disk_warn_gb)?,
            disk_critical_gb: num("disk_critical_gb", d.disk_critical_gb)?,
            disk_target_gb: num("disk_target_gb", d.disk_target_gb)?,
            cpu_percent: num("cpu_percent", d.cpu_percent.into())?.min(u32::MAX.into()) as u32,
            cpu_minutes: num("cpu_minutes", d.cpu_minutes)?,
            idle_hours: num("idle_hours", d.idle_hours)?,
            mode: match cfg.get_global_str("guard.mode").as_deref() {
                None | Some("auto") => Mode::Auto,
                Some("notify") => Mode::Notify,
                Some(o) => {
                    return Err(bad(format!("guard.mode must be auto or notify, got `{o}`")));
                }
            },
        })
    }
}

/// How low free disk is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Zone {
    #[default]
    Ok,
    Warn,
    Critical,
}

/// What one tick did (or, in notify mode or a dry run, would do).
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Notify {
        title: String,
        body: String,
    },
    Scan {
        items: usize,
        safe_bytes: u64,
        seconds: u64,
    },
    Remove {
        path: PathBuf,
        kind: ItemKind,
        estimate: u64,
        /// Real change in free bytes.
        freed: i64,
        result: String,
    },
    Prune {
        freed: i64,
        result: String,
    },
    Stop {
        pid: u32,
        name: String,
        cwd: Option<PathBuf>,
        reason: KillReason,
        result: String,
    },
    Error {
        message: String,
    },
}

/// What the last tick left in `<state>/guard-status.json`.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Tick {
    pid: u32,
    last_tick: u64,
    free_bytes: Option<u64>,
    zone: Zone,
    last_scan: Option<u64>,
    /// Cool-downs (key → unix time acted on), so a restart doesn't retry everything at once.
    #[serde(default)]
    cool: HashMap<String, u64>,
}

pub struct GuardState {
    pub budgets: Budgets,
    /// Canonical, so they compare with process working directories.
    pub roots: Vec<PathBuf>,
    pub idle_days: u64,
    pub depth: usize,
    report: Option<Report>,
    /// When the scan behind `report` started.
    report_at: Option<SystemTime>,
    last_scan: Option<SystemTime>,
    free_at_scan: u64,
    rescan: bool,
    zone: Zone,
    cool: HashMap<String, SystemTime>,
    history: History,
    saved: Option<SystemTime>,
    procs_at: Option<SystemTime>,
    /// The scan running in the background, so sampling and process rules keep going meanwhile.
    scan_job: Option<std::thread::JoinHandle<Result<Report>>>,
    /// Wait for a started scan within the tick (`run --once`).
    pub wait_for_scan: bool,
}

impl GuardState {
    /// The zone survives restarts so a restarted guard doesn't announce the same crossing again.
    pub fn load(cfg: &Config) -> Result<GuardState> {
        let last = read_tick().unwrap_or_default();
        let mut st = GuardState {
            budgets: Budgets::default(),
            roots: vec![],
            idle_days: 14,
            depth: 6,
            report: None,
            report_at: None,
            last_scan: None,
            free_at_scan: 0,
            rescan: false,
            zone: last.zone,
            cool: last
                .cool
                .into_iter()
                .map(|(k, t)| (k, UNIX_EPOCH + Duration::from_secs(t)))
                .collect(),
            history: History::load(&History::default_path()?),
            saved: None,
            procs_at: None,
            scan_job: None,
            wait_for_scan: false,
        };
        st.reload(cfg)?;
        Ok(st)
    }

    /// Pick up config changes.
    pub fn reload(&mut self, cfg: &Config) -> Result<()> {
        let s = crate::commands::sys::settings(cfg)?;
        self.budgets = Budgets::load(cfg)?;
        self.roots = s
            .roots
            .iter()
            .map(|r| r.canonicalize().unwrap_or_else(|_| r.clone()))
            .collect();
        self.idle_days = s.stale_days;
        self.depth = s.depth;
        Ok(())
    }

    /// How often to scan in the current zone: rarely while disk is fine.
    fn interval(&self) -> Duration {
        let mins = match self.zone {
            Zone::Ok => self.budgets.idle_scan_mins,
            _ => self.budgets.scan_mins,
        };
        Duration::from_secs(mins * 60)
    }

    /// True, starting a cool-down, when `key` wasn't acted on within [`COOL_DOWN`].
    fn cool_off(&mut self, key: String, now: SystemTime) -> bool {
        if self
            .cool
            .get(&key)
            .is_some_and(|t| since(now, *t) < COOL_DOWN)
        {
            return false;
        }
        self.cool.insert(key, now);
        true
    }

    /// An error, logged once per cool-down so a persistent one doesn't flood the log.
    fn error(&mut self, message: String, now: SystemTime, out: &mut Vec<Action>) {
        if self.cool_off(format!("error:{message}"), now) {
            out.push(Action::Error { message });
        }
    }
}

fn since(now: SystemTime, then: SystemTime) -> Duration {
    now.duration_since(then).unwrap_or_default()
}

fn unix(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

fn time(secs: u64) -> String {
    rfc3339(secs as i64)
}

/// One iteration: sample disk and processes, scan when due, act within the budgets, log and
/// notify. In notify mode or with `dry` nothing is removed or stopped.
pub fn tick(st: &mut GuardState, now: SystemTime, dry: bool) -> Vec<Action> {
    let mut out = vec![];
    if paused_until().is_some_and(|t| t > now) {
        return out;
    }
    let dry = dry || st.budgets.mode == Mode::Notify;
    st.cool.retain(|_, t| since(now, *t) < COOL_DOWN);
    let free = match disk_free(&st.roots) {
        Ok(f) => {
            disk(st, now, f, dry, &mut out);
            Some(f)
        }
        Err(e) => {
            st.error(format!("measuring free space: {e:#}"), now, &mut out);
            None
        }
    };
    processes(st, now, dry, &mut out);
    for a in &out {
        if let Err(e) = log(now, a) {
            eprintln!(
                "{} writing the guard log: {e:#}",
                crate::ui::Paint::err().mark_warn()
            );
        }
        if let Action::Notify { title, body } = a {
            notify(title, body);
        }
    }
    let t = Tick {
        pid: std::process::id(),
        last_tick: unix(now),
        free_bytes: free,
        zone: st.zone,
        last_scan: st.last_scan.map(unix),
        cool: st.cool.iter().map(|(k, t)| (k.clone(), unix(*t))).collect(),
    };
    if let Err(e) = write_tick(&t) {
        eprintln!(
            "{} writing the guard status: {e:#}",
            crate::ui::Paint::err().mark_warn()
        );
    }
    out
}

/// Free bytes on the fullest volume holding a root, or `/`.
fn disk_free(roots: &[PathBuf]) -> Result<u64> {
    // Test seam: one reading per tick, so a test's list of fake values lines up with ticks.
    #[cfg(debug_assertions)]
    if std::env::var_os("JIG_FAKE_FREE_BYTES").is_some() {
        return reclaim::free_bytes(Path::new("/"));
    }
    let mut seen = HashSet::new();
    let mut min: Option<u64> = None;
    for p in roots.iter().map(PathBuf::as_path).chain([Path::new("/")]) {
        let Ok(m) = fs::metadata(p) else { continue };
        if seen.insert(crate::clutter::dev(&m)) {
            let f = reclaim::free_bytes(p)?;
            min = Some(min.map_or(f, |m| m.min(f)));
        }
    }
    min.context("no volume to measure")
}

fn disk(st: &mut GuardState, now: SystemTime, free: u64, dry: bool, out: &mut Vec<Action>) {
    let b = st.budgets.clone();
    let zone = if free < b.disk_critical_gb * GB {
        Zone::Critical
    } else if free < b.disk_warn_gb * GB {
        Zone::Warn
    } else {
        Zone::Ok
    };
    let crossed = zone != st.zone;
    if zone > st.zone {
        let (title, limit) = match zone {
            Zone::Critical => ("Disk space critical", b.disk_critical_gb),
            _ => ("Disk space low", b.disk_warn_gb),
        };
        let mut body = format!("{} free, under {limit} GB.", human_bytes(free as f64));
        if zone == Zone::Critical && dry {
            body.push_str(" Nothing will be removed (notify mode).");
        }
        out.push(Action::Notify {
            title: title.into(),
            body,
        });
    }
    st.zone = zone;
    let due = st.rescan
        || scan_due(
            zone,
            crossed,
            st.last_scan.map(|t| since(now, t)),
            st.interval(),
            st.free_at_scan.saturating_sub(free),
        );
    // A report this old says little about what is safe or who owns a process now.
    if st
        .report_at
        .is_some_and(|t| since(now, t) > 3 * st.interval())
    {
        st.report = None;
    }
    if due && st.scan_job.is_none() {
        let opts = ScanOpts {
            depth: st.depth,
            only: None,
            budget: None,
            // `gh` only when space is short: merged-or-gone from git alone is enough to idle.
            prs: zone != Zone::Ok,
            cache_sizes: true,
        };
        let (roots, idle) = (st.roots.clone(), st.idle_days);
        st.scan_job = Some(std::thread::spawn(move || {
            reclaim::scan(&roots, idle, &opts)
        }));
        st.last_scan = Some(now);
        st.free_at_scan = free;
        st.rescan = false;
    }
    if st
        .scan_job
        .as_ref()
        .is_some_and(|j| st.wait_for_scan || j.is_finished())
        && let Some(job) = st.scan_job.take()
    {
        let started = st.last_scan;
        let done = job
            .join()
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the scan panicked")));
        match done {
            Ok(r) => {
                let safe = reclaim::totals(&r)
                    .into_iter()
                    .find(|t| t.0 == Class::Safe)
                    .map_or(0, |t| t.2);
                out.push(Action::Scan {
                    items: r.items.len(),
                    safe_bytes: safe,
                    seconds: r.seconds,
                });
                st.report = Some(r);
                st.report_at = started;
            }
            Err(e) => st.error(format!("scanning: {e:#}"), now, out),
        }
    }
    if zone == Zone::Critical
        && let Some(r) = st.report.take()
    {
        reclaim_space(st, &r, free, now, dry, out);
        st.report = Some(r);
    }
}

/// A scan is due on a threshold crossing, when the zone's interval has passed, or, once space
/// is short, after a drop of more than [`DROP`]. While disk is fine a drop alone doesn't scan:
/// a busy machine moves gigabytes a minute and nothing is acted on above `disk_warn_gb`.
fn scan_due(
    zone: Zone,
    crossed: bool,
    since_last: Option<Duration>,
    interval: Duration,
    dropped: u64,
) -> bool {
    crossed || since_last.is_none_or(|d| d >= interval) || (zone != Zone::Ok && dropped > DROP)
}

/// Free space until `disk_target_gb`: safe build folders oldest first, then safe worktrees
/// largest first, then `pnpm store prune`. Never review or keep items.
fn reclaim_space(
    st: &mut GuardState,
    r: &Report,
    mut free: u64,
    now: SystemTime,
    dry: bool,
    out: &mut Vec<Action>,
) {
    let target = st.budgets.disk_target_gb * GB;
    let safe = |k: ItemKind| -> Vec<usize> {
        (0..r.items.len())
            .filter(|&n| r.items[n].kind == k && r.items[n].class == Class::Safe)
            .collect()
    };
    let mut builds = safe(ItemKind::Build);
    builds.sort_by_key(|&n| std::cmp::Reverse(r.items[n].age_days));
    let (mut removed, mut freed) = (0, 0i64);
    let mut worktrees = safe(ItemKind::Worktree);
    worktrees.sort_by_key(|&n| std::cmp::Reverse(r.items[n].reclaimable));
    for n in builds.into_iter().chain(worktrees) {
        if free >= target {
            break;
        }
        if !st.cool_off(format!("path:{}", r.items[n].path.display()), now) {
            continue;
        }
        let sel = Selection {
            pick: Pick::Indices(vec![n]),
            forced: vec![],
            unchecked_ok: false,
        };
        match reclaim::apply(r, &sel, dry) {
            Ok(outcomes) => {
                for o in outcomes {
                    let gain = if o.result == "removed" {
                        removed += 1;
                        freed += o.freed;
                        o.freed
                    } else if o.result.starts_with("would") {
                        o.estimate as i64
                    } else {
                        0
                    };
                    // Measured again across every volume once something really went.
                    free = match o.result == "removed" {
                        true => disk_free(&st.roots).unwrap_or(free.saturating_add_signed(gain)),
                        false => free.saturating_add_signed(gain),
                    };
                    out.push(Action::Remove {
                        path: o.path,
                        kind: o.kind,
                        estimate: o.estimate,
                        freed: o.freed,
                        result: o.result,
                    });
                }
            }
            Err(e) => st.error(format!("removing: {e:#}"), now, out),
        }
    }
    if free < target
        && crate::agents::launch::on_path("pnpm")
        && st.cool_off("pnpm store prune".into(), now)
    {
        let (gain, result) = if dry {
            (0, "would run `pnpm store prune`".to_string())
        } else {
            prune_pnpm(st.roots.first().map_or(Path::new("/"), PathBuf::as_path))
        };
        freed += gain.max(0);
        free = match dry {
            true => free,
            false => disk_free(&st.roots).unwrap_or(free.saturating_add_signed(gain)),
        };
        out.push(Action::Prune {
            freed: gain,
            result,
        });
    }
    if removed > 0 {
        st.rescan = true;
    }
    if freed > 0 {
        out.push(Action::Notify {
            title: "Disk space freed".into(),
            body: format!(
                "Freed {} ({removed} item(s) removed); {} free.",
                human_bytes(freed as f64),
                human_bytes(free as f64)
            ),
        });
    }
}

fn prune_pnpm(vol: &Path) -> (i64, String) {
    let before = reclaim::free_bytes(vol).ok();
    let ok = Command::new("pnpm")
        .args(["store", "prune"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let gain = match (before, reclaim::free_bytes(vol).ok()) {
        (Some(b), Some(a)) => a as i64 - b as i64,
        _ => 0,
    };
    let result = if ok {
        "pruned"
    } else {
        "failed: pnpm store prune"
    };
    (gain, result.into())
}

fn processes(st: &mut GuardState, now: SystemTime, dry: bool, out: &mut Vec<Action>) {
    let memory_critical = memory_critical();
    if !st.wait_for_scan
        && !memory_critical
        && st.procs_at.is_some_and(|t| since(now, t) < PROC_EVERY)
    {
        return;
    }
    st.procs_at = Some(now);
    let all = procs::snapshot();
    let secs = unix(now);
    // Only dev tooling can be a candidate, so only it needs a history.
    let dev: Vec<Proc> = all
        .iter()
        .filter(|p| procs::is_dev_tool(p))
        .cloned()
        .collect();
    st.history.update(&dev, secs, st.budgets.cpu_percent as f32);
    if st
        .saved
        .is_none_or(|t| since(now, t) >= Duration::from_secs(60))
    {
        if let Err(e) = st.history.save() {
            st.error(format!("saving process history: {e:#}"), now, out);
        }
        st.saved = Some(now);
    }
    // Before the first scan nothing is attributed to a checkout, so nothing is a candidate.
    let Some(report) = &st.report else { return };
    let exempt = match procs::exempt_pids(&all) {
        Ok(e) => e,
        Err(e) => {
            let msg = format!("stopping nothing: agent records can't be read: {e:#}");
            st.error(msg, now, out);
            return;
        }
    };
    let budgets = procs::Budgets {
        cpu_percent: st.budgets.cpu_percent as f32,
        cpu_minutes: st.budgets.cpu_minutes,
        idle_hours: st.budgets.idle_hours,
        memory_critical,
    };
    let found = procs::candidates(
        &all,
        &st.roots,
        &st.history,
        &budgets,
        &WorktreeState::from_report(report),
        &exempt,
        secs,
    );
    let mut stopped = vec![];
    let mut memory_done = false;
    for (p, reason) in found {
        // Under memory pressure stop one at a time: the next tick checks the pressure again.
        if reason == KillReason::MemoryCritical {
            if memory_done {
                continue;
            }
            memory_done = true;
        }
        if !st.cool_off(format!("pid:{}:{}", p.pid, p.start), now) {
            continue;
        }
        let result = match procs::terminate(&p, dry) {
            Ok(true) if dry => "would stop".to_string(),
            Ok(true) => {
                stopped.push(format!("{} ({})", p.name, p.pid));
                "stopped".into()
            }
            Ok(false) => "skipped: already gone, or its pid was reused".into(),
            Err(e) => format!("failed: {e:#}"),
        };
        out.push(Action::Stop {
            pid: p.pid,
            name: p.name,
            cwd: p.cwd,
            reason,
            result,
        });
    }
    if !stopped.is_empty() {
        out.push(Action::Notify {
            title: "Stopped dev processes".into(),
            body: stopped.join(", "),
        });
    }
}

fn memory_critical() -> bool {
    // Test seam: `critical` pretends memory pressure is critical.
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("JIG_FAKE_MEMORY_PRESSURE") {
        return v == "critical";
    }
    os_memory_critical()
}

#[cfg(target_os = "macos")]
fn os_memory_critical() -> bool {
    let mut level: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>();
    // SAFETY: a NUL-terminated name and an out-parameter of the size passed in `len`.
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&mut level as *mut libc::c_int).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    rc == 0 && level >= 4 // 1 normal, 2 warn, 4 critical
}

#[cfg(target_os = "linux")]
fn os_memory_critical() -> bool {
    // ponytail: "full avg10 >= 10%" is a heuristic; make it a budget if it misfires.
    fs::read_to_string("/proc/pressure/memory")
        .ok()
        .and_then(|s| {
            let full = s.lines().find(|l| l.starts_with("full"))?.to_string();
            full.split_whitespace()
                .find_map(|f| f.strip_prefix("avg10="))?
                .parse::<f64>()
                .ok()
        })
        .is_some_and(|v| v >= 10.0)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn os_memory_critical() -> bool {
    false
}

/// A desktop notification (macOS `osascript`, else `notify-send`); silent when neither works.
pub fn notify(title: &str, body: &str) {
    let title = format!("{} guard: {title}", brand::BIN);
    // Test seam: record notifications in a file instead of showing them.
    #[cfg(debug_assertions)]
    if let Some(p) = std::env::var_os("JIG_NOTIFY_LOG") {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(p) {
            use std::io::Write as _;
            let _ = writeln!(f, "{}", json!({ "title": title, "body": body }));
        }
        return;
    }
    let mut c = if cfg!(target_os = "macos") {
        let mut c = Command::new("osascript");
        // Text goes in as arguments, never into the script source.
        c.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            &title,
            body,
        ]);
        c
    } else {
        let mut c = Command::new("notify-send");
        c.args([&title, body]);
        c
    };
    let _ = c
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// `<state>/guard.log`: one JSON line per action.
pub fn log_path() -> Result<PathBuf> {
    Ok(paths::state_dir()?.join("guard.log"))
}

fn log(now: SystemTime, a: &Action) -> Result<()> {
    let mut v = serde_json::to_value(a)?;
    v["time"] = time(unix(now)).into();
    crate::util::append_log(&log_path()?, &v.to_string())
}

/// The last `n` lines of the guard log.
pub fn log_tail(n: usize) -> Result<Vec<Value>> {
    let text = match fs::read_to_string(log_path()?) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let lines: Vec<&str> = text.lines().collect();
    Ok(lines[lines.len().saturating_sub(n)..]
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect())
}

fn tick_path() -> Result<PathBuf> {
    Ok(paths::state_dir()?.join("guard-status.json"))
}

fn read_tick() -> Option<Tick> {
    serde_json::from_str(&fs::read_to_string(tick_path().ok()?).ok()?).ok()
}

fn write_tick(t: &Tick) -> Result<()> {
    let p = tick_path()?;
    if let Some(d) = p.parent() {
        fs::create_dir_all(d)?;
    }
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, serde_json::to_string(t)?)?;
    fs::rename(&tmp, &p).with_context(|| format!("replacing {}", p.display()))
}

fn pause_path() -> Result<PathBuf> {
    Ok(paths::state_dir()?.join("guard-pause"))
}

/// When a pause ends, if one was set (it may be over).
pub fn paused_until() -> Option<SystemTime> {
    let s = fs::read_to_string(pause_path().ok()?).ok()?;
    Some(UNIX_EPOCH + Duration::from_secs(s.trim().parse().ok()?))
}

/// The loop does nothing until `now + d`.
pub fn pause(d: Duration) -> Result<SystemTime> {
    let until = SystemTime::now() + d;
    let p = pause_path()?;
    if let Some(dir) = p.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&p, unix(until).to_string()).with_context(|| format!("writing {}", p.display()))?;
    Ok(until)
}

/// End a pause; false when there was none.
pub fn resume() -> Result<bool> {
    match fs::remove_file(pause_path()?) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

fn lock_path() -> Result<PathBuf> {
    Ok(paths::state_dir()?.join("guard.lock"))
}

/// The single-instance lock, held for as long as the returned file lives.
pub fn lock() -> Result<File> {
    let p = lock_path()?;
    if let Some(d) = p.parent() {
        fs::create_dir_all(d)?;
    }
    let f = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&p)
        .with_context(|| format!("opening {}", p.display()))?;
    if FileExt::try_lock(&f).is_err() {
        return Err(JigError::new(
            "guard_running",
            format!("another `{} guard run` is already running", brand::BIN),
        )
        .with_hint(format!("{} guard status", brand::BIN))
        .into());
    }
    Ok(f)
}

/// Is a guard holding the lock?
pub fn running() -> bool {
    lock_path()
        .ok()
        .and_then(|p| OpenOptions::new().write(true).open(p).ok())
        .is_some_and(|f| FileExt::try_lock(&f).is_err())
}

/// The service's stdout/stderr file grows without bound under launchd: start it afresh past
/// 5 MB.
fn trim_service_output() {
    if let Ok(p) = paths::state_dir().map(|d| d.join("guard.out"))
        && fs::metadata(&p).is_ok_and(|m| m.len() > LOG_MAX)
        && let Ok(f) = OpenOptions::new().write(true).open(&p)
    {
        let _ = f.set_len(0);
    }
}

/// The config the loop reads: global file and environment only.
fn config() -> Result<Config> {
    Config::load(&Project {
        root: PathBuf::from("/"),
        git_root: None,
        common_dir: None,
        config: None,
    })
}

/// The watcher: one tick every `sample_secs` at low priority, config re-read every minute.
/// With `once`, one tick and its actions.
pub fn run(once: bool, dry: bool) -> Result<Vec<Action>> {
    let _lock = lock()?;
    if !once {
        trim_service_output();
    }
    // Scans and everything they start (du, git) run at low priority.
    #[cfg(unix)]
    // SAFETY: nice(2) has no memory-safety preconditions.
    unsafe {
        libc::nice(10);
    }
    let mut st = GuardState::load(&config()?)?;
    st.wait_for_scan = once;
    let mut read_at = SystemTime::now();
    loop {
        let now = SystemTime::now();
        if since(now, read_at) >= Duration::from_secs(60) {
            read_at = now;
            if let Err(e) = config().and_then(|c| st.reload(&c)) {
                let mut out = vec![];
                st.error(format!("reading config: {e:#}"), now, &mut out);
                for a in &out {
                    let _ = log(now, a);
                }
            }
        }
        let actions = tick(&mut st, now, dry);
        if once {
            return Ok(actions);
        }
        std::thread::sleep(Duration::from_secs(st.budgets.sample_secs));
    }
}

#[derive(Debug, Serialize)]
pub struct Status {
    pub running: bool,
    pub installed: bool,
    pub service: Option<PathBuf>,
    pub paused_until: Option<String>,
    pub budgets: Budgets,
    pub pid: Option<u32>,
    pub last_tick: Option<String>,
    pub free_bytes: Option<u64>,
    pub zone: Option<Zone>,
    pub last_scan: Option<String>,
    pub last_actions: Vec<Value>,
}

pub fn status(cfg: &Config) -> Result<Status> {
    let running = running();
    let t = read_tick();
    let service = service_path().ok();
    Ok(Status {
        running,
        installed: service.as_ref().is_some_and(|p| p.exists()),
        service,
        paused_until: paused_until()
            .filter(|t| *t > SystemTime::now())
            .map(|t| time(unix(t))),
        budgets: Budgets::load(cfg)?,
        pid: t.as_ref().filter(|_| running).map(|t| t.pid),
        last_tick: t.as_ref().map(|t| time(t.last_tick)),
        free_bytes: t.as_ref().and_then(|t| t.free_bytes),
        zone: t.as_ref().map(|t| t.zone),
        last_scan: t.as_ref().and_then(|t| t.last_scan).map(time),
        last_actions: log_tail(10)?,
    })
}

// --- The login service. ---

/// Reverse DNS of the repo owner: `https://github.com/owner/repo` → `com.github.owner.jig.guard`.
pub fn label() -> String {
    let rest = brand::REPO_URL
        .split_once("://")
        .map_or(brand::REPO_URL, |(_, r)| r);
    let mut parts = rest.split('/');
    let host: Vec<&str> = parts.next().unwrap_or_default().rsplit('.').collect();
    let owner = parts.next().unwrap_or_default();
    format!("{}.{owner}.{}.guard", host.join("."), brand::BIN)
}

fn unit_name() -> String {
    format!("{}-guard.service", brand::BIN)
}

fn unsupported() -> anyhow::Error {
    JigError::new(
        "usage",
        format!(
            "`{} guard install` supports macOS (launchd) and Linux (systemd --user)",
            brand::BIN
        ),
    )
    .into()
}

pub fn service_path() -> Result<PathBuf> {
    let home = dirs::home_dir().context("can't find your home directory")?;
    if cfg!(target_os = "macos") {
        Ok(home
            .join("Library/LaunchAgents")
            .join(format!("{}.plist", label())))
    } else if cfg!(target_os = "linux") {
        Ok(home.join(".config/systemd/user").join(unit_name()))
    } else {
        Err(unsupported())
    }
}

#[cfg(unix)]
fn uid() -> u32 {
    // SAFETY: getuid has no preconditions.
    unsafe { libc::getuid() }
}

#[cfg(not(unix))]
fn uid() -> u32 {
    0
}

/// The service manager commands that start (`load`) or stop it.
fn manager(load: bool) -> Vec<Vec<String>> {
    let s = |v: &[&str]| v.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    if cfg!(target_os = "macos") {
        let domain = format!("gui/{}", uid());
        let target = format!("{domain}/{}", label());
        let path = service_path()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut v = vec![s(&["launchctl", "bootout", &target])];
        if load {
            v.push(s(&["launchctl", "bootstrap", &domain, &path]));
        }
        v
    } else if load {
        vec![
            s(&["systemctl", "--user", "daemon-reload"]),
            s(&["systemctl", "--user", "enable", "--now", &unit_name()]),
        ]
    } else {
        vec![
            s(&["systemctl", "--user", "disable", "--now", &unit_name()]),
            s(&["systemctl", "--user", "daemon-reload"]),
        ]
    }
}

/// Run `cmd`; its failure is an error unless `may_fail` (unloading what isn't loaded).
fn exec(cmd: &[String], may_fail: bool) -> Result<()> {
    let out = Command::new(&cmd[0])
        .args(&cmd[1..])
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {}", cmd[0]))?;
    if !out.status.success() && !may_fail {
        return Err(JigError::new(
            "service_failed",
            format!(
                "`{}` failed: {}",
                cmd.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        )
        .into());
    }
    Ok(())
}

fn xml(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The environment the service runs with: this shell's PATH (so `git`, `gh`, `pnpm` resolve) and
/// any jig file locations set here.
fn service_env() -> Vec<(String, String)> {
    let mut names = vec!["PATH".to_string()];
    names.extend(["CONFIG", "STATE_DIR", "DATA_DIR"].map(|n| format!("{}{n}", brand::ENV_PREFIX)));
    names
        .into_iter()
        .filter_map(|n| std::env::var(&n).ok().map(|v| (n, v)))
        .collect()
}

fn service_file(exe: &Path, state: &Path) -> String {
    let exe = exe.to_string_lossy();
    let env = service_env();
    if cfg!(target_os = "macos") {
        let out = xml(&state.join("guard.out").to_string_lossy());
        let vars: String = env
            .iter()
            .map(|(k, v)| format!("    <key>{}</key><string>{}</string>\n", xml(k), xml(v)))
            .collect();
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
    <string>{exe}</string>
    <string>guard</string>
    <string>run</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ThrottleInterval</key>
  <integer>60</integer>
  <key>ProcessType</key>
  <string>Background</string>
  <key>StandardOutPath</key>
  <string>{out}</string>
  <key>StandardErrorPath</key>
  <string>{out}</string>
  <key>EnvironmentVariables</key>
  <dict>
{vars}  </dict>
</dict>
</plist>
"#,
            label = xml(&label()),
            exe = xml(&exe),
        )
    } else {
        let vars: String = env
            .iter()
            .map(|(k, v)| format!("Environment=\"{k}={}\"\n", v.replace('"', "\\\"")))
            .collect();
        format!(
            "[Unit]\nDescription={bin} guard: disk, memory and CPU budgets for dev work\n\n\
             [Service]\nExecStart=\"{exe}\" guard run\nRestart=on-failure\nRestartSec=60\nNice=10\n\
             {vars}\n[Install]\nWantedBy=default.target\n",
            bin = brand::BIN,
        )
    }
}

#[derive(Debug, Serialize)]
pub struct ServiceChange {
    pub path: PathBuf,
    pub dry_run: bool,
    /// The service file existed before (uninstall) / was written (install).
    pub removed: bool,
    pub commands: Vec<String>,
}

/// The program the service runs: the `jig` on PATH when it is this same executable (so a
/// Homebrew upgrade, which moves the versioned Cellar path, keeps working), else this
/// executable's path made absolute, never resolved through symlinks. Relative PATH entries are
/// skipped.
pub(crate) fn service_exe(current: &Path, path_var: Option<&std::ffi::OsStr>) -> PathBuf {
    let me = current.canonicalize().ok();
    path_var
        .into_iter()
        .flat_map(std::env::split_paths)
        // A relative entry means something else once the service runs from another directory.
        .filter(|d| d.is_absolute())
        .map(|d| d.join(brand::BIN))
        .find(|p| me.is_some() && p.canonicalize().ok() == me)
        .unwrap_or_else(|| std::path::absolute(current).unwrap_or_else(|_| current.to_path_buf()))
}

/// Write the service file and start it; with `dry_run`, only say what would happen.
pub fn install(dry_run: bool) -> Result<ServiceChange> {
    let path = service_path()?;
    let exe = service_exe(
        &std::env::current_exe()?,
        std::env::var_os("PATH").as_deref(),
    );
    let state = paths::state_dir()?;
    let cmds = manager(true);
    let change = ServiceChange {
        path: path.clone(),
        dry_run,
        removed: false,
        commands: cmds.iter().map(|c| c.join(" ")).collect(),
    };
    if dry_run {
        return Ok(change);
    }
    fs::create_dir_all(&state)?;
    if let Some(d) = path.parent() {
        fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    fs::write(&path, service_file(&exe, &state))
        .with_context(|| format!("writing {}", path.display()))?;
    for (n, c) in cmds.iter().enumerate() {
        if cfg!(target_os = "macos") && n == 0 {
            // `bootout` of a service that isn't loaded fails, and that's fine.
            exec(c, true)?;
        } else if cfg!(target_os = "macos") {
            // Right after a bootout launchd can refuse the bootstrap for a moment.
            let mut tries = 1;
            while let Err(e) = exec(c, false) {
                if tries == 5 {
                    return Err(e);
                }
                tries += 1;
                std::thread::sleep(Duration::from_millis(500));
            }
        } else {
            exec(c, false)?;
        }
    }
    Ok(change)
}

/// Stop the service and remove its file.
pub fn uninstall(dry_run: bool) -> Result<ServiceChange> {
    let path = service_path()?;
    let exists = path.exists();
    let cmds = if exists { manager(false) } else { vec![] };
    let change = ServiceChange {
        path: path.clone(),
        dry_run,
        removed: exists,
        commands: cmds.iter().map(|c| c.join(" ")).collect(),
    };
    if dry_run || !exists {
        return Ok(change);
    }
    // Stop first; a service that isn't running is fine.
    if let Some(c) = cmds.first() {
        exec(c, true)?;
    }
    fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
    for c in cmds.iter().skip(1) {
        exec(c, true)?;
    }
    Ok(change)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_due_ignores_drops_while_disk_is_fine() {
        let (m, h) = (Duration::from_secs(60), Duration::from_secs(3600));
        assert!(scan_due(Zone::Ok, false, None, h, 0), "first tick");
        assert!(!scan_due(Zone::Ok, false, Some(m), h, 5 * GB));
        assert!(scan_due(Zone::Ok, false, Some(h), h, 0));
        assert!(scan_due(Zone::Ok, true, Some(m), h, 0), "crossing");
        assert!(scan_due(Zone::Warn, false, Some(m), 10 * m, 5 * GB));
        assert!(!scan_due(Zone::Warn, false, Some(m), 10 * m, GB));
    }

    #[test]
    fn label_is_reverse_dns_of_the_repo_owner() {
        assert_eq!(
            label(),
            format!("com.github.sneddonisaac.{}.guard", brand::BIN)
        );
    }

    #[cfg(unix)]
    #[test]
    fn service_exe_keeps_symlinked_paths() {
        let t = tempfile::tempdir().unwrap();
        let cellar = t.path().join("Cellar/1.0/bin");
        let bin = t.path().join("bin");
        fs::create_dir_all(&cellar).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let real = cellar.join(brand::BIN);
        fs::write(&real, "").unwrap();
        let link = bin.join(brand::BIN);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let path = std::env::join_paths([&bin]).unwrap();
        // Running the real file, the PATH entry for it wins.
        assert_eq!(service_exe(&real, Some(&path)), link);
        // A symlinked path not on PATH is kept as given.
        assert_eq!(service_exe(&link, None), link);
        // Another `jig` on PATH is not this one.
        let other = t.path().join("other");
        fs::write(&other, "").unwrap();
        assert_eq!(service_exe(&other, Some(&path)), other);
    }

    #[test]
    fn service_exe_is_always_absolute() {
        // A relative PATH entry that leads to this binary is skipped: the service runs elsewhere.
        let t = tempfile::tempdir_in(".").unwrap();
        let real = t.path().canonicalize().unwrap().join(brand::BIN);
        fs::write(&real, "").unwrap();
        let rel = Path::new(t.path().file_name().unwrap());
        let path = std::env::join_paths([rel]).unwrap();
        assert_eq!(service_exe(&real, Some(&path)), real);
        // A relative current_exe is made absolute, without resolving symlinks.
        let got = service_exe(Path::new("some/dir/jig"), None);
        assert!(got.is_absolute(), "{got:?}");
        assert!(got.ends_with("some/dir/jig"), "{got:?}");
    }

    #[test]
    fn plist_escapes_paths() {
        if cfg!(target_os = "macos") {
            let f = service_file(Path::new("/a & b/jig"), Path::new("/s"));
            assert!(f.contains("<string>/a &amp; b/jig</string>"), "{f}");
        }
    }
}
