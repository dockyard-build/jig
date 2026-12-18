//! Apply: remove what a scan found. Every item is re-checked right before it is touched; the
//! scan is only a list of candidates.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use serde_json::json;

use super::scan::{Recheck, find_builds, is_output, owner_of, process_cwds};
use super::{Class, Item, ItemKind, Report, activity};
use crate::clutter::{age_days, dev, newest, one_filesystem};
use crate::procs::{self, Proc};
use crate::util::git_cmd;

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub path: PathBuf,
    pub kind: ItemKind,
    /// What the scan said removing it would free.
    pub estimate: u64,
    /// Change in the volume's free bytes across this item (0 when nothing was done).
    pub freed: i64,
    /// `removed`, `would remove`, `skipped: <why>` or `failed: <error>`.
    pub result: String,
}

pub enum Pick {
    /// Every `safe` item, plus every `--force`d one.
    AllSafe,
    /// These indices into `Report::items` (an interactive pick).
    Indices(Vec<usize>),
}

pub struct Selection {
    pub pick: Pick,
    /// Review items the user named with `--force` (canonical paths): only these may be removed
    /// although they are not safe, and only they get `git worktree remove --force`.
    pub forced: Vec<PathBuf>,
    /// The user confirmed on a terminal that items may go although processes can't be listed.
    pub unchecked_ok: bool,
}

/// Free bytes for an unprivileged user on the volume holding `path`.
pub fn free_bytes(path: &Path) -> Result<u64> {
    // Test seam: `N` always, or `A,B,C` for successive calls (the last one repeats).
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("JIG_FAKE_FREE_BYTES") {
        static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let vals: Vec<&str> = v.split(',').collect();
        return vals[n.min(vals.len() - 1)]
            .trim()
            .parse()
            .with_context(|| format!("JIG_FAKE_FREE_BYTES={v}"));
    }
    statvfs_free(path)
}

#[cfg(unix)]
fn statvfs_free(path: &Path) -> Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    // SAFETY: `c` is a valid C string and `s` a properly sized out-parameter.
    let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
        return Err(std::io::Error::last_os_error())
            .with_context(|| format!("statvfs {}", path.display()));
    }
    #[allow(clippy::unnecessary_cast)] // the field widths differ by platform
    Ok(s.f_bavail as u64 * s.f_frsize as u64)
}

#[cfg(not(unix))]
fn statvfs_free(_: &Path) -> Result<u64> {
    bail!("free space is only measured on unix")
}

/// `<state>/reclaim.log`: one JSON line per action taken.
pub fn log_path() -> Result<PathBuf> {
    Ok(crate::paths::state_dir()?.join("reclaim.log"))
}

fn log(item: &Item, o: &Outcome) -> Result<()> {
    let p = log_path()?;
    if let Some(d) = p.parent() {
        fs::create_dir_all(d)?;
    }
    let line = json!({
        "time": crate::worktree::now_rfc3339(), "kind": o.kind, "path": o.path,
        "branch": item.branch, "estimate": o.estimate, "freed": o.freed, "result": o.result,
    });
    let mut f = fs::OpenOptions::new().create(true).append(true).open(&p)?;
    writeln!(f, "{line}").with_context(|| format!("writing {}", p.display()))
}

/// Remove the selected items. Worktrees go first (their build output goes with them). With
/// `dry_run` nothing is touched or logged; each result says what would happen.
pub fn apply(report: &Report, select: &Selection, dry_run: bool) -> Result<Vec<Outcome>> {
    let forced = |i: &Item| select.forced.contains(&i.path);
    let mut chosen: Vec<&Item> = report
        .items
        .iter()
        .enumerate()
        .filter(|(n, i)| match &select.pick {
            Pick::AllSafe => i.class == Class::Safe || forced(i),
            Pick::Indices(v) => v.contains(n),
        })
        .map(|(_, i)| i)
        .collect();
    chosen.sort_by_key(|i| match i.kind {
        ItemKind::Worktree => 0,
        ItemKind::StaleRegistration => 1,
        ItemKind::Build => 2,
    });
    let mut ctx = Check {
        report,
        cwds: process_cwds(),
        owners: owners(report),
        recheck: Recheck::new(report.idle_days),
        unchecked_ok: select.unchecked_ok,
        stop: vec![],
    };
    let mut removed: Vec<PathBuf> = vec![];
    let mut out = vec![];
    for i in chosen {
        let force = forced(i);
        let mut freed = 0;
        let result = match ctx.refusal(i, force, &removed) {
            Some(why) => why,
            None if dry_run && !ctx.stop.is_empty() => {
                format!("would stop {} dev process(es) and remove", ctx.stop.len())
            }
            None if dry_run => "would remove".into(),
            None => {
                let before = free_bytes(&i.repo).ok();
                let r = stop_all(&ctx.stop, &i.path).and_then(|()| remove(i, force));
                if let (Some(b), Ok(a)) = (before, free_bytes(&i.repo)) {
                    freed = a as i64 - b as i64;
                }
                match r {
                    Ok(()) => {
                        removed.push(i.path.clone());
                        "removed".into()
                    }
                    Err(e) => format!("failed: {e:#}"),
                }
            }
        };
        let o = Outcome {
            path: i.path.clone(),
            kind: i.kind,
            estimate: i.reclaimable,
            freed,
            result,
        };
        if !dry_run && let Err(e) = log(i, &o) {
            eprintln!("warning: reclaim log: {e:#}");
        }
        out.push(o);
    }
    Ok(out)
}

/// Every checkout in the report, deepest first (for attributing a cwd to one).
fn owners(r: &Report) -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = r
        .items
        .iter()
        .filter(|i| i.kind != ItemKind::StaleRegistration)
        .flat_map(|i| {
            let wt = (i.kind == ItemKind::Worktree).then(|| i.path.clone());
            [Some(i.repo.clone()), i.owner.clone(), wt]
        })
        .flatten()
        .collect();
    v.sort_by_key(|o| std::cmp::Reverse(o.as_os_str().len()));
    v.dedup();
    v
}

struct Check<'a> {
    report: &'a Report,
    /// Process cwds listed just now; None when they can't be.
    cwds: Option<Vec<PathBuf>>,
    owners: Vec<PathBuf>,
    recheck: Recheck,
    unchecked_ok: bool,
    /// Dev processes to stop before removing the worktree just checked.
    stop: Vec<Proc>,
}

/// Is `path` a real directory (not a symlink) at its canonical path?
fn real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
        && path.canonicalize().is_ok_and(|c| c == path)
}

impl Check<'_> {
    /// Why `i` may not be removed right now (`skipped: ...`), or None.
    fn refusal(&mut self, i: &Item, force: bool, removed: &[PathBuf]) -> Option<String> {
        self.stop.clear();
        self.why_not(i, force, removed)
            .map(|why| format!("skipped: {why}"))
    }

    fn why_not(&mut self, i: &Item, force: bool, removed: &[PathBuf]) -> Option<String> {
        if i.kind == ItemKind::Build && removed.iter().any(|w| i.path.starts_with(w)) {
            return Some("removed with its worktree".into());
        }
        match i.class {
            Class::Keep => return Some(format!("keep ({})", i.reason)),
            Class::Review if !force => {
                return Some(format!(
                    "review ({}); name it with --force to remove it",
                    i.reason
                ));
            }
            _ => {}
        }
        if !self.report.roots.iter().any(|r| i.repo.starts_with(r)) {
            return Some("its repo is outside the scan roots".into());
        }
        match i.kind {
            ItemKind::StaleRegistration => fs::symlink_metadata(&i.path)
                .is_ok()
                .then(|| "the directory is back".into()),
            ItemKind::Worktree => self.worktree(i, force),
            ItemKind::Build => self.build(i),
        }
    }

    fn under_root(&self, p: &Path) -> bool {
        self.report.roots.iter().any(|r| p.starts_with(r))
    }

    fn worktree(&mut self, i: &Item, force: bool) -> Option<String> {
        if !real_dir(&i.path) {
            return Some("no longer a real directory at that path".into());
        }
        if !force && !self.under_root(&i.path) {
            return Some("outside the scan roots; name it with --force to remove it".into());
        }
        match self.recheck.worktree(&i.repo, &i.path) {
            None => return Some("git no longer lists it as a worktree".into()),
            Some((Class::Keep, why)) => return Some(format!("now keep ({why})")),
            Some((Class::Review, why)) if !force => return Some(format!("now review ({why})")),
            _ => {}
        }
        // Listed again right before removal: a process may have started since the scan. Dev
        // tooling in it is stopped first; anything else keeps it.
        match process_cwds() {
            None if !self.unchecked_ok => {
                Some("processes can't be listed, so it may be in use".into())
            }
            Some(c) => {
                let n = c.iter().filter(|c| c.starts_with(&i.path)).count();
                match stoppable(&i.path, n) {
                    Ok(v) => {
                        self.stop = v;
                        None
                    }
                    Err(why) => Some(why),
                }
            }
            None => None,
        }
    }

    fn build(&mut self, i: &Item) -> Option<String> {
        let Some(owner) = i.owner.as_deref() else {
            return Some("no checkout recorded for it".into());
        };
        if !self.under_root(&i.path) {
            return Some("outside the scan roots".into());
        }
        if let Some(why) = not_output(owner, &i.path) {
            return Some(why);
        }
        match &self.cwds {
            None if !self.unchecked_ok => {
                return Some("processes can't be listed, so its checkout may be in use".into());
            }
            Some(c)
                if c.iter()
                    .any(|c| owner_of(c, &self.owners).is_some_and(|o| o == owner)) =>
            {
                return Some("a running process has its cwd in its checkout".into());
            }
            _ => {}
        }
        let age = newest(&i.path).max(activity(owner)).map_or(0, age_days);
        (age < self.report.idle_days).then(|| format!("touched {age}d ago, since the scan"))
    }
}

/// The `n` processes with their cwd in `dir` (from the cwd listing), if every one is dev
/// tooling jig may stop unattended (not exempt, not protected); else why the worktree stays.
fn stoppable(dir: &Path, n: usize) -> std::result::Result<Vec<Proc>, String> {
    if n == 0 {
        return Ok(vec![]);
    }
    let all = procs::snapshot();
    let exempt =
        procs::exempt_pids(&all).map_err(|e| format!("agent records can't be read: {e:#}"))?;
    let inside = procs::inside(&all, dir);
    if let Some(p) = inside
        .iter()
        .find(|p| !procs::is_dev_tool(p) || exempt.contains(&p.pid) || procs::protected(&all, p))
    {
        return Err(format!(
            "{} (pid {}) has its cwd inside it and isn't a dev process jig may stop",
            p.name, p.pid
        ));
    }
    if inside.len() < n {
        return Err("another user's process has its cwd inside it".into());
    }
    Ok(inside.into_iter().cloned().collect())
}

/// Stop `ps`, then make sure nothing has its cwd in `dir` any more.
fn stop_all(ps: &[Proc], dir: &Path) -> Result<()> {
    if ps.is_empty() {
        return Ok(());
    }
    for p in ps {
        procs::terminate(p, false)?;
    }
    if process_cwds().is_none_or(|c| c.iter().any(|c| c.starts_with(dir))) {
        bail!("a process still has its cwd inside it after stopping its dev processes");
    }
    Ok(())
}

/// Why `path` is not build output of `owner` that may be deleted right now, or None.
fn not_output(owner: &Path, path: &Path) -> Option<String> {
    if !real_dir(path) || !path.starts_with(owner) || !real_dir(owner) {
        return Some("no longer a real directory at that path".into());
    }
    if !is_output(owner, path) {
        return Some("git tracks it, or no longer ignores it".into());
    }
    let on = fs::metadata(owner).map(|m| dev(&m)).ok();
    if on.is_none()
        || fs::metadata(path).map(|m| dev(&m)).ok() != on
        || !one_filesystem(path, on.unwrap_or_default())
    {
        return Some("crosses a mount".into());
    }
    None
}

/// The build folders of the checkout `owner` (canonical) that are safe to delete.
pub fn build_folders(owner: &Path) -> Vec<PathBuf> {
    find_builds(owner)
        .into_iter()
        .filter(|p| not_output(owner, p).is_none())
        .collect()
}

/// Delete one build folder of `owner` after the same checks `apply` makes.
pub fn remove_build(owner: &Path, path: &Path) -> Result<()> {
    if let Some(why) = not_output(owner, path) {
        bail!("{}: {why}", path.display());
    }
    fs::remove_dir_all(path).with_context(|| format!("removing {}", path.display()))
}

/// `git worktree remove` (never `--force`) then `git worktree prune`.
pub fn remove_worktree(repo: &Path, path: &Path) -> Result<()> {
    git_in(repo, &["worktree", "remove", &path.to_string_lossy()])?;
    git_in(repo, &["worktree", "prune"])
}

fn git_in(repo: &Path, args: &[&str]) -> Result<()> {
    let out = git_cmd().arg("-C").arg(repo).args(args).output()?;
    if !out.status.success() {
        bail!(
            "`git {}`: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(())
}

fn remove(i: &Item, force: bool) -> Result<()> {
    match i.kind {
        ItemKind::Worktree => {
            let path = i.path.to_string_lossy();
            let mut args = vec!["worktree", "remove"];
            if force {
                args.push("--force");
            }
            args.push(&path);
            git_in(&i.repo, &args)?;
            git_in(&i.repo, &["worktree", "prune"])
        }
        ItemKind::StaleRegistration => git_in(&i.repo, &["worktree", "prune"]),
        // remove_dir_all never follows symlinks inside the tree.
        ItemKind::Build => {
            fs::remove_dir_all(&i.path).with_context(|| format!("removing {}", i.path.display()))
        }
    }
}

/// `1,3-5` / `all` → 0-based indices below `n`; None when it doesn't parse or is out of range.
pub fn parse_pick(s: &str, n: usize) -> Option<Vec<usize>> {
    let s = s.trim();
    if s.eq_ignore_ascii_case("all") {
        return Some((0..n).collect());
    }
    let mut v = vec![];
    for part in s.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (a, b) = part.split_once('-').unwrap_or((part, part));
        let (a, b): (usize, usize) = (a.trim().parse().ok()?, b.trim().parse().ok()?);
        if a == 0 || b < a || b > n {
            return None;
        }
        v.extend(a - 1..b);
    }
    v.sort_unstable();
    v.dedup();
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn picks_parse() {
        assert_eq!(parse_pick("1,3-5", 5), Some(vec![0, 2, 3, 4]));
        assert_eq!(parse_pick(" all ", 3), Some(vec![0, 1, 2]));
        assert_eq!(parse_pick("", 3), Some(vec![]));
        assert_eq!(parse_pick("2,2", 3), Some(vec![1]));
        for bad in ["0", "4", "3-1", "x", "1-"] {
            assert_eq!(parse_pick(bad, 3), None, "{bad}");
        }
    }
}
