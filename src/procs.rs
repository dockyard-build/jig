//! Dev processes: which checkout they belong to, how long they have been idle or busy, and
//! stopping them without ever signalling a process that merely reused their pid.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::reclaim::{ItemKind, Report, WtFacts};

#[derive(Debug, Clone, Serialize)]
pub struct Proc {
    pub pid: u32,
    /// Start time, unix seconds: with the pid, the process's identity.
    pub start: u64,
    pub ppid: u32,
    pub name: String,
    #[serde(skip)]
    pub argv: Vec<String>,
    #[serde(skip)]
    pub exe: Option<PathBuf>,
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

/// Arguments language servers and editor helpers run with.
const SERVER_ARGS: &[&str] = &[
    "--stdio",
    "language-server",
    "languageserver",
    "lsp",
    "eslint_d",
    "prettierd",
    "--node-ipc",
    "--clientProcessId",
];
const EDITORS: &[&str] = &[
    "zed", "idea", "webstorm", "pycharm", "nvim", "vim", "emacs", "code", "cursor", "windsurf",
];
const AGENT_CLIS: &[&str] = &["claude", "codex", "aider", "gemini"];

/// A GUI app or an editor: its executable is inside a `.app` bundle, or it is named like one.
fn app_or_editor(p: &Proc) -> bool {
    let in_bundle = |s: &str| s.contains(".app/");
    p.exe
        .as_deref()
        .is_some_and(|e| in_bundle(&e.to_string_lossy()))
        || p.argv.first().is_some_and(|a| in_bundle(a))
        || std::iter::once(&p.name)
            .chain(p.argv.first())
            .any(|n| EDITORS.contains(&base(n).to_lowercase().as_str()))
}

/// An agent CLI, run directly or as a script (`node …/claude`).
fn agent_cli(p: &Proc) -> bool {
    std::iter::once(&p.name)
        .chain(p.argv.iter().take(2))
        .any(|a| AGENT_CLIS.contains(&base(a).to_lowercase().as_str()))
}

/// Started by an agent CLI with no shell in between: its MCP servers and helpers, not the
/// commands it ran through a shell (a dev server it started goes through one).
pub fn agent_spawned(procs: &[Proc], p: &Proc) -> bool {
    let by: HashMap<u32, &Proc> = procs.iter().map(|q| (q.pid, q)).collect();
    let mut cur = by.get(&p.ppid);
    for _ in 0..64 {
        let Some(q) = cur else { return false };
        if agent_cli(q) {
            return true;
        }
        let name = q.argv.first().map_or(q.name.as_str(), String::as_str);
        if SHELLS.contains(&base(name)) {
            return false;
        }
        cur = by.get(&q.ppid);
    }
    false
}

/// Run by an editor (a language server, or anything under an app or editor) or an agent CLI
/// itself: never stopped, not even by an explicit `wt done`.
pub fn editor_or_agent(procs: &[Proc], p: &Proc) -> bool {
    let by: HashMap<u32, &Proc> = procs.iter().map(|q| (q.pid, q)).collect();
    p.argv
        .iter()
        .any(|a| SERVER_ARGS.iter().any(|s| a == s || a.contains(s)))
        || agent_cli(p)
        || app_or_editor(p)
        || ancestors(procs, p.pid)
            .iter()
            .any(|a| by.get(a).is_some_and(|a| app_or_editor(a)))
}

/// Never stopped automatically: [`editor_or_agent`], a parent the snapshot doesn't show
/// (unknown ancestry fails closed), or (unless orphaned) started from a live interactive shell
/// or an agent CLI jig didn't launch.
pub fn protected(procs: &[Proc], p: &Proc) -> bool {
    let by: HashMap<u32, &Proc> = procs.iter().map(|q| (q.pid, q)).collect();
    (p.ppid > 1 && !by.contains_key(&p.ppid))
        || editor_or_agent(procs, p)
        || (p.ppid != 1
            && ancestors(procs, p.pid).iter().any(|a| {
                by.get(a)
                    .is_some_and(|a| interactive_shell(a) || agent_cli(a))
            }))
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
        .with_exe(UpdateKind::OnlyIfNotSet)
        .with_cwd(UpdateKind::Always);
    let mut sys = System::new();
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    std::thread::sleep(MINIMUM_CPU_UPDATE_INTERVAL);
    sys.refresh_processes_specifics(ProcessesToUpdate::All, true, kind);
    #[cfg(unix)]
    // SAFETY: getuid has no preconditions.
    let me = unsafe { libc::getuid() };
    // Only the user's own processes; elsewhere every process sysinfo can see.
    #[cfg(unix)]
    let mine = |p: &sysinfo::Process| p.user_id().is_some_and(|u| **u == me);
    #[cfg(not(unix))]
    let mine = |_: &sysinfo::Process| true;
    sys.processes()
        .values()
        .filter(|p| p.thread_kind().is_none() && p.status() != ProcessStatus::Zombie)
        .filter(|p| mine(p))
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
            exe: p.exe().map(Path::to_path_buf),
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
    /// Unix time of this sample.
    #[serde(default)]
    seen_at: u64,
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
            let prev = old.get(&key(p.pid, p.start));
            // The average since the last tick, from cumulative CPU time; the instant reading
            // only when there is no earlier tick to measure from.
            let pct = match prev {
                Some(o) if now > o.seen_at && o.seen_at > 0 => {
                    ((p.cpu_secs - o.cpu) / (now - o.seen_at) as f64 * 100.0) as f32
                }
                _ => p.cpu_pct,
            };
            let over = pct >= cpu_percent;
            let s = match prev {
                None => Sample {
                    cpu: p.cpu_secs,
                    busy_at: now,
                    over_since: over.then_some(now),
                    seen_at: now,
                },
                Some(o) => Sample {
                    seen_at: now,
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
    /// Clean, pushed, unlocked, and its branch merged or gone (C1).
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
    pub fn from_report(r: &Report) -> WorktreeState {
        let mut checkouts: Vec<Checkout> = r
            .repo_paths
            .iter()
            .map(|p| Checkout {
                path: p.clone(),
                linked: false,
                done: false,
            })
            .collect();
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
                // A prunable registration whose directory still exists is not gone.
                ItemKind::StaleRegistration if fs::symlink_metadata(&i.path).is_err() => {
                    gone.push(i.path.clone())
                }
                ItemKind::StaleRegistration => {}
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

/// C1: clean, nothing unpushed or unsaved, not locked, and its branch merged or gone. A closed
/// PR alone is not enough.
fn done(f: &WtFacts) -> bool {
    !f.dirty
        && f.unpushed == Some(0)
        && f.ignored_local.is_empty()
        && !f.locked
        && (f.merged || f.upstream_gone)
}

/// The dev processes to stop and why (C1/C2): dev tooling, owned by the user, with its cwd in a
/// checkout under `roots`, not exempt, and not [`protected`].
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
        if protected(procs, p) {
            continue;
        }
        // Re-checked now: the scan may be stale and the directory back.
        let gone = state
            .gone
            .iter()
            .any(|g| cwd.starts_with(g) && fs::symlink_metadata(g).is_err());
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
#[cfg(unix)]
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
            exe: None,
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
                q.cpu_secs += ago as f64 * 1.5; // 150% between the ticks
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
    fn gone_path_that_exists_again_is_not_a_candidate() {
        // The scan saw the directory gone, but it is back by the time the guard acts.
        let d = tempfile::tempdir().unwrap();
        let wt = d.path().join("wt");
        fs::create_dir(&wt).unwrap();
        let mut sh = p(50, 1, "sh", wt.to_str().unwrap());
        sh.argv = vec!["sh".into(), "-c".into(), "pnpm dev".into()];
        let procs = [sh, p(10, 50, "node", wt.to_str().unwrap())];
        let s = WorktreeState {
            checkouts: vec![],
            gone: vec![wt.clone()],
        };
        let h = seen(&procs, 60);
        let got = candidates(
            &procs,
            &[d.path().into()],
            &h,
            &budgets(),
            &s,
            &HashSet::new(),
            NOW,
        );
        assert!(got.is_empty());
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
    fn editor_servers_are_never_candidates() {
        let mut b = budgets();
        b.memory_critical = true;
        // `node …/vtsls --stdio` under zed: a language server, however idle.
        let mut ls = p(10, 9, "node", WT);
        ls.argv = vec!["node".into(), "/x/vtsls/bin/vtsls".into(), "--stdio".into()];
        let procs = [p(9, 1, "zed", "/"), ls];
        assert!(protected(&procs, &procs[1]));
        assert!(run(&procs, &seen(&procs, 48 * H), &b, &state(true)).is_empty());
        // A plain node under a `.app` bundle.
        let mut app = p(9, 1, "Helper", "/");
        app.exe = Some("/Applications/Some Editor.app/Contents/MacOS/Helper".into());
        let mut sh = p(50, 9, "sh", WT);
        sh.argv = vec!["sh".into(), "-c".into(), "x".into()];
        let procs = [app, sh, p(10, 50, "node", WT)];
        assert!(editor_or_agent(&procs, &procs[2]));
        assert!(run(&procs, &seen(&procs, 48 * H), &b, &state(true)).is_empty());
        // Under an agent CLI jig didn't launch: protected unless orphaned.
        let mut agent = p(9, 1, "node", "/");
        agent.argv = vec!["node".into(), "/usr/local/bin/claude".into()];
        let procs = [agent, p(10, 9, "node", WT)];
        assert!(protected(&procs, &procs[0]) && protected(&procs, &procs[1]));
        assert!(run(&procs, &seen(&procs, 48 * H), &b, &state(true)).is_empty());
    }

    #[test]
    fn unknown_parent_is_protected() {
        let procs = [p(10, 4242, "node", "/w/r")];
        assert!(protected(&procs, &procs[0]));
        let mut b = budgets();
        b.memory_critical = true;
        assert!(run(&procs, &seen(&procs, 48 * H), &b, &state(true)).is_empty());
        // An orphan's parent is init: known.
        let procs = [p(10, 1, "node", "/w/r")];
        assert!(!protected(&procs, &procs[0]));
    }

    #[test]
    fn editor_itself_is_protected() {
        let mut bundled = p(10, 1, "node", "/w/r");
        bundled.exe = Some("/Applications/Cursor.app/Contents/Resources/node".into());
        let named = p(11, 1, "Code", "/w/r");
        for q in [&bundled, &named] {
            assert!(editor_or_agent(std::slice::from_ref(q), q), "{q:?}");
        }
        let procs = [bundled];
        assert!(run(&procs, &seen(&procs, 48 * H), &budgets(), &state(true)).is_empty());
    }

    #[test]
    fn done_needs_merged_or_gone_and_unlocked() {
        let f = WtFacts {
            unpushed: Some(0),
            merged: true,
            ..WtFacts::default()
        };
        assert!(done(&f));
        assert!(!done(&WtFacts {
            locked: true,
            ..f.clone()
        }));
        // A closed PR alone is not C1.
        assert!(!done(&WtFacts {
            merged: false,
            pr: Some(crate::reclaim::PrState::Closed),
            ..f.clone()
        }));
        assert!(done(&WtFacts {
            merged: false,
            upstream_gone: true,
            ..f
        }));
    }

    #[test]
    fn from_report_knows_repos_without_items() {
        let r = Report {
            roots: vec!["/w".into()],
            idle_days: 14,
            repos: 1,
            repo_paths: vec!["/w/r".into()],
            seconds: 0,
            in_use_checked: true,
            partial: false,
            items: vec![],
            findings: vec![],
            notes: vec![],
        };
        let procs = [p(10, 1, "node", "/w/r/src")];
        assert_eq!(
            run(
                &procs,
                &seen(&procs, 25 * H),
                &budgets(),
                &WorktreeState::from_report(&r)
            ),
            vec![KillReason::IdleOrphan]
        );
    }

    #[test]
    fn cpu_streak_uses_the_average_between_ticks() {
        // The instant reading says idle, but 20 CPU-minutes were used in 10 minutes: 200%.
        let mut q = p(10, 1, "node", "/w/r");
        let mut h = History::default();
        h.update(std::slice::from_ref(&q), NOW - 20 * 60, 90.0);
        q.cpu_secs += 1200.0;
        h.update(std::slice::from_ref(&q), NOW - 10 * 60, 90.0);
        q.cpu_secs += 1200.0;
        h.update(std::slice::from_ref(&q), NOW + 6 * 60, 90.0);
        assert_eq!(
            h.over_cpu_for(10, 7, NOW + 6 * 60),
            Duration::from_secs(16 * 60)
        );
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
