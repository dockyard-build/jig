//! Reclaim: find agent worktrees and rebuildable build output under the scan roots, size them
//! honestly and classify each as keep / review / safe. Scanning never changes anything on disk.

mod classify;
mod scan;
mod share;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

pub use classify::{Class, PrState, WtFacts, classify_build, classify_worktree};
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
