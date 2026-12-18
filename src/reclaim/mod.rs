//! Reclaim: find agent worktrees and rebuildable build output under the scan roots, size them
//! honestly and classify each as keep / review / safe. Scanning never changes anything on disk.

mod apply;
mod classify;
mod scan;
mod share;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

pub use apply::{
    Outcome, Pick, Selection, apply, build_folders, free_bytes, log_path, parse_pick, remove_build,
    remove_worktree,
};
pub use classify::{Class, PrState, WtFacts, classify_build, classify_worktree};
pub(crate) use scan::Recheck;
pub use scan::{activity, scan};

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
    /// Past this long, sizes and sharing checks are skipped (size 0) and the report is `partial`.
    pub budget: Option<std::time::Duration>,
    /// Ask `gh` for pull request states (one call per repo with worktrees).
    pub prs: bool,
    /// Reuse sizes measured earlier in this process for folders whose mtime hasn't changed.
    pub cache_sizes: bool,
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
    /// The main checkouts found, including ones with nothing to report.
    #[serde(skip)]
    pub repo_paths: Vec<PathBuf>,
    pub seconds: u64,
    /// Process working directories could be listed. When false nothing is `safe`.
    pub in_use_checked: bool,
    /// The time budget ran out: some sizes are 0 and some sharing wasn't verified.
    pub partial: bool,
    /// Sorted by `reclaimable`, largest first.
    pub items: Vec<Item>,
    /// Why some node_modules are real copies instead of shared clones.
    pub findings: Vec<String>,
    /// Checks that could not run.
    pub notes: Vec<String>,
}

/// Per class: (class, items, reclaimable bytes), each byte counted once. Build output inside a
/// safe worktree goes with the worktree (removing it removes them); inside any other worktree it
/// counts in its own class and comes off the worktree's bytes.
pub fn totals(r: &Report) -> Vec<(Class, usize, u64)> {
    let wt_class: HashMap<&Path, Class> = r
        .items
        .iter()
        .filter(|i| i.kind == ItemKind::Worktree)
        .map(|i| (i.path.as_path(), i.class))
        .collect();
    let owned_by = |w: &Path| -> u64 {
        r.items
            .iter()
            .filter(|i| i.kind == ItemKind::Build && i.owner.as_deref() == Some(w))
            .map(|i| i.reclaimable)
            .sum()
    };
    let bytes = |i: &Item| -> Option<u64> {
        match i.kind {
            ItemKind::Worktree if i.class == Class::Safe => Some(i.reclaimable),
            ItemKind::Worktree => Some(i.reclaimable.saturating_sub(owned_by(&i.path))),
            ItemKind::Build
                if i.owner.as_deref().and_then(|o| wt_class.get(o)) == Some(&Class::Safe) =>
            {
                None
            }
            _ => Some(i.reclaimable),
        }
    };
    [Class::Safe, Class::Review, Class::Keep]
        .into_iter()
        .map(|c| {
            let of: Vec<u64> = r
                .items
                .iter()
                .filter(|i| i.class == c)
                .filter_map(bytes)
                .collect();
            (c, of.len(), of.iter().sum())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn it(kind: ItemKind, path: &str, owner: Option<&str>, class: Class, bytes: u64) -> Item {
        Item {
            kind,
            path: path.into(),
            repo: "/r".into(),
            owner: owner.map(PathBuf::from),
            branch: None,
            size: bytes,
            reclaimable: bytes,
            shared: false,
            age_days: 0,
            class,
            reason: String::new(),
            last_commit: None,
            build_bytes: None,
            facts: None,
        }
    }

    fn report(items: Vec<Item>) -> Report {
        Report {
            roots: vec![],
            idle_days: 14,
            repos: 1,
            repo_paths: vec![],
            seconds: 0,
            in_use_checked: true,
            partial: false,
            items,
            findings: vec![],
            notes: vec![],
        }
    }

    #[test]
    fn totals_count_each_byte_once() {
        let get = |r: &Report, c: Class| totals(r).into_iter().find(|t| t.0 == c).unwrap();
        // A safe worktree is removed whole: its build output is inside its bytes.
        let r = report(vec![
            it(ItemKind::Worktree, "/r/w", None, Class::Safe, 100),
            it(ItemKind::Build, "/r/w/.next", Some("/r/w"), Class::Safe, 30),
        ]);
        assert_eq!(get(&r, Class::Safe), (Class::Safe, 1, 100));
        // A worktree kept for review: its idle build output is safe on its own, counted once.
        let r = report(vec![
            it(ItemKind::Worktree, "/r/w", None, Class::Review, 100),
            it(ItemKind::Build, "/r/w/.next", Some("/r/w"), Class::Safe, 30),
            it(ItemKind::Build, "/r/.next", Some("/r"), Class::Safe, 5),
        ]);
        assert_eq!(get(&r, Class::Safe), (Class::Safe, 2, 35));
        assert_eq!(get(&r, Class::Review), (Class::Review, 1, 70));
    }
}
