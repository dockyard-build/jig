//! Git and GitHub CLI helpers. Pure: they return data or errors and never print.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::{Result, anyhow};
use serde::Serialize;

use crate::output::JigError;
use crate::util::git;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ChangeKind {
    Added,
    Modified,
    Deleted,
    Renamed,
    Untracked,
    Conflicted,
}

impl ChangeKind {
    pub fn label(self) -> &'static str {
        match self {
            ChangeKind::Added => "added",
            ChangeKind::Modified => "modified",
            ChangeKind::Deleted => "deleted",
            ChangeKind::Renamed => "renamed",
            ChangeKind::Untracked => "untracked",
            ChangeKind::Conflicted => "conflicted",
        }
    }
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
    pub staged: bool,
    /// First path component, or "." for files in the repo root.
    pub area: String,
}

fn area_of(path: &str) -> String {
    path.split_once('/').map_or(".", |(a, _)| a).to_string()
}

pub fn repo_root(cwd: &Path) -> Result<PathBuf> {
    git(&["rev-parse", "--show-toplevel"], cwd)
        .map(PathBuf::from)
        .map_err(|_| {
            JigError::new("not_a_repo", "not inside a git repository")
                .with_hint("run this from a git repository")
                .into()
        })
}

/// Run git and return whether it exited zero (errors only when git can't start).
pub fn git_ok(root: &Path, args: &[&str]) -> Result<bool> {
    Ok(Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| anyhow!("failed to run `git`: {e}"))?
        .status
        .success())
}

fn ref_exists(root: &Path, r: &str) -> bool {
    git_ok(root, &["rev-parse", "--verify", "--quiet", r]).unwrap_or(false)
}

/// The `origin/HEAD` target if set, else the first existing local of main, master, prod.
pub fn base_branch(root: &Path) -> Result<String> {
    if let Ok(s) = git(
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
        root,
    ) {
        if let Some(b) = s.strip_prefix("origin/") {
            return Ok(b.to_string());
        }
    }
    ["main", "master", "prod"]
        .into_iter()
        .find(|b| ref_exists(root, &format!("refs/heads/{b}")))
        .map(String::from)
        .ok_or_else(|| {
            JigError::new("no_base_branch", "can't tell which branch is the base")
                .with_hint("create `main`, or run `git remote set-head origin <branch>`")
                .into()
        })
}

/// None when HEAD is detached.
pub fn current_branch(root: &Path) -> Result<Option<String>> {
    let b = git(&["branch", "--show-current"], root)?;
    Ok((!b.is_empty()).then_some(b))
}

pub fn changes(root: &Path) -> Result<Vec<Change>> {
    Ok(parse_status(&git(
        &["status", "--porcelain=v2", "-z", "--untracked-files=all"],
        root,
    )?))
}

fn kind_of(c: char) -> ChangeKind {
    match c {
        'A' | 'C' => ChangeKind::Added,
        'D' => ChangeKind::Deleted,
        'R' => ChangeKind::Renamed,
        _ => ChangeKind::Modified,
    }
}

fn parse_status(out: &str) -> Vec<Change> {
    let mut records = out.split('\0').filter(|r| !r.is_empty());
    let mut v = Vec::new();
    while let Some(rec) = records.next() {
        let (kind, staged, path) = match rec.as_bytes()[0] {
            b'?' => (ChangeKind::Untracked, false, &rec[2..]),
            b'1' | b'2' => {
                let n = if rec.starts_with('1') { 9 } else { 10 };
                let f: Vec<&str> = rec.splitn(n, ' ').collect();
                let mut xy = f[1].chars();
                let (x, y) = (xy.next().unwrap_or('.'), xy.next().unwrap_or('.'));
                if rec.starts_with('2') {
                    records.next(); // the original path
                }
                let k = if x != '.' { kind_of(x) } else { kind_of(y) };
                (k, x != '.', f[n - 1])
            }
            b'u' => (
                ChangeKind::Conflicted,
                false,
                rec.splitn(11, ' ').last().unwrap_or(""),
            ),
            _ => continue,
        };
        v.push(Change {
            path: path.to_string(),
            kind,
            staged,
            area: area_of(path),
        });
    }
    v
}

pub fn rev_parse(root: &Path, r: &str) -> Result<String> {
    git(&["rev-parse", r], root)
}

/// The upstream of `branch` (e.g. `origin/main`), if it has one.
pub fn upstream(root: &Path, branch: &str) -> Option<String> {
    git(
        &[
            "rev-parse",
            "--abbrev-ref",
            &format!("{branch}@{{upstream}}"),
        ],
        root,
    )
    .ok()
}

/// (ahead, behind) of `branch` relative to `upstream`; None when `upstream` doesn't exist.
pub fn ahead_behind(root: &Path, branch: &str, upstream: &str) -> Result<Option<(u32, u32)>> {
    if !ref_exists(root, upstream) {
        return Ok(None);
    }
    let out = git(
        &[
            "rev-list",
            "--left-right",
            "--count",
            &format!("{branch}...{upstream}"),
        ],
        root,
    )?;
    let mut n = out.split_whitespace().map(|s| s.parse::<u32>().ok());
    Ok(match (n.next().flatten(), n.next().flatten()) {
        (Some(a), Some(b)) => Some((a, b)),
        _ => None,
    })
}

pub fn is_merged(root: &Path, branch: &str, base: &str) -> Result<bool> {
    git_ok(root, &["merge-base", "--is-ancestor", branch, base])
}

pub fn local_branches(root: &Path) -> Result<Vec<String>> {
    Ok(git(
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
        root,
    )?
    .lines()
    .map(String::from)
    .collect())
}

/// True when a rebase or merge-less rebase state directory exists.
pub fn rebase_in_progress(root: &Path) -> bool {
    ["rebase-merge", "rebase-apply"].iter().any(|d| {
        git(&["rev-parse", "--git-path", d], root)
            .map(|p| root.join(p).exists())
            .unwrap_or(false)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeEntry {
    pub path: PathBuf,
    /// None when detached or bare.
    pub branch: Option<String>,
}

/// All worktrees of the repo containing `root`; the main one is first.
pub fn worktree_list(root: &Path) -> Result<Vec<WorktreeEntry>> {
    Ok(parse_worktrees(&git(
        &["worktree", "list", "--porcelain", "-z"],
        root,
    )?))
}

fn parse_worktrees(out: &str) -> Vec<WorktreeEntry> {
    let mut v: Vec<WorktreeEntry> = Vec::new();
    for field in out.split('\0') {
        if let Some(p) = field.strip_prefix("worktree ") {
            v.push(WorktreeEntry {
                path: PathBuf::from(p),
                branch: None,
            });
        } else if let (Some(b), Some(last)) = (field.strip_prefix("branch "), v.last_mut()) {
            last.branch = Some(b.strip_prefix("refs/heads/").unwrap_or(b).to_string());
        }
    }
    v
}

pub fn gh_available() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path).any(|d| crate::plugins::is_executable(&d.join("gh")))
}

pub fn require_gh() -> Result<()> {
    if gh_available() {
        return Ok(());
    }
    Err(
        JigError::new("gh_missing", "the GitHub CLI (`gh`) is not installed")
            .with_hint("install GitHub CLI: https://cli.github.com")
            .into(),
    )
}

/// Run `gh` and return its output whatever the exit status.
pub fn gh_raw(root: &Path, args: &[&str]) -> Result<Output> {
    require_gh()?;
    Command::new("gh")
        .args(args)
        .current_dir(root)
        .output()
        .map_err(|e| anyhow!("failed to run `gh`: {e}"))
}

/// Run `gh` and return trimmed stdout; the error carries gh's stderr.
pub fn gh(root: &Path, args: &[&str]) -> Result<String> {
    let out = gh_raw(root, args)?;
    if !out.status.success() {
        return Err(anyhow!(
            "`gh {}` failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// A merged PR for `branch` whose head is exactly `tip` (a reused branch name doesn't count).
pub fn pr_merged(root: &Path, branch: &str, tip: &str) -> bool {
    gh(
        root,
        &[
            "pr",
            "list",
            "--state",
            "merged",
            "--head",
            branch,
            "--json",
            "number,headRefOid",
        ],
    )
    .ok()
    .and_then(|s| serde_json::from_str::<Vec<serde_json::Value>>(&s).ok())
    .is_some_and(|v| v.iter().any(|p| p["headRefOid"].as_str() == Some(tip)))
}

/// The URL of the open PR whose head is `branch`, if there is one.
pub fn open_pr(root: &Path, branch: &str) -> Option<String> {
    gh(
        root,
        &[
            "pr",
            "list",
            "--head",
            branch,
            "--state",
            "open",
            "--json",
            "url",
            "--jq",
            ".[0].url // empty",
        ],
    )
    .ok()
    .filter(|u| !u.is_empty() && u != "null")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_worktree_list() {
        let s = "worktree /r\0HEAD abc\0branch refs/heads/main\0\0\
                 worktree /w/a b\0HEAD def\0detached\0\0\
                 worktree /w/c\0HEAD 123\0branch refs/heads/feat/x\0locked\0\0";
        let w = parse_worktrees(s);
        let got: Vec<_> = w
            .iter()
            .map(|w| (w.path.to_str().unwrap(), w.branch.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("/r", Some("main")),
                ("/w/a b", None),
                ("/w/c", Some("feat/x"))
            ]
        );
    }

    #[test]
    fn parses_porcelain_v2() {
        let s = "1 .M N... 100644 100644 100644 a b src/a.rs\0\
                 1 A. N... 000000 100644 100644 a b new.txt\0\
                 2 R. N... 100644 100644 100644 a b R100 moved.rs\0old.rs\0\
                 u UU N... 1 2 3 4 a b c conflict.txt\0\
                 ? docs/x.md\0";
        let c = parse_status(s);
        let got: Vec<_> = c
            .iter()
            .map(|c| (c.path.as_str(), c.kind, c.staged, c.area.as_str()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("src/a.rs", ChangeKind::Modified, false, "src"),
                ("new.txt", ChangeKind::Added, true, "."),
                ("moved.rs", ChangeKind::Renamed, true, "."),
                ("conflict.txt", ChangeKind::Conflicted, false, "."),
                ("docs/x.md", ChangeKind::Untracked, false, "docs"),
            ]
        );
    }
}
