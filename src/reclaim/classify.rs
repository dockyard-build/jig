//! The pure classifiers: what may be removed, from facts the scan gathered.

use serde::Serialize;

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
    /// Locked with `git worktree lock`: never removed automatically.
    pub locked: bool,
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
    if f.locked {
        return (Class::Review, "locked with `git worktree lock`".into());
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
                                        for locked in b {
                                            let f = WtFacts {
                                                in_use,
                                                active_within_idle,
                                                dirty,
                                                unpushed,
                                                merged,
                                                upstream_gone,
                                                pr,
                                                ignored_local: ignored_local.clone(),
                                                locked,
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
                                            if f.locked {
                                                assert_ne!(class, Class::Safe, "{f:?}");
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
        }
        assert_eq!(seen, 2 * 2 * 2 * 2 * 2 * 3 * 4 * 2 * 2);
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
}
