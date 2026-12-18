//! Reclaim: find agent worktrees and rebuildable build output under the scan roots, size them
//! honestly and classify each as keep / review / safe. Scanning never changes anything on disk.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Serialize;

use crate::clutter::{age_days, dev, newest, usable_roots};
use crate::util::{git_cmd, stdout_within};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    Keep,
    Review,
    Safe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PrState {
    Open,
    Merged,
    Closed,
}

/// What the scan learned about one linked worktree: the classifier's only input.
#[derive(Debug, Clone, Default, Serialize)]
pub struct WtFacts {
    /// A process has its cwd inside it.
    pub in_use: bool,
    /// Last commit or checkout within the idle window.
    pub active_within_idle: bool,
    pub dirty: bool,
    /// Commits not on the remote; None when that can't be told (no remote, git failed).
    pub unpushed: Option<u32>,
    /// HEAD is an ancestor of the default branch.
    pub merged: bool,
    pub upstream_gone: bool,
    pub pr: Option<PrState>,
    /// Git-ignored paths that are neither build output nor identical copies of the main checkout's.
    pub ignored_local: Vec<String>,
}

pub fn classify_worktree(f: &WtFacts) -> (Class, String) {
    if f.in_use {
        return (Class::Keep, "a running process has its cwd here".into());
    }
    if f.active_within_idle {
        return (Class::Keep, "active within the idle window".into());
    }
    let mut why = vec![];
    if f.dirty {
        why.push("uncommitted changes".to_string());
    }
    match f.unpushed {
        None => why.push("push state unknown".into()),
        Some(0) => {}
        Some(n) => why.push(format!("{n} unpushed commit(s)")),
    }
    if !f.ignored_local.is_empty() {
        let first: Vec<&str> = f.ignored_local.iter().take(3).map(String::as_str).collect();
        let more = f.ignored_local.len().saturating_sub(3);
        why.push(format!(
            "ignored local files: {}{}",
            first.join(", "),
            if more > 0 {
                format!(" and {more} more")
            } else {
                String::new()
            }
        ));
    }
    if !why.is_empty() {
        return (Class::Review, why.join("; "));
    }
    if f.merged {
        return (Class::Safe, "clean, branch merged".into());
    }
    if f.upstream_gone {
        return (Class::Safe, "clean, remote branch gone".into());
    }
    match f.pr {
        Some(PrState::Merged) => (Class::Safe, "clean, PR merged".into()),
        Some(PrState::Closed) => (Class::Safe, "clean, PR closed".into()),
        _ => (Class::Review, "clean and pushed, but not merged".into()),
    }
}

pub fn classify_build(owner_in_use: bool, owner_active: bool) -> Class {
    if owner_in_use || owner_active {
        Class::Keep
    } else {
        Class::Safe
    }
}

// ---- scan ----

/// Rebuildable folders. `dist` and `target` count only when git ignores them (they can be source).
const BUILD_NAMES: &[&str] = &["node_modules", ".next", ".turbo", "dist", "target"];
const MAYBE_SOURCE: &[&str] = &["dist", "target"];
/// Ignored paths that never make a worktree "unsaved" (beside the build folders).
const HARMLESS: &[&str] = &[".vercel", ".DS_Store"];
/// Never descended into when looking for repos.
const SKIP: &[&str] = &["node_modules", "Library", "Applications", ".Trash"];
/// Fewest sampled files sharing blocks for a node_modules to still count as shared.
const SHARED_MIN: f64 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    Worktree,
    Build,
    StaleRegistration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Only {
    Worktrees,
    Builds,
}

#[derive(Debug, Clone)]
pub struct ScanOpts {
    /// How deep under each root to look for repos.
    pub depth: usize,
    pub only: Option<Only>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub kind: ItemKind,
    pub path: PathBuf,
    /// The main checkout of the repo it belongs to.
    pub repo: PathBuf,
    /// The checkout (main or linked worktree) a build folder belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner: Option<PathBuf>,
    pub branch: Option<String>,
    /// `du` bytes: counts APFS clones and hard links in full.
    pub size: u64,
    /// What removing it would really free (shared node_modules excluded).
    pub reclaimable: u64,
    /// Holds node_modules whose blocks are shared with the package store.
    pub shared: bool,
    pub age_days: u64,
    pub class: Class,
    pub reason: String,
    /// Unix time of the last commit (worktrees).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_commit: Option<u64>,
    /// Bytes of build output inside a worktree.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_bytes: Option<u64>,
    #[serde(flatten)]
    pub facts: Option<WtFacts>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub roots: Vec<PathBuf>,
    pub idle_days: u64,
    pub repos: usize,
    pub seconds: u64,
    /// Sorted by `reclaimable`, largest first.
    pub items: Vec<Item>,
    /// Why some node_modules are real copies instead of shared clones.
    pub findings: Vec<String>,
    /// Checks that could not run.
    pub notes: Vec<String>,
}

/// Per class: (class, items, reclaimable bytes). A build folder inside a worktree of the same
/// class is already counted in that worktree's bytes.
pub fn totals(r: &Report) -> Vec<(Class, usize, u64)> {
    let wt_class: HashMap<&Path, Class> = r
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::Worktree)
        .map(|i| (i.path.as_path(), i.class))
        .collect();
    [Class::Safe, Class::Review, Class::Keep]
        .into_iter()
        .map(|c| {
            let of: Vec<&Item> = r
                .items
                .iter()
                .filter(|i| i.class == c)
                .filter(|i| {
                    i.owner
                        .as_deref()
                        .and_then(|o| wt_class.get(o))
                        .is_none_or(|oc| *oc != c)
                })
                .collect();
            (c, of.len(), of.iter().map(|i| i.reclaimable).sum())
        })
        .collect()
}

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
fn process_cwds() -> Option<Vec<PathBuf>> {
    if cfg!(target_os = "linux") {
        let rd = fs::read_dir("/proc").ok()?;
        return Some(
            rd.flatten()
                .filter_map(|e| fs::read_link(e.path().join("cwd")).ok())
                .collect(),
        );
    }
    if !on_path("lsof") {
        return None;
    }
    let out = stdout_within(
        Command::new("lsof").args(["-a", "-d", "cwd", "-Fn"]),
        Duration::from_secs(60),
    )?;
    Some(
        out.lines()
            .filter_map(|l| l.strip_prefix('n'))
            .filter(|p| p.starts_with('/'))
            .map(PathBuf::from)
            .collect(),
    )
}

#[derive(Debug, Default)]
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
                "headRefName,state,headRefOid",
            ])
            .current_dir(repo),
        gh_timeout(),
    )?;
    let list: Vec<serde_json::Value> = serde_json::from_str(&out).ok()?;
    let mut m: Prs = HashMap::new();
    for p in list {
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

/// Same type and content (files byte for byte, dirs recursively, links by target).
fn same_tree(a: &Path, b: &Path) -> bool {
    let (Ok(ma), Ok(mb)) = (fs::symlink_metadata(a), fs::symlink_metadata(b)) else {
        return false;
    };
    if ma.is_file() && mb.is_file() {
        return ma.len() == mb.len() && fs::read(a).ok() == fs::read(b).ok();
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
                .collect();
            v.sort();
            Some(v)
        };
        let (Some(na), Some(nb)) = (names(a), names(b)) else {
            return false;
        };
        return na == nb && na.iter().all(|n| same_tree(&a.join(n), &b.join(n)));
    }
    false
}

/// Dirty, and the ignored paths that would be lost (C4), from one `git status`.
fn status(wt: &Path, main: &Path) -> Option<(bool, Vec<String>)> {
    let out = git_out(wt, &["status", "--porcelain", "-z", "--ignored"])?;
    let mut dirty = false;
    let mut local = vec![];
    let mut fields = out.split('\0').filter(|f| !f.is_empty());
    while let Some(f) = fields.next() {
        let (xy, path) = f.split_at(f.len().min(3));
        if xy.starts_with("!!") {
            if !harmless(path) && !same_tree(&wt.join(path), &main.join(path)) {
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

fn scan_worktree(e: &WtEntry, rs: &RepoScan, idle_days: u64) -> WtScan {
    let wt = &e.path;
    let (last_commit, reflog) = times(wt);
    let activity = last_commit
        .map(|s| UNIX_EPOCH + Duration::from_secs(s))
        .max(reflog);
    // Unknown status counts as dirty: never safe.
    let (dirty, ignored_local) = status(wt, &rs.repo).unwrap_or((true, vec![]));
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
        },
        last_commit,
        activity,
    }
}

/// Build folders under the checkout `owner`, not descending into them, `.git`, other
/// filesystems, symlinks, or nested checkouts (they are owners of their own).
fn find_builds(owner: &Path) -> Vec<PathBuf> {
    fn walk(dir: &Path, on: u64, out: &mut Vec<PathBuf>) {
        let Ok(rd) = fs::read_dir(dir) else { return };
        for e in rd.flatten() {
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
fn is_output(owner: &Path, path: &Path) -> bool {
    if crate::commands::clean::is_tracked(owner, path).unwrap_or(true) {
        return false;
    }
    let name = path.file_name().unwrap_or_default();
    if !MAYBE_SOURCE.iter().any(|b| name == *b) {
        return true;
    }
    let Ok(rel) = path.strip_prefix(owner) else {
        return false;
    };
    git_succeeds(owner, &["check-ignore", "-q", "--", &rel.to_string_lossy()])
}

fn du(path: &Path) -> u64 {
    stdout_within(
        Command::new("du").arg("-sk").arg(path),
        Duration::from_secs(600),
    )
    .and_then(|s| s.split_whitespace().next()?.parse::<u64>().ok())
    .map_or(0, |k| k * 1024)
}

/// pnpm or bun installed this node_modules (their installs clone or hard-link from a store).
fn store_tree(owner: &Path, nm: &Path) -> bool {
    nm.join(".pnpm").is_dir()
        || ["pnpm-lock.yaml", "bun.lock", "bun.lockb"]
            .iter()
            .any(|f| owner.join(f).is_file())
}

/// Physical disk offset of a file's first block (macOS), to spot APFS clones.
#[cfg(target_os = "macos")]
fn phys(p: &Path) -> Option<i64> {
    use std::os::fd::AsRawFd;
    let f = fs::File::open(p).ok()?;
    let mut l = libc::log2phys {
        l2p_flags: 0,
        l2p_contigbytes: 1,
        l2p_devoffset: 0,
    };
    // SAFETY: F_LOG2PHYS_EXT reads and writes one log2phys struct we own.
    let r = unsafe { libc::fcntl(f.as_raw_fd(), libc::F_LOG2PHYS_EXT, &mut l) };
    (r != -1).then_some(l.l2p_devoffset)
}

#[cfg(not(target_os = "macos"))]
fn phys(_: &Path) -> Option<i64> {
    None
}

/// Share of up to 200 regular files (4 KiB or more) under `other` whose twin under `reference`
/// is the same inode (hard link) or starts at the same disk block (clone). None: nothing to compare.
fn shared_fraction(reference: &Path, other: &Path) -> Option<f64> {
    let (mut n, mut shared) = (0u32, 0u32);
    let mut stack = vec![other.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Ok(m) = p.symlink_metadata() else {
                continue;
            };
            if m.is_dir() {
                stack.push(p);
                continue;
            }
            if !m.is_file() || m.len() < 4096 {
                continue;
            }
            let Ok(rel) = p.strip_prefix(other) else {
                continue;
            };
            let twin = reference.join(rel);
            let Ok(t) = twin.symlink_metadata() else {
                continue;
            };
            if !t.is_file() {
                continue;
            }
            n += 1;
            let same_inode = dev(&m) == dev(&t) && ino(&m) == ino(&t);
            let same_block =
                dev(&m) == dev(&t) && phys(&p).zip(phys(&twin)).is_some_and(|(a, b)| a == b);
            if same_inode || same_block {
                shared += 1;
            }
            if n >= 200 {
                return Some(f64::from(shared) / f64::from(n));
            }
        }
    }
    (n > 0).then(|| f64::from(shared) / f64::from(n))
}

#[cfg(unix)]
fn ino(m: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::ino(m)
}
#[cfg(not(unix))]
fn ino(_: &fs::Metadata) -> u64 {
    0
}

/// Why `owner`'s node_modules holds real copies, from pnpm's own records.
fn copy_cause(owner: &Path) -> String {
    let read = |p: PathBuf| fs::read_to_string(p).unwrap_or_default();
    let modules = read(owner.join("node_modules/.modules.yaml"));
    let npmrc = read(owner.join(".npmrc"));
    let yaml = |key: &str| {
        modules.lines().find_map(|l| {
            l.trim()
                .strip_prefix(key)
                .and_then(|v| v.strip_prefix(':'))
                .map(|v| v.trim().trim_matches(|c| c == '"' || c == '\'').to_string())
        })
    };
    let rc = |key: &str| {
        npmrc.lines().find_map(|l| {
            let (k, v) = l.split_once('=')?;
            (k.trim() == key).then(|| v.trim().to_string())
        })
    };
    let mut causes = vec![];
    if let Some(store) = yaml("storeDir")
        && let (Ok(s), Ok(o)) = (fs::metadata(&store), fs::metadata(owner))
        && dev(&s) != dev(&o)
    {
        causes.push(format!("the pnpm store {store} is on another volume"));
    }
    if yaml("packageImportMethod")
        .or_else(|| rc("package-import-method"))
        .as_deref()
        == Some("copy")
    {
        causes.push("package-import-method is `copy`".into());
    }
    if yaml("nodeLinker").or_else(|| rc("node-linker")).as_deref() == Some("hoisted") {
        causes.push("node-linker is `hoisted`".into());
    }
    if causes.is_empty() {
        if owner.join("bun.lock").is_file() || owner.join("bun.lockb").is_file() {
            causes.push("bun installed it with a copying backend".into());
        } else {
            causes.push("unknown (installed before the store existed, or by another tool)".into());
        }
    }
    causes.join("; ")
}

/// The deepest of `owners` (sorted longest first) holding `p`.
fn owner_of<'a>(p: &Path, owners: &'a [PathBuf]) -> Option<&'a PathBuf> {
    owners.iter().find(|o| p.starts_with(o))
}

/// Scan `roots` for repos, their linked worktrees and build output, and classify all of it.
/// Read-only: git runs without optional locks and nothing is written.
pub fn scan(roots: &[PathBuf], idle_days: u64, opts: &ScanOpts) -> Result<Report> {
    let t0 = Instant::now();
    let roots = usable_roots(roots);
    let repos = find_repos(&roots, opts.depth);
    let mut notes = vec![];
    let cwds = process_cwds().unwrap_or_else(|| {
        notes.push(
            "could not list process working directories (lsof missing?): in-use not checked".into(),
        );
        vec![]
    });
    let want_wts = opts.only != Some(Only::Builds);
    let repo_scans = par_map(&repos, |r| scan_repo(r, want_wts));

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
                _ => stale.push(Item {
                    kind: ItemKind::StaleRegistration,
                    path: e.path.clone(),
                    repo: rs.repo.clone(),
                    owner: None,
                    branch: e.branch.clone(),
                    size: 0,
                    reclaimable: 0,
                    shared: false,
                    age_days: 0,
                    class: if e.locked { Class::Keep } else { Class::Safe },
                    reason: if e.locked {
                        "directory is gone, but the registration is locked".into()
                    } else {
                        "directory is gone; `git worktree prune` forgets it".into()
                    },
                    last_commit: None,
                    build_bytes: None,
                    facts: None,
                }),
            }
        }
    }
    let wt_scans = if want_wts {
        par_map(&linked, |(ri, e)| {
            Some(scan_worktree(e, &repo_scans[*ri], idle_days))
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
        find_builds(o)
            .into_iter()
            .filter(|b| is_output(o, b))
            .map(|b| (o.clone(), b))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .flatten()
    .collect();
    let build_sizes = par_map(&builds, |(_, b)| du(b));
    let wt_sizes = if want_wts {
        par_map(&linked, |(_, e)| du(&e.path))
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
        let (mut class, mut reason) = classify_worktree(&s.facts);
        if e.locked && class == Class::Safe {
            (class, reason) = (Class::Review, "locked with `git worktree lock`".into());
        }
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
        seconds: t0.elapsed().as_secs(),
        items,
        findings,
        notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The check the user asked for: whatever else is true, a worktree with uncommitted work,
    /// unpushed (or unknown-pushed) commits or unsaved ignored files is never `safe`.
    #[test]
    fn dirty_or_unpushed_is_never_safe() {
        let b = [false, true];
        let mut seen = 0;
        for in_use in b {
            for active_within_idle in b {
                for dirty in b {
                    for merged in b {
                        for upstream_gone in b {
                            for unpushed in [Some(0), Some(3), None] {
                                for pr in [
                                    None,
                                    Some(PrState::Open),
                                    Some(PrState::Merged),
                                    Some(PrState::Closed),
                                ] {
                                    for ignored_local in [vec![], vec![".env.local".to_string()]] {
                                        let f = WtFacts {
                                            in_use,
                                            active_within_idle,
                                            dirty,
                                            unpushed,
                                            merged,
                                            upstream_gone,
                                            pr,
                                            ignored_local,
                                        };
                                        let (class, reason) = classify_worktree(&f);
                                        assert!(!reason.is_empty(), "{f:?}");
                                        if f.dirty
                                            || f.unpushed != Some(0)
                                            || !f.ignored_local.is_empty()
                                        {
                                            assert_ne!(class, Class::Safe, "{f:?}");
                                        }
                                        if f.in_use {
                                            assert_eq!(class, Class::Keep, "{f:?}");
                                        }
                                        seen += 1;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(seen, 2 * 2 * 2 * 2 * 2 * 3 * 4 * 2);
    }

    #[test]
    fn clean_merged_idle_is_safe() {
        let f = WtFacts {
            unpushed: Some(0),
            merged: true,
            ..WtFacts::default()
        };
        let (class, reason) = classify_worktree(&f);
        assert_eq!(class, Class::Safe);
        assert!(reason.contains("merged"), "{reason}");
    }

    #[test]
    fn build_output_is_safe_only_when_its_owner_is_idle() {
        assert_eq!(classify_build(false, false), Class::Safe);
        assert_eq!(classify_build(true, false), Class::Keep);
        assert_eq!(classify_build(false, true), Class::Keep);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sharing_detects_clone_vs_copy() {
        use std::process::Command;
        let tmp = tempfile::tempdir().unwrap();
        let t = tmp.path().canonicalize().unwrap();
        let (a, clone, copy) = (t.join("a"), t.join("clone"), t.join("copy"));
        for d in [&a, &clone, &copy] {
            fs::create_dir_all(d.join("pkg")).unwrap();
        }
        for n in 0..5 {
            let f = a.join(format!("pkg/f{n}"));
            fs::write(&f, vec![n as u8 + 1; 64 * 1024]).unwrap();
            fs::File::open(&f).unwrap().sync_all().unwrap();
            let ok = |args: &[&std::ffi::OsStr]| {
                Command::new("cp").args(args).status().unwrap().success()
            };
            assert!(ok(&[
                "-c".as_ref(),
                f.as_os_str(),
                clone.join(format!("pkg/f{n}")).as_os_str()
            ]));
            assert!(ok(&[
                f.as_os_str(),
                copy.join(format!("pkg/f{n}")).as_os_str()
            ]));
        }
        for d in [&clone, &copy] {
            for e in fs::read_dir(d.join("pkg")).unwrap().flatten() {
                fs::File::open(e.path()).unwrap().sync_all().unwrap();
            }
        }
        assert_eq!(shared_fraction(&a, &clone), Some(1.0));
        assert_eq!(shared_fraction(&a, &copy), Some(0.0));
        assert_eq!(shared_fraction(&a, &t.join("missing")), None);
    }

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
}
