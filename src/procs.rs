//! Dev processes: which checkout they belong to, how long they have been idle or busy, and
//! stopping them without ever signalling a process that merely reused their pid.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::reclaim::{Class, ItemKind, Report, WtFacts, classify_worktree};

#[derive(Debug, Clone, Serialize)]
pub struct Proc {
    pub pid: u32,
    /// Start time, unix seconds: with the pid, the process's identity.
    pub start: u64,
    pub ppid: u32,
    pub name: String,
    #[serde(skip)]
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Cumulative CPU time.
    pub cpu_secs: f64,
    /// Of one core, so it can pass 100.
    pub cpu_pct: f32,
    pub rss: u64,
}

/// Dev tooling jig may stop. Editors own their language servers, even when node runs them.
const DEV_TOOLS: &[&str] = &[
    "node",
    "next",
    "next-server",
    "turbo",
    "vite",
    "webpack",
    "esbuild",
    "tsc",
    "cargo",
    "rustc",
    "bun",
    "deno",
    "pnpm",
    "npm",
    "yarn",
];
const EDITOR_OWNED: &[&str] = &["tsserver", "typingsInstaller", "rust-analyzer"];
const SHELLS: &[&str] = &[
    "sh", "bash", "zsh", "fish", "dash", "ksh", "tcsh", "csh", "nu",
];

/// `/usr/bin/node`, `-zsh` or `next-server (v15.1.0)` → `node`, `zsh`, `next-server`.
fn base(s: &str) -> &str {
    let first = s.split_whitespace().next().unwrap_or("");
    first
        .rsplit('/')
        .next()
        .unwrap_or(first)
        .trim_start_matches('-')
}

pub fn is_dev_tool(p: &Proc) -> bool {
    let named = |s: &str| DEV_TOOLS.contains(&base(s));
    (named(&p.name) || p.argv.first().is_some_and(|a| named(a)))
        && !std::iter::once(&p.name)
            .chain(&p.argv)
            .any(|a| EDITOR_OWNED.iter().any(|e| a.contains(e)))
}

/// A shell someone may be typing into: not `sh -c <cmd>`.
fn interactive_shell(p: &Proc) -> bool {
    let name = p.argv.first().map_or(p.name.as_str(), String::as_str);
    SHELLS.contains(&base(name)) && !p.argv.iter().any(|a| a == "-c")
}

/// Every process owned by this user, with CPU usage measured over a short interval.
pub fn snapshot() -> Vec<Proc> {
    use sysinfo::{
        MINIMUM_CPU_UPDATE_INTERVAL, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System,
        UpdateKind,
    };
    let kind = ProcessRefreshKind::nothing()
        .with_cpu()
        .with_memory()
        .with_user(UpdateKind::OnlyIfNotSet)
        .with_cmd(UpdateKind::OnlyIfNotSet)
        .with_cwd(UpdateKind::Always);
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions.
    let me = Some(unsafe { libc::getuid() });
    #[cfg(not(unix))]
    let me: Option<u32> = None;
    sys.processes()
        .values()
        .filter(|p| p.thread_kind().is_none() && p.status() != ProcessStatus::Zombie)
        .filter(|p| me.is_none_or(|me| p.user_id().is_some_and(|u| **u == me)))
        .map(|p| Proc {
            pid: p.pid().as_u32(),
            start: p.start_time(),
            ppid: p.parent().map_or(0, |q| q.as_u32()),
            name: p.name().to_string_lossy().into_owned(),
            argv: p
                .cmd()
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
            cwd: p.cwd().map(Path::to_path_buf),
            cpu_secs: p.accumulated_cpu_time() as f64 / 1000.0,
            cpu_pct: p.cpu_usage(),
            rss: p.memory(),
        })
        .collect()
}

/// `seeds` and every process descended from one of them.
pub fn with_descendants(procs: &[Proc], seeds: &HashSet<u32>) -> HashSet<u32> {
    let mut out = seeds.clone();
    loop {
        let more: Vec<u32> = procs
            .iter()
            .filter(|p| out.contains(&p.ppid) && !out.contains(&p.pid))
            .map(|p| p.pid)
            .collect();
        if more.is_empty() {
            return out;
        }
        out.extend(more);
    }
}

/// The parent chain of `pid` (not `pid` itself).
pub fn ancestors(procs: &[Proc], pid: u32) -> HashSet<u32> {
    let by: HashMap<u32, u32> = procs.iter().map(|p| (p.pid, p.ppid)).collect();
    let mut out = HashSet::new();
    let mut cur = pid;
    while let Some(&pp) = by.get(&cur) {
        if pp <= 1 || !out.insert(pp) {
            break;
        }
        cur = pp;
    }
    out
}

/// Agents jig launched that are still the processes it recorded.
pub fn recorded_agents() -> Result<HashSet<u32>> {
    Ok(crate::agents::all_entries()?
        .into_iter()
        .filter(|(_, _, r)| crate::agents::runtime::ours(r.pid, r.pid_id.as_deref()))
        .filter_map(|(_, _, r)| r.pid)
        .collect())
}

/// Never stopped automatically: jig-recorded agents and everything under them, jig itself and
/// the chain that started it.
pub fn exempt_pids(procs: &[Proc]) -> Result<HashSet<u32>> {
    let me = std::process::id();
    let mut seeds = recorded_agents()?;
    seeds.insert(me);
    let mut out = with_descendants(procs, &seeds);
    out.extend(ancestors(procs, me));
    Ok(out)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
struct Sample {
    /// Cumulative CPU seconds when last seen.
    cpu: f64,
    /// Unix time the CPU time last went up (or the process was first seen).
    busy_at: u64,
    /// Start of the current run of samples at or over the CPU budget.
    over_since: Option<u64>,
}

/// Per-process CPU history across guard ticks and restarts, keyed by pid + start time.
#[derive(Debug, Default)]
pub struct History {
    path: PathBuf,
    procs: HashMap<String, Sample>,
}

fn key(pid: u32, start: u64) -> String {
    format!("{pid}:{start}")
}

impl History {
    /// `<state>/guard-procs.json`.
    pub fn default_path() -> Result<PathBuf> {
        Ok(crate::paths::state_dir()?.join("guard-procs.json"))
    }

    /// An unreadable or corrupt file starts the history afresh: every clock starts now.
    pub fn load(path: &Path) -> History {
        let procs = fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        History {
            path: path.to_path_buf(),
            procs,
        }
    }

    /// Record one sample of every live process; entries for processes not in `procs` go.
    pub fn update(&mut self, procs: &[Proc], now: u64, cpu_percent: f32) {
        let old = std::mem::take(&mut self.procs);
        for p in procs {
            let over = p.cpu_pct >= cpu_percent;
            let s = match old.get(&key(p.pid, p.start)) {
                None => Sample {
                    cpu: p.cpu_secs,
                    busy_at: now,
                    over_since: over.then_some(now),
                },
                Some(o) => Sample {
                    cpu: p.cpu_secs,
                    busy_at: if p.cpu_secs > o.cpu + 0.01 {
                        now
                    } else {
                        o.busy_at
                    },
                    over_since: if over {
                        o.over_since.or(Some(now))
                    } else {
                        None
                    },
                },
            };
            self.procs.insert(key(p.pid, p.start), s);
        }
    }

    /// How long the process has used no CPU (zero if never sampled).
    pub fn idle_for(&self, pid: u32, start: u64, now: u64) -> Duration {
        self.procs
            .get(&key(pid, start))
            .map_or(Duration::ZERO, |s| {
                Duration::from_secs(now.saturating_sub(s.busy_at))
            })
    }

    /// How long the process has been at or over the CPU budget without a break.
    pub fn over_cpu_for(&self, pid: u32, start: u64, now: u64) -> Duration {
        self.procs
            .get(&key(pid, start))
            .and_then(|s| s.over_since)
            .map_or(Duration::ZERO, |t| {
                Duration::from_secs(now.saturating_sub(t))
            })
    }

    pub fn save(&self) -> Result<()> {
        if let Some(d) = self.path.parent() {
            fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
        }
        let tmp = self.path.with_extension("json.tmp");
        fs::write(&tmp, serde_json::to_string(&self.procs)?)
            .with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &self.path).with_context(|| format!("replacing {}", self.path.display()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum KillReason {
    WorktreeDone,
    IdleOrphan,
    CpuRunaway,
    MemoryCritical,
}

#[derive(Debug, Clone, Copy)]
pub struct Budgets {
    pub cpu_percent: f32,
    pub cpu_minutes: u64,
    pub idle_hours: u64,
    /// Memory pressure is critical right now.
    pub memory_critical: bool,
}

#[derive(Debug, Clone)]
pub struct Checkout {
    pub path: PathBuf,
    /// A linked worktree, not a main checkout.
    pub linked: bool,
    /// Clean and merged (or its branch or PR is gone): safe but for its processes and activity.
    pub done: bool,
}

/// The checkouts under the scan roots, as a reclaim scan found them.
#[derive(Debug, Clone, Default)]
pub struct WorktreeState {
    pub checkouts: Vec<Checkout>,
    /// Registered worktrees whose directory is gone.
    pub gone: Vec<PathBuf>,
}

impl WorktreeState {
    /// Only repos the scan listed an item for are known.
    pub fn from_report(r: &Report) -> WorktreeState {
        let mut checkouts: Vec<Checkout> = vec![];
        let mut gone = vec![];
        for i in &r.items {
            if !checkouts.iter().any(|c| c.path == i.repo) {
                checkouts.push(Checkout {
                    path: i.repo.clone(),
                    linked: false,
                    done: false,
                });
            }
            match i.kind {
                ItemKind::StaleRegistration => gone.push(i.path.clone()),
                ItemKind::Worktree => checkouts.push(Checkout {
                    path: i.path.clone(),
                    linked: true,
                    done: i.facts.as_ref().is_some_and(done),
                }),
                ItemKind::Build => {}
            }
        }
        WorktreeState { checkouts, gone }
    }
}

/// Would the worktree be safe to remove if nothing ran in it and it had been idle?
fn done(f: &WtFacts) -> bool {
    let f = WtFacts {
        in_use: false,
        active_within_idle: false,
        ..f.clone()
    };
    classify_worktree(&f).0 == Class::Safe
}

/// The dev processes to stop and why (C1/C2): dev tooling, owned by the user, with its cwd in a
/// checkout under `roots`, not exempt, and not under a live interactive shell unless orphaned.
/// Memory-critical candidates come last, largest first.
pub fn candidates(
    procs: &[Proc],
    roots: &[PathBuf],
    history: &History,
    budgets: &Budgets,
    state: &WorktreeState,
    exempt: &HashSet<u32>,
    now: u64,
) -> Vec<(Proc, KillReason)> {
    let by_pid: HashMap<u32, &Proc> = procs.iter().map(|p| (p.pid, p)).collect();
    let under_shell = |p: &Proc| {
        ancestors(procs, p.pid)
            .iter()
            .any(|a| by_pid.get(a).is_some_and(|a| interactive_shell(a)))
    };
    let idle = Duration::from_secs(budgets.idle_hours * 3600);
    let busy = Duration::from_secs(budgets.cpu_minutes * 60);
    let mut out = vec![];
    let mut big = vec![];
    for p in procs {
        let Some(cwd) = &p.cwd else { continue };
        if !is_dev_tool(p)
            || exempt.contains(&p.pid)
            || p.pid == std::process::id()
            || !roots.iter().any(|r| cwd.starts_with(r))
        {
            continue;
        }
        let orphan = p.ppid == 1;
        if !orphan && under_shell(p) {
            continue;
        }
        let gone = state.gone.iter().any(|g| cwd.starts_with(g));
        let co = state
            .checkouts
            .iter()
            .filter(|c| cwd.starts_with(&c.path))
            .max_by_key(|c| c.path.as_os_str().len());
        if !gone && co.is_none() {
            continue;
        }
        let linked = co.is_some_and(|c| c.linked);
        let is_idle = history.idle_for(p.pid, p.start, now) >= idle;
        let reason = if gone || (co.is_some_and(|c| c.linked && c.done) && is_idle) {
            KillReason::WorktreeDone
        } else if orphan && is_idle {
            KillReason::IdleOrphan
        } else if (orphan || linked) && history.over_cpu_for(p.pid, p.start, now) >= busy {
            KillReason::CpuRunaway
        } else if orphan && budgets.memory_critical {
            big.push(p.clone());
            continue;
        } else {
            continue;
        };
        out.push((p.clone(), reason));
    }
    big.sort_by_key(|p| std::cmp::Reverse(p.rss));
    out.extend(big.into_iter().map(|p| (p, KillReason::MemoryCritical)));
    out
}

/// Is `p` still that process (same pid and start time, not a zombie)?
fn alive_as(p: &Proc) -> bool {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessStatus, ProcessesToUpdate, System};
    let pid = Pid::from_u32(p.pid);
    let mut sys = System::new();
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[pid]),
        true,
        ProcessRefreshKind::nothing(),
    );
    sys.process(pid)
        .is_some_and(|q| q.start_time() == p.start && q.status() != ProcessStatus::Zombie)
}

#[cfg(unix)]
fn signal(pid: u32, sig: i32) -> Result<()> {
    // SAFETY: kill(2) has no memory-safety preconditions.
    if unsafe { libc::kill(pid as i32, sig) } != 0 {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() != Some(libc::ESRCH) {
            return Err(e).with_context(|| format!("signalling pid {pid}"));
        }
    }
    Ok(())
}

/// Stop `p`: SIGTERM, up to 10 s to exit, then SIGKILL, checking before each signal that the
/// pid is still the same process. False when it already was gone (or its pid was reused), so
/// nothing was sent; with `dry_run`, true when it would be stopped.
#[cfg(unix)]
pub fn terminate(p: &Proc, dry_run: bool) -> Result<bool> {
    if p.pid <= 1 || p.pid == std::process::id() || !alive_as(p) {
        return Ok(false);
    }
    if dry_run {
        return Ok(true);
    }
    signal(p.pid, libc::SIGTERM)?;
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < until {
        if !alive_as(p) {
            return Ok(true);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if alive_as(p) {
        signal(p.pid, libc::SIGKILL)?;
    }
    Ok(true)
}

#[cfg(not(unix))]
pub fn terminate(_: &Proc, _: bool) -> Result<bool> {
    anyhow::bail!("stopping processes is only supported on unix")
}

/// Processes with their cwd inside `dir`.
pub fn inside<'a>(procs: &'a [Proc], dir: &Path) -> Vec<&'a Proc> {
    procs
        .iter()
        .filter(|p| p.cwd.as_deref().is_some_and(|c| c.starts_with(dir)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000_000;
    const H: u64 = 3600;

    fn p(pid: u32, ppid: u32, name: &str, cwd: &str) -> Proc {
        Proc {
            pid,
            start: 7,
            ppid,
            name: name.into(),
            argv: vec![name.into()],
            cwd: Some(cwd.into()),
            cpu_secs: 1.0,
            cpu_pct: 0.0,
            rss: 1,
        }
    }

    fn budgets() -> Budgets {
        Budgets {
            cpu_percent: 90.0,
            cpu_minutes: 15,
            idle_hours: 24,
            memory_critical: false,
        }
    }

    fn state(done: bool) -> WorktreeState {
        WorktreeState {
            checkouts: vec![
                Checkout {
                    path: "/w/r".into(),
                    linked: false,
                    done: false,
                },
                Checkout {
                    path: "/w/r/.claude/worktrees/a".into(),
                    linked: true,
                    done,
                },
            ],
            gone: vec![],
        }
    }

    /// History where every process was first seen `ago` seconds before NOW and then sat idle.
    fn seen(procs: &[Proc], ago: u64) -> History {
        let mut h = History::default();
        h.update(procs, NOW - ago, 90.0);
        h.update(procs, NOW, 90.0);
        h
    }

    fn run(procs: &[Proc], h: &History, b: &Budgets, s: &WorktreeState) -> Vec<KillReason> {
        candidates(procs, &["/w".into()], h, b, s, &HashSet::new(), NOW)
            .into_iter()
            .map(|(_, r)| r)
            .collect()
    }

    const WT: &str = "/w/r/.claude/worktrees/a";

    #[test]
    fn dev_tools_are_allowlisted() {
        assert!(is_dev_tool(&p(2, 1, "node", "/")));
        let mut n = p(2, 1, "node", "/");
        n.argv = vec!["next-server (v15.1.0)".into()];
        n.name = "next-server (v1".into();
        assert!(is_dev_tool(&n));
        n.argv = vec!["node".into(), "/x/typescript/lib/tsserver.js".into()];
        assert!(!is_dev_tool(&n), "editors own tsserver");
        assert!(!is_dev_tool(&p(2, 1, "zsh", "/")));
        assert!(!is_dev_tool(&p(2, 1, "rust-analyzer", "/")));
    }

    #[test]
    fn non_dev_tool_is_never_a_candidate() {
        let procs = [p(10, 1, "postgres", WT), p(11, 1, "zsh", WT)];
        let mut b = budgets();
        b.memory_critical = true;
        assert!(run(&procs, &seen(&procs, 48 * H), &b, &state(true)).is_empty());
    }

    #[test]
    fn outside_scan_roots_is_never_a_candidate() {
        let procs = [p(10, 1, "node", "/elsewhere/r")];
        let s = WorktreeState {
            checkouts: vec![Checkout {
                path: "/elsewhere/r".into(),
                linked: true,
                done: true,
            }],
            gone: vec!["/elsewhere/r".into()],
        };
        let mut b = budgets();
        b.memory_critical = true;
        assert!(run(&procs, &seen(&procs, 48 * H), &b, &s).is_empty());
        // Under a root but in no known checkout: unattributed.
        let procs = [p(10, 1, "node", "/w/scratch")];
        assert!(run(&procs, &seen(&procs, 48 * H), &b, &state(true)).is_empty());
    }

    #[test]
    fn recorded_agent_and_children_are_exempt() {
        // 100 is a recorded agent; 101 its shell; 102 the dev server under it.
        let procs = [
            p(100, 1, "node", WT),
            p(101, 100, "sh", WT),
            p(102, 101, "node", WT),
            p(200, 1, "node", WT),
        ];
        let exempt = with_descendants(&procs, &HashSet::from([100]));
        assert_eq!(exempt, HashSet::from([100, 101, 102]));
        let got = candidates(
            &procs,
            &["/w".into()],
            &seen(&procs, 48 * H),
            &budgets(),
            &state(true),
            &exempt,
            NOW,
        );
        let pids: Vec<u32> = got.iter().map(|(p, _)| p.pid).collect();
        assert_eq!(pids, vec![200]);
    }

    #[test]
    fn orphan_alone_is_not_enough() {
        let mut busy = p(10, 1, "node", "/w/r");
        busy.cpu_pct = 50.0; // busy, but under the CPU budget
        let procs = [busy.clone()];
        let mut h = History::default();
        for t in [NOW - 48 * H, NOW - H, NOW] {
            busy.cpu_secs += 10.0;
            h.update(std::slice::from_ref(&busy), t, 90.0);
        }
        assert!(run(&procs, &h, &budgets(), &state(false)).is_empty());
    }

    #[test]
    fn idle_orphan_after_idle_hours() {
        let procs = [p(10, 1, "node", "/w/r")];
        assert!(run(&procs, &seen(&procs, 23 * H), &budgets(), &state(false)).is_empty());
        assert_eq!(
            run(&procs, &seen(&procs, 25 * H), &budgets(), &state(false)),
            vec![KillReason::IdleOrphan]
        );
        // Not orphaned and under an interactive shell: left alone however idle.
        let procs = [p(9, 1, "-zsh", "/"), p(10, 9, "node", "/w/r")];
        assert!(run(&procs, &seen(&procs, 48 * H), &budgets(), &state(false)).is_empty());
    }

    #[test]
    fn cpu_runaway_after_cpu_minutes() {
        let mut hot = p(10, 1, "node", "/w/r");
        hot.cpu_pct = 150.0;
        let hot_since = |ago: u64| {
            let mut h = History::default();
            let mut q = hot.clone();
            for t in [NOW - ago, NOW] {
                q.cpu_secs += 600.0;
                h.update(std::slice::from_ref(&q), t, 90.0);
            }
            h
        };
        let procs = [hot.clone()];
        assert!(run(&procs, &hot_since(6 * 60), &budgets(), &state(false)).is_empty());
        let mut h = hot_since(16 * 60);
        assert_eq!(
            run(&procs, &h, &budgets(), &state(false)),
            vec![KillReason::CpuRunaway]
        );
        // A dip under the budget restarts the streak.
        let mut cool = hot.clone();
        cool.cpu_pct = 10.0;
        h.update(&[cool], NOW, 90.0);
        assert!(run(&procs, &h, &budgets(), &state(false)).is_empty());
    }

    #[test]
    fn memory_critical_takes_orphans_largest_first() {
        let mut a = p(10, 1, "node", "/w/r");
        let mut b = p(11, 1, "node", "/w/r");
        let c = p(12, 50, "node", "/w/r"); // not orphaned
        (a.rss, b.rss) = (5, 9);
        let procs = [a, b, c];
        let mut bud = budgets();
        bud.memory_critical = true;
        let got = candidates(
            &procs,
            &["/w".into()],
            &seen(&procs, 60),
            &bud,
            &state(false),
            &HashSet::new(),
            NOW,
        );
        let pids: Vec<u32> = got.iter().map(|(p, _)| p.pid).collect();
        assert_eq!(pids, vec![11, 10]);
    }

    #[test]
    fn merged_clean_idle_worktree_process_is_done() {
        // Not orphaned (its parent is a non-interactive `sh -c`).
        let mut sh = p(50, 1, "sh", WT);
        sh.argv = vec!["sh".into(), "-c".into(), "pnpm dev".into()];
        let procs = [sh, p(10, 50, "node", WT)];
        assert!(run(&procs, &seen(&procs, 60), &budgets(), &state(true)).is_empty());
        assert_eq!(
            run(&procs, &seen(&procs, 25 * H), &budgets(), &state(true)),
            vec![KillReason::WorktreeDone]
        );
        // A worktree whose directory is gone: no idle time needed.
        let s = WorktreeState {
            checkouts: vec![],
            gone: vec![WT.into()],
        };
        assert_eq!(
            run(&procs, &seen(&procs, 60), &budgets(), &s),
            vec![KillReason::WorktreeDone]
        );
    }

    #[test]
    fn dirty_worktree_process_is_not_done() {
        let facts = WtFacts {
            dirty: true,
            unpushed: Some(0),
            merged: true,
            in_use: true,
            ..WtFacts::default()
        };
        assert!(!done(&facts));
        assert!(done(&WtFacts {
            dirty: false,
            ..facts.clone()
        }));
        let mut sh = p(50, 1, "sh", WT);
        sh.argv = vec!["sh".into(), "-c".into(), "pnpm dev".into()];
        let procs = [sh, p(10, 50, "node", WT)];
        assert!(run(&procs, &seen(&procs, 48 * H), &budgets(), &state(false)).is_empty());
    }

    #[test]
    fn history_survives_reload() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("guard-procs.json");
        let procs = [p(10, 1, "node", "/w/r")];
        let mut h = History::load(&path);
        h.update(&procs, NOW - 30 * H, 90.0);
        h.save().unwrap();
        let mut h = History::load(&path);
        h.update(&procs, NOW, 90.0);
        assert_eq!(h.idle_for(10, 7, NOW), Duration::from_secs(30 * H));
        // A different start time is a different process: its clock starts now.
        assert_eq!(h.idle_for(10, 8, NOW), Duration::ZERO);
        // Dead processes are dropped.
        h.update(&[], NOW, 90.0);
        h.save().unwrap();
        assert_eq!(History::load(&path).idle_for(10, 7, NOW), Duration::ZERO);
    }
}
