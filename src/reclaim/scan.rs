//! Discovery and fact gathering: repos, worktrees, build folders, sizes, processes, PRs.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;

use super::share::{SHARED_MIN, copy_cause, shared_fraction, store_tree};
use super::{
    Class, Item, ItemKind, Only, PrState, Report, ScanOpts, WtFacts, classify_build,
    classify_worktree,
};
use crate::clutter::{age_days, dev, newest, usable_roots};
use crate::util::{git_cmd, output_within, stdout_within};

/// Rebuildable folders. `dist` and `target` count only when git ignores them (they can be source).
const BUILD_NAMES: &[&str] = &["node_modules", ".next", ".turbo", "dist", "target"];
const MAYBE_SOURCE: &[&str] = &["dist", "target"];
/// Ignored paths that never make a worktree "unsaved" (beside the build folders).
const HARMLESS: &[&str] = &[".vercel", ".DS_Store"];
/// Never descended into when looking for repos.
const SKIP: &[&str] = &["node_modules", "Library", "Applications", ".Trash"];

/// `f` over `items` on a fixed pool of std threads, results in input order.
fn par_map<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Sync) -> Vec<R> {
    let n = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(2, 16)
        .min(items.len().max(1));
    let next = AtomicUsize::new(0);
    let mut out: Vec<(usize, R)> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|_| {
                s.spawn(|| {
                    let mut v = vec![];
                    loop {
                        let i = next.fetch_add(1, Ordering::Relaxed);
                        let Some(t) = items.get(i) else { break };
                        v.push((i, f(t)));
                    }
                    v
                })
            })
            .collect();
        hs.into_iter()
            .flat_map(|h| h.join().expect("scan worker panicked"))
            .collect()
    });
    out.sort_by_key(|(i, _)| *i);
    out.into_iter().map(|(_, r)| r).collect()
}

/// Git's stdout when it succeeds. Lock-free (`--no-optional-locks`): a scan never writes the index.
fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = git_cmd()
        .arg("--no-optional-locks")
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn git_succeeds(dir: &Path, args: &[&str]) -> bool {
    git_out(dir, args).is_some()
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|p| {
        std::env::split_paths(&p).any(|d| crate::plugins::is_executable(&d.join(bin)))
    })
}

/// Last commit time and reflog mtime of the checkout at `dir`.
fn times(dir: &Path) -> (Option<u64>, Option<SystemTime>) {
    let commit = git_out(dir, &["log", "-1", "--format=%ct"]).and_then(|s| s.trim().parse().ok());
    let reflog = git_out(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            "logs/HEAD",
        ],
    )
    .and_then(|p| fs::metadata(p.trim()).ok()?.modified().ok());
    (commit, reflog)
}

/// When the checkout at `worktree` was last worked in: its last commit or its last checkout,
/// reset or commit as the reflog saw it. Never the `.git` mtime (tools rewrite those).
pub fn activity(worktree: &Path) -> Option<SystemTime> {
    let (commit, reflog) = times(worktree);
    commit
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
        .max(reflog)
}

/// Repos (dirs holding a `.git` directory) under `roots`, canonical and deduplicated.
fn find_repos(roots: &[PathBuf], depth: usize) -> Vec<PathBuf> {
    let mut found = if on_path("fd") {
        find_repos_fd(roots, depth)
    } else {
        None
    }
    .unwrap_or_else(|| {
        let mut v = vec![];
        for r in roots {
            walk_repos(r, depth, 0, &mut v);
        }
        v
    });
    found = found
        .into_iter()
        .filter_map(|p| p.canonicalize().ok())
        .collect();
    found.sort();
    found.dedup();
    found
}

fn find_repos_fd(roots: &[PathBuf], depth: usize) -> Option<Vec<PathBuf>> {
    let mut cmd = Command::new("fd");
    cmd.args(["-HI", "-t", "d", "--prune", "--print0", "--max-depth"])
        .arg((depth + 1).to_string());
    for s in SKIP {
        cmd.args(["-E", s]);
    }
    cmd.arg("^\\.git$").args(roots);
    let out = stdout_within(&mut cmd, Duration::from_secs(600))?;
    Some(
        out.split('\0')
            .filter(|l| !l.is_empty())
            .filter_map(|l| {
                Path::new(l.trim_end_matches('/'))
                    .parent()
                    .map(Path::to_path_buf)
            })
            .collect(),
    )
}

fn walk_repos(dir: &Path, depth: usize, level: usize, out: &mut Vec<PathBuf>) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(ft) = e.file_type() else { continue };
        if !ft.is_dir() {
            continue; // files and symlinks
        }
        let name = e.file_name();
        if name == ".git" {
            out.push(dir.to_path_buf());
        } else if level < depth && !SKIP.iter().any(|s| name == *s) {
            walk_repos(&e.path(), depth, level + 1, out);
        }
    }
}

/// Every process's cwd, or None when they can't be listed.
pub(super) fn process_cwds() -> Option<Vec<PathBuf>> {
    let cwds: Vec<PathBuf> = if cfg!(target_os = "linux") {
        fs::read_dir("/proc")
            .ok()?
            .flatten()
            .filter_map(|e| fs::read_link(e.path().join("cwd")).ok())
            .collect()
    } else {
        if !on_path("lsof") {
            return None;
        }
        let (ok, out) = output_within(
            Command::new("lsof").args(["-a", "-d", "cwd", "-Fn"]),
            Duration::from_secs(60),
        )?;
        if !ok {
            return None;
        }
        out.lines()
            .filter_map(|l| l.strip_prefix('n'))
            .filter(|p| p.starts_with('/'))
            .map(PathBuf::from)
            .collect()
    };
    // A listing that misses our own cwd is broken or filtered: in-use is unknown, not "none".
    let own = std::env::current_dir().ok()?.canonicalize().ok()?;
    cwds.contains(&own).then_some(cwds)
}

#[derive(Debug, Default, Clone)]
struct WtEntry {
    path: PathBuf,
    head: Option<String>,
    branch: Option<String>,
    locked: bool,
    prunable: bool,
}

fn parse_worktrees(out: &str) -> Vec<WtEntry> {
    let mut v: Vec<WtEntry> = vec![];
    for field in out.split('\0') {
        if let Some(p) = field.strip_prefix("worktree ") {
            v.push(WtEntry {
                path: PathBuf::from(p),
                ..WtEntry::default()
            });
            continue;
        }
        let Some(last) = v.last_mut() else { continue };
        if let Some(h) = field.strip_prefix("HEAD ") {
            last.head = Some(h.to_string());
        } else if let Some(b) = field.strip_prefix("branch ") {
            last.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        } else if field == "locked" || field.starts_with("locked ") {
            last.locked = true;
        } else if field == "prunable" || field.starts_with("prunable ") {
            last.prunable = true;
        }
    }
    v
}

/// The ref linked worktrees are merged into: `origin/HEAD`, else the first of the usual names.
fn default_ref(repo: &Path) -> Option<String> {
    if let Some(s) = git_out(
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    ) {
        return Some(s.trim().to_string());
    }
    [
        "origin/main",
        "origin/master",
        "origin/prod",
        "main",
        "master",
        "prod",
    ]
    .into_iter()
    .find(|r| {
        git_succeeds(
            repo,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("{r}^{{commit}}"),
            ],
        )
    })
    .map(String::from)
}

/// The scan's timeout for one `gh pr list`.
fn gh_timeout() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("JIG_GH_TIMEOUT_MS")
        .ok()
        .and_then(|s| s.parse().ok())
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(40)
}

/// Branch → (state, head commits of its PRs). None when `gh` is missing, fails or hangs.
type Prs = HashMap<String, (PrState, Vec<String>)>;

fn pull_requests(repo: &Path) -> Option<Prs> {
    if !on_path("gh") {
        return None;
    }
    let out = stdout_within(
        Command::new("gh")
            .args([
                "pr",
                "list",
                "--state",
                "all",
                "--limit",
                "300",
                "--json",
                "headRefName,state,headRefOid,isCrossRepository",
            ])
            .current_dir(repo),
        gh_timeout(),
    )?;
    parse_prs(&out)
}

fn parse_prs(json: &str) -> Option<Prs> {
    let list: Vec<serde_json::Value> = serde_json::from_str(json).ok()?;
    let mut m: Prs = HashMap::new();
    for p in list {
        // A fork's PR names its own branch: it says nothing about a branch of ours.
        if p["isCrossRepository"].as_bool() == Some(true) {
            continue;
        }
        let (Some(head), Some(state)) = (p["headRefName"].as_str(), p["state"].as_str()) else {
            continue;
        };
        let state = match state {
            "OPEN" => PrState::Open,
            "MERGED" => PrState::Merged,
            _ => PrState::Closed,
        };
        let e = m.entry(head.to_string()).or_insert((state, vec![]));
        // An open PR wins over older closed or merged ones for the same branch; merged over closed.
        if state == PrState::Open || (state == PrState::Merged && e.0 == PrState::Closed) {
            e.0 = state;
        }
        if let Some(oid) = p["headRefOid"].as_str() {
            e.1.push(oid.to_string());
        }
    }
    Some(m)
}

struct RepoScan {
    repo: PathBuf,
    base: Option<String>,
    has_remote: bool,
    entries: Vec<WtEntry>,
    prs: Option<Prs>,
}

fn scan_repo(repo: &Path, want_prs: bool) -> RepoScan {
    let entries = git_out(repo, &["worktree", "list", "--porcelain", "-z"])
        .map(|s| parse_worktrees(&s))
        .unwrap_or_default();
    let linked = entries.len() > 1;
    RepoScan {
        repo: repo.to_path_buf(),
        base: if linked { default_ref(repo) } else { None },
        has_remote: git_out(repo, &["remote"]).is_some_and(|s| !s.trim().is_empty()),
        prs: if linked && want_prs {
            pull_requests(repo)
        } else {
            None
        },
        entries,
    }
}

/// Is an ignored path one that never holds unsaved work?
fn harmless(rel: &str) -> bool {
    let name = rel.trim_end_matches('/').rsplit('/').next().unwrap_or(rel);
    BUILD_NAMES.contains(&name) || HARMLESS.contains(&name) || name.ends_with(".tsbuildinfo")
}

/// Most bytes of ignored files compared against the main checkout per worktree; past it, the
/// rest counts as local (review).
const COMPARE_BUDGET: u64 = 64 << 20;

/// Same type and content (files byte for byte, dirs recursively, links by target), spending at
/// most `budget` bytes of file reads. Entries that are, or contain, a linked worktree in `skip`
/// are left out (the main checkout's `.claude/worktrees/` holds every agent worktree).
fn same_tree(a: &Path, b: &Path, skip: &[PathBuf], budget: &mut u64) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return false;
    };
    if ma.is_file() && mb.is_file() {
        if ma.len() != mb.len() || ma.len() > *budget {
            return false;
        }
        *budget -= ma.len();
        return fs::read(a).ok() == fs::read(b).ok();
    }
    if ma.file_type().is_symlink() && mb.file_type().is_symlink() {
        return fs::read_link(a).ok() == fs::read_link(b).ok();
    }
    if ma.is_dir() && mb.is_dir() {
        let names = |d: &Path| -> Option<Vec<_>> {
            let mut v: Vec<_> = fs::read_dir(d)
                .ok()?
                .flatten()
                .map(|e| e.file_name())
                .filter(|n| {
                    let p = d.join(n);
                    !skip.iter().any(|s| s.starts_with(&p))
                })
                .collect();
            v.sort();
            Some(v)
        };
        let (Some(na), Some(nb)) = (names(a), names(b)) else {
            return false;
        };
        return na == nb
            && na
                .iter()
                .all(|n| same_tree(&a.join(n), &b.join(n), skip, budget));
    }
    false
}

/// Dirty, and the ignored paths that would be lost (C4), from one `git status`.
fn status(wt: &Path, main: &Path, linked: &[PathBuf]) -> Option<(bool, Vec<String>)> {
    let out = git_out(wt, &["status", "--porcelain", "-z", "--ignored"])?;
    let mut dirty = false;
    let mut local = vec![];
    let mut budget = COMPARE_BUDGET;
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    while let Some(f) = fields.next() {
        let (xy, path) = f.split_at(f.len().min(3));
        if xy.starts_with("!!") {
            if !harmless(path) && !same_tree(&wt.join(path), &main.join(path), linked, &mut budget)
            {
                local.push(path.trim_end_matches('/').to_string());
            }
        } else {
            dirty = true;
            if xy.starts_with('R') || xy.starts_with('C') {
                fields.next(); // the rename's source path
            }
        }
    }
    Some((dirty, local))
}

struct WtScan {
    facts: WtFacts,
    last_commit: Option<u64>,
    activity: Option<SystemTime>,
}

fn scan_worktree(e: &WtEntry, rs: &RepoScan, linked: &[PathBuf], idle_days: u64) -> WtScan {
    let wt = &e.path;
    let (last_commit, reflog) = times(wt);
    let activity = last_commit
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
        .max(reflog);
    // Unknown status counts as dirty: never safe.
    let (dirty, ignored_local) = status(wt, &rs.repo, linked).unwrap_or((true, vec![]));
    let pr = e.branch.as_ref().and_then(|b| rs.prs.as_ref()?.get(b));
    let unpushed = if rs.has_remote {
        git_out(wt, &["rev-list", "--count", "@{u}..HEAD"])
            .or_else(|| git_out(wt, &["rev-list", "--count", "HEAD", "--not", "--remotes"]))
            .and_then(|s| s.trim().parse::<u32>().ok())
            // GitHub keeps a PR's head commit: if HEAD is one, nothing here is unpushed.
            .map(|n| match (pr, &e.head) {
                (Some((_, oids)), Some(h)) if oids.contains(h) => 0,
                _ => n,
            })
    } else {
        None
    };
    let merged = rs
        .base
        .as_ref()
        .is_some_and(|b| git_succeeds(wt, &["merge-base", "--is-ancestor", "HEAD", b]));
    let upstream_gone = e.branch.as_ref().is_some_and(|b| {
        git_out(
            &rs.repo,
            &[
                "for-each-ref",
                "--format=%(upstream:track)",
                &format!("refs/heads/{b}"),
            ],
        )
        .is_some_and(|s| s.contains("[gone]"))
    });
    WtScan {
        facts: WtFacts {
            in_use: false, // filled in once all owners are known
            active_within_idle: activity.is_none_or(|t| age_days(t) < idle_days),
            dirty,
            unpushed,
            merged,
            upstream_gone,
            pr: pr.map(|p| p.0),
            ignored_local,
            locked: e.locked,
        },
        last_commit,
        activity,
    }
}

/// Fresh classification of linked worktrees right before acting on them, as a new scan would
/// give it. Each repo is listed (and asked about PRs) once per run.
pub(crate) struct Recheck {
    idle_days: u64,
    repos: HashMap<PathBuf, RepoScan>,
}

impl Recheck {
    pub(crate) fn new(idle_days: u64) -> Recheck {
        Recheck {
            idle_days,
            repos: HashMap::new(),
        }
    }

    /// The class of the worktree at `path` (canonical) of `repo`, with `in_use` false (the
    /// caller checks processes); None when git no longer lists it.
    pub(super) fn worktree(&mut self, repo: &Path, path: &Path) -> Option<(Class, String)> {
        Some(classify_worktree(&self.facts(repo, path)?))
    }

    /// What a scan learns about that worktree.
    pub(crate) fn facts(&mut self, repo: &Path, path: &Path) -> Option<WtFacts> {
        let rs = self
            .repos
            .entry(repo.to_path_buf())
            .or_insert_with(|| scan_repo(repo, true));
        let linked: Vec<PathBuf> = rs
            .entries
            .iter()
            .skip(1)
            .filter_map(|e| e.path.canonicalize().ok())
            .collect();
        let e = rs
            .entries
            .iter()
            .skip(1)
            .find(|e| e.path.canonicalize().ok().as_deref() == Some(path))?
            .clone();
        Some(scan_worktree(&e, rs, &linked, self.idle_days).facts)
    }
}

/// Build folders under the checkout `owner`, not descending into them, `.git`, other
/// filesystems, symlinks, or nested checkouts (they are owners of their own).
pub(super) fn find_builds(owner: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, on: u64, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            // The entry's type comes with the listing (no stat, symlinks not followed): only
            // directories need their metadata.
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            let Ok(m) = e.path().symlink_metadata() else {
                continue;
            };
            if !m.is_dir() || dev(&m) != on {
                continue;
            }
            let (path, name) = (e.path(), e.file_name());
            if name == ".git" {
                continue;
            }
            if BUILD_NAMES.iter().any(|b| name == *b) {
                out.push(path);
            } else if name == ".vercel" {
                let o = path.join("output");
                if o.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                    out.push(o);
                }
            } else if path.join(".git").symlink_metadata().is_err() {
                walk(&path, on, out);
            }
        }
    }
    let mut out = vec![];
    if let Ok(m) = fs::metadata(owner) {
        walk(owner, dev(&m), &mut out);
    }
    out
}

/// Is `path` (under `owner`) build output git would never miss: untracked, and for
/// `dist`/`target` also ignored?
pub(super) fn is_output(owner: &Path, path: &Path) -> bool {
    !crate::commands::clean::is_tracked(owner, path).unwrap_or(true)
        && ignored_if_source(owner, path)
}

/// [`is_output`] for every folder of one checkout, with one `git ls-files` for all of them.
/// When git fails nothing is build output.
fn outputs(owner: &Path, found: Vec<PathBuf>) -> Vec<PathBuf> {
    let rels: Option<Vec<String>> = found
        .iter()
        .map(|p| {
            p.strip_prefix(owner)
                .ok()
                .map(|r| r.to_string_lossy().to_lowercase())
        })
        .collect();
    let Some(rels) = rels else { return vec![] };
    if rels.is_empty() {
        return vec![];
    }
    let specs: Vec<String> = rels.iter().map(|r| format!(":(icase){r}/")).collect();
    let mut args = vec!["ls-files", "-z", "--"];
    args.extend(specs.iter().map(String::as_str));
    let Some(out) = git_out(owner, &args) else {
        return vec![];
    };
    let tracked: Vec<String> = out
        .split('\0')
        .filter(|l| !l.is_empty())
        .map(str::to_lowercase)
        .collect();
    found
        .into_iter()
        .zip(rels)
        .filter(|(_, r)| {
            let dir = format!("{r}/");
            !tracked.iter().any(|t| t.starts_with(&dir))
        })
        .map(|(p, _)| p)
        .filter(|p| ignored_if_source(owner, p))
        .collect()
}

/// For `dist`/`target`, which can be source: is git ignoring it? Anything else: true.
fn ignored_if_source(owner: &Path, path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default();
    if !MAYBE_SOURCE.iter().any(|b| name == *b) {
        return true;
    }
    let Ok(rel) = path.strip_prefix(owner) else {
        return false;
    };
    git_succeeds(owner, &["check-ignore", "-q", "--", &rel.to_string_lossy()])
}

/// Time left before `deadline` (None: no deadline), or None once it has passed.
fn left(deadline: Option<Instant>) -> Option<Duration> {
    match deadline {
        None => Some(Duration::from_secs(600)),
        Some(d) => d
            .checked_duration_since(Instant::now())
            .filter(|l| !l.is_zero())
            .map(|l| l.min(Duration::from_secs(600))),
    }
}

/// [`du`], reusing the size this process measured last time while the folder's own mtime is
/// unchanged. ponytail: the folder's mtime only moves when its direct entries change, so a
/// deep change can keep a stale size until a direct entry changes; sizes are estimates and
/// `apply` reports the real freed bytes.
fn cached_du(path: &Path, deadline: Option<Instant>, partial: &AtomicBool) -> u64 {
    use std::sync::{LazyLock, Mutex};
    static SIZES: LazyLock<Mutex<HashMap<PathBuf, (SystemTime, u64)>>> =
        LazyLock::new(Default::default);
    let mtime = fs::symlink_metadata(path).and_then(|m| m.modified()).ok();
    let hit = mtime.and_then(|t| {
        let m = SIZES.lock().ok()?;
        m.get(path).filter(|(at, _)| *at == t).map(|(_, n)| *n)
    });
    if let Some(n) = hit {
        return n;
    }
    let n = du(path, deadline, partial);
    if let (Some(t), true) = (mtime, n > 0)
        && let Ok(mut m) = SIZES.lock()
    {
        m.insert(path.to_path_buf(), (t, n));
    }
    n
}

/// `du -sk` bytes; 0 (and `partial` set) when the deadline passes first.
fn du(path: &Path, deadline: Option<Instant>, partial: &AtomicBool) -> u64 {
    let Some(limit) = left(deadline) else {
        partial.store(true, Ordering::Relaxed);
        return 0;
    };
    match stdout_within(Command::new("du").arg("-sk").arg(path), limit) {
        Some(s) => s
            .split_whitespace()
            .next()
            .and_then(|k| k.parse::<u64>().ok())
            .map_or(0, |k| k * 1024),
        None => {
            if deadline.is_some() {
                partial.store(true, Ordering::Relaxed);
            }
            0
        }
    }
}

/// The deepest of `owners` (sorted longest first) holding `p`.
pub(super) fn owner_of<'a>(p: &Path, owners: &'a [PathBuf]) -> Option<&'a PathBuf> {
    owners.iter().find(|o| p.starts_with(o))
}

/// Scan `roots` for repos, their linked worktrees and build output, and classify all of it.
/// Read-only: git runs without optional locks and nothing is written.
pub fn scan(roots: &[PathBuf], idle_days: u64, opts: &ScanOpts) -> Result<Report> {
    let t0 = Instant::now();
    let deadline = opts.budget.map(|b| t0 + b);
    let partial = AtomicBool::new(false);
    let roots = usable_roots(roots);
    let repos = find_repos(&roots, opts.depth);
    let mut notes = vec![];
    let cwds = process_cwds();
    let in_use_checked = cwds.is_some();
    if !in_use_checked {
        notes.push(
            "could not list process working directories (lsof failed or missing): nothing is \
             marked safe"
                .into(),
        );
    }
    let cwds = cwds.unwrap_or_default();
    let want_wts = opts.only != Some(Only::Builds);
    let repo_scans = par_map(&repos, |r| scan_repo(r, want_wts && opts.prs));

    // Linked worktrees, each once (canonical path), and stale registrations.
    let mut linked: Vec<(usize, WtEntry)> = vec![];
    let mut stale: Vec<Item> = vec![];
    let mut seen = HashSet::new();
    for (ri, rs) in repo_scans.iter().enumerate() {
        for e in rs.entries.iter().skip(1) {
            match e.path.canonicalize() {
                Ok(p) if !e.prunable && p.is_dir() => {
                    if seen.insert(p.clone()) {
                        linked.push((
                            ri,
                            WtEntry {
                                path: p,
                                head: e.head.clone(),
                                branch: e.branch.clone(),
                                locked: e.locked,
                                prunable: false,
                            },
                        ));
                    }
                }
                _ => {
                    // Prunable but still on disk: not gone, and pruning would orphan it.
                    let present = fs::symlink_metadata(&e.path).is_ok();
                    stale.push(Item {
                        kind: ItemKind::StaleRegistration,
                        path: e.path.clone(),
                        repo: rs.repo.clone(),
                        owner: None,
                        branch: e.branch.clone(),
                        size: 0,
                        reclaimable: 0,
                        shared: false,
                        age_days: 0,
                        class: if e.locked || present {
                            Class::Keep
                        } else {
                            Class::Safe
                        },
                        reason: if present {
                            "registration is prunable but the directory still exists; check it by \
                         hand"
                                .into()
                        } else if e.locked {
                            "directory is gone, but the registration is locked".into()
                        } else {
                            "directory is gone; `git worktree prune` forgets it".into()
                        },
                        last_commit: None,
                        build_bytes: None,
                        facts: None,
                    })
                }
            }
        }
    }
    let linked_paths: Vec<PathBuf> = linked.iter().map(|(_, e)| e.path.clone()).collect();
    let wt_scans = if want_wts {
        par_map(&linked, |(ri, e)| {
            Some(scan_worktree(e, &repo_scans[*ri], &linked_paths, idle_days))
        })
    } else {
        linked.iter().map(|_| None).collect()
    };

    // Owners: main checkouts and linked worktrees, deepest first for attribution.
    let mut owners: Vec<PathBuf> = repos
        .iter()
        .cloned()
        .chain(linked.iter().map(|(_, e)| e.path.clone()))
        .collect();
    owners.sort_by_key(|o| std::cmp::Reverse(o.as_os_str().len()));
    let in_use = |o: &Path| {
        cwds.iter()
            .any(|c| owner_of(c, &owners).is_some_and(|x| x == o))
    };
    let repo_of: HashMap<PathBuf, PathBuf> = repos
        .iter()
        .map(|r| (r.clone(), r.clone()))
        .chain(
            linked
                .iter()
                .map(|(ri, e)| (e.path.clone(), repo_scans[*ri].repo.clone())),
        )
        .collect();
    let activity_of: HashMap<PathBuf, Option<SystemTime>> = {
        let main_act = par_map(&repos, |r| activity(r));
        repos
            .iter()
            .cloned()
            .zip(main_act)
            .chain(linked.iter().zip(&wt_scans).map(|((_, e), s)| {
                (
                    e.path.clone(),
                    s.as_ref().map_or_else(|| activity(&e.path), |s| s.activity),
                )
            }))
            .collect()
    };

    let builds: Vec<(PathBuf, PathBuf)> = par_map(&owners, |o| {
        outputs(o, find_builds(o))
            .into_iter()
            .map(|b| (o.clone(), b))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    let size = |p: &Path| {
        if opts.cache_sizes {
            cached_du(p, deadline, &partial)
        } else {
            du(p, deadline, &partial)
        }
    };
    let build_sizes = par_map(&builds, |(_, b)| size(b));
    let wt_sizes = if want_wts {
        par_map(&linked, |(_, e)| size(&e.path))
    } else {
        vec![0; linked.len()]
    };

    // node_modules sharing: presumed for pnpm/bun trees, then checked against a twin checkout.
    let mut shared: Vec<bool> = builds
        .iter()
        .map(|(o, b)| b.file_name().is_some_and(|n| n == "node_modules") && store_tree(o, b))
        .collect();
    let mut findings = vec![];
    let mut groups: HashMap<(PathBuf, PathBuf), Vec<usize>> = HashMap::new();
    for (i, (o, b)) in builds.iter().enumerate() {
        if shared[i]
            && let Ok(rel) = b.strip_prefix(o)
        {
            groups
                .entry((repo_of[o].clone(), rel.to_path_buf()))
                .or_default()
                .push(i);
        }
    }
    let pairs: Vec<(usize, usize)> = groups
        .into_iter()
        .filter(|(_, v)| v.len() > 1)
        .flat_map(|((repo, _), v)| {
            let r = v
                .iter()
                .copied()
                .find(|&i| builds[i].0 == repo)
                .unwrap_or(v[0]);
            v.into_iter().filter(move |&i| i != r).map(move |i| (r, i))
        })
        .collect();
    for ((r, i), frac) in pairs.iter().zip(par_map(&pairs, |&(r, i)| {
        if left(deadline).is_none() {
            partial.store(true, Ordering::Relaxed);
            return None; // unverified: stays presumed shared
        }
        shared_fraction(&builds[r].1, &builds[i].1)
    })) {
        if let Some(f) = frac
            && f < SHARED_MIN
        {
            shared[*i] = false;
            findings.push(format!(
                "{}: only {:.0}% of sampled files share disk blocks with {}, so it is a real copy. Likely cause: {}",
                builds[*i].1.display(),
                f * 100.0,
                builds[*r].1.display(),
                copy_cause(&builds[*i].0)
            ));
        }
    }

    let mut items = stale;
    if !want_wts {
        items.clear();
    }
    for (i, ((owner, path), size)) in builds.iter().zip(&build_sizes).enumerate() {
        let act = activity_of.get(owner).copied().flatten();
        let newest = newest(path).max(act);
        let age = newest.map_or(0, age_days);
        let busy = in_use(owner);
        let class = classify_build(busy, age < idle_days);
        let mut reason = match class {
            _ if busy => "a running process has its cwd in its checkout".to_string(),
            Class::Keep => format!("its checkout was active {age}d ago"),
            _ => format!("untouched for {age}d"),
        };
        if shared[i] {
            reason.push_str("; shares blocks with the package store, frees almost nothing");
        }
        items.push(Item {
            kind: ItemKind::Build,
            path: path.clone(),
            repo: repo_of[owner].clone(),
            owner: Some(owner.clone()),
            branch: None,
            size: *size,
            reclaimable: if shared[i] { 0 } else { *size },
            shared: shared[i],
            age_days: age,
            class,
            reason,
            last_commit: None,
            build_bytes: None,
            facts: None,
        });
    }
    for (((ri, e), s), size) in linked.iter().zip(wt_scans).zip(wt_sizes) {
        let Some(mut s) = s else { continue };
        s.facts.in_use = in_use(&e.path);
        let (class, reason) = classify_worktree(&s.facts);
        let inside = |shared_only: bool| -> u64 {
            builds
                .iter()
                .zip(&build_sizes)
                .enumerate()
                .filter(|(i, ((o, _), _))| *o == e.path && (!shared_only || shared[*i]))
                .map(|(_, (_, s))| *s)
                .sum()
        };
        let shared_bytes = inside(true);
        items.push(Item {
            kind: ItemKind::Worktree,
            path: e.path.clone(),
            repo: repo_scans[*ri].repo.clone(),
            owner: None,
            branch: e.branch.clone(),
            size,
            reclaimable: size.saturating_sub(shared_bytes),
            shared: shared_bytes > 0,
            age_days: s.activity.map_or(0, age_days),
            class,
            reason,
            last_commit: s.last_commit,
            build_bytes: Some(inside(false)),
            facts: Some(s.facts),
        });
    }
    if !in_use_checked {
        // A process could be using any of it: nothing is safe until that can be checked.
        for i in items
            .iter_mut()
            .filter(|i| i.class == Class::Safe && i.kind != ItemKind::StaleRegistration)
        {
            i.class = Class::Review;
            i.reason = format!("in-use check unavailable ({})", i.reason);
        }
    }
    items.retain(|i| match opts.only {
        Some(Only::Worktrees) => i.kind != ItemKind::Build,
        Some(Only::Builds) => i.kind == ItemKind::Build,
        None => true,
    });
    items.sort_by(|a, b| {
        b.reclaimable
            .cmp(&a.reclaimable)
            .then(b.size.cmp(&a.size))
            .then(a.path.cmp(&b.path))
    });
    Ok(Report {
        roots,
        idle_days,
        repos: repos.len(),
        repo_paths: repos.clone(),
        seconds: t0.elapsed().as_secs(),
        in_use_checked,
        partial: partial.into_inner(),
        items,
        findings,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fd_and_the_std_walk_find_the_same_repos() {
        if !on_path("fd") {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().canonicalize().unwrap();
        for r in [
            "a",
            "b c/d",
            "e/.hidden/f",
            "g/node_modules/h",
            "deep/1/2/3/4/5/6/7",
        ] {
            fs::create_dir_all(t.join(r).join(".git")).unwrap();
        }
        let mut walk = vec![];
        walk_repos(&t, 4, 0, &mut walk);
        walk.sort();
        let mut fd: Vec<PathBuf> = find_repos_fd(std::slice::from_ref(&t), 4).unwrap();
        fd.sort();
        assert_eq!(fd, walk);
        assert_eq!(
            walk,
            vec![t.join("a"), t.join("b c/d"), t.join("e/.hidden/f")]
        );
    }

    #[test]
    fn same_tree_stops_at_its_byte_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        for d in [&a, &b] {
            fs::create_dir_all(d.join("sub")).unwrap();
            fs::write(d.join("sub/f"), "same bytes").unwrap();
        }
        assert!(same_tree(&a, &b, &[], &mut 1024));
        assert!(
            !same_tree(&a, &b, &[], &mut 4),
            "over the budget counts as different"
        );
        fs::write(b.join("sub/f"), "other byte").unwrap();
        assert!(!same_tree(&a, &b, &[], &mut 1024));
    }

    #[test]
    fn fork_prs_are_ignored() {
        let prs = parse_prs(
            r#"[{"headRefName":"main","state":"MERGED","headRefOid":"a","isCrossRepository":true},
                {"headRefName":"feat","state":"CLOSED","headRefOid":"b","isCrossRepository":false},
                {"headRefName":"feat","state":"OPEN","headRefOid":"c"}]"#,
        )
        .unwrap();
        assert!(
            !prs.contains_key("main"),
            "a fork's branch named main says nothing about ours"
        );
        assert_eq!(prs["feat"].0, PrState::Open);
        assert_eq!(prs["feat"].1, vec!["b".to_string(), "c".to_string()]);
    }
}
