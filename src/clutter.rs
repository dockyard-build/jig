//! Stale dev clutter (`node_modules`, Rust `target`, `.next`) found under the scan roots, and the
//! guarded removal `sys clean` uses. Nothing is followed through a symlink or across a mount.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

/// Total time sizes may take across one scan.
const BUDGET: Duration = Duration::from_secs(5);
/// Never descended into (matched dirs aren't either; hidden dirs are skipped separately).
const SKIP: &[&str] = &["Library", "Applications", "node_modules"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Kind {
    #[serde(rename = "node_modules")]
    NodeModules,
    #[serde(rename = "target")]
    Target,
    #[serde(rename = "next")]
    Next,
}

impl Kind {
    fn basename(self) -> &'static str {
        match self {
            Kind::NodeModules => "node_modules",
            Kind::Target => "target",
            Kind::Next => ".next",
        }
    }

    /// The file that must sit next to the dir for it to count as that kind's build output.
    fn sibling(self) -> Option<&'static str> {
        match self {
            Kind::NodeModules => Some("package.json"), // a real project, not a global install
            Kind::Target => Some("Cargo.toml"),
            Kind::Next => Some("package.json"),
        }
    }

    fn of(name: &str) -> Option<Kind> {
        [Kind::NodeModules, Kind::Target, Kind::Next]
            .into_iter()
            .find(|k| k.basename() == name)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Item {
    pub path: PathBuf,
    pub kind: Kind,
    /// Lower bound when the scan is `partial`.
    pub size: u64,
    pub age_days: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Scan {
    pub items: Vec<Item>,
    /// The time budget ran out, so some sizes are lower bounds (or 0).
    pub partial: bool,
    /// The canonical roots that were scanned: the only place removal is allowed.
    pub roots: Vec<PathBuf>,
}

#[cfg(unix)]
pub(crate) fn dev(m: &fs::Metadata) -> u64 {
    std::os::unix::fs::MetadataExt::dev(m)
}
#[cfg(not(unix))]
pub(crate) fn dev(_: &fs::Metadata) -> u64 {
    0
}

pub(crate) fn age_days(newest: SystemTime) -> u64 {
    SystemTime::now()
        .duration_since(newest)
        .map_or(0, |d| d.as_secs() / 86_400)
}

/// Newest mtime among the dir and its immediate children.
pub(crate) fn newest(dir: &Path) -> Option<SystemTime> {
    let mut t = fs::symlink_metadata(dir).ok()?.modified().ok()?;
    for e in fs::read_dir(dir).ok()?.flatten() {
        if let Ok(m) = e.path().symlink_metadata().and_then(|m| m.modified()) {
            t = t.max(m);
        }
    }
    Some(t)
}

/// Does `dir` (a real directory named for `kind`) have what that kind needs beside it?
fn plausible(dir: &Path, kind: Kind) -> bool {
    kind.sibling()
        .is_none_or(|f| dir.parent().is_some_and(|p| p.join(f).is_file()))
}

/// Apparent size of a tree on device `on`, not following symlinks, stopping at the deadline.
fn size(dir: &Path, on: u64, deadline: Instant, partial: &mut bool) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0;
    for e in entries.flatten() {
        if Instant::now() >= deadline {
            *partial = true;
            return total;
        }
        let Ok(m) = e.path().symlink_metadata() else {
            continue;
        };
        if m.is_dir() {
            if dev(&m) == on {
                total += size(&e.path(), on, deadline, partial);
            }
        } else if m.is_file() {
            total += m.len();
        }
    }
    total
}

struct Walk {
    depth: usize,
    stale_days: u64,
    deadline: Instant,
    partial: bool,
    items: Vec<Item>,
}

impl Walk {
    fn dir(&mut self, dir: &Path, on: u64, level: usize) {
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for e in entries.flatten() {
            let Ok(m) = e.path().symlink_metadata() else {
                continue;
            };
            if !m.is_dir() || dev(&m) != on {
                continue; // files, symlinks, other filesystems
            }
            let path = e.path();
            let name = e.file_name().to_string_lossy().into_owned();
            if let Some(kind) = Kind::of(&name)
                && plausible(&path, kind)
            {
                // Matched: reported if stale, never descended into.
                if let Some(t) = newest(&path)
                    && age_days(t) >= self.stale_days
                {
                    let size = size(&path, on, self.deadline, &mut self.partial);
                    self.items.push(Item {
                        path,
                        kind,
                        size,
                        age_days: age_days(t),
                    });
                }
                continue;
            }
            if name.starts_with('.') || SKIP.contains(&name.as_str()) || level >= self.depth {
                continue;
            }
            self.dir(&path, on, level + 1);
        }
    }
}

/// The roots that may be scanned: canonical, existing dirs, deduplicated, never `/` or the
/// directory holding home (too broad a root, warned about on stderr).
pub(crate) fn usable_roots(roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = vec![];
    for root in roots {
        let Ok(root) = root.canonicalize() else {
            continue;
        };
        if root.parent().is_none()
            || dirs::home_dir()
                .and_then(|h| h.parent().map(Path::to_path_buf))
                .is_some_and(|p| p == root)
        {
            eprintln!("warning: not scanning {}: too broad a root", root.display());
            continue;
        }
        if root.is_dir() && !out.contains(&root) {
            out.push(root);
        }
    }
    out
}

/// Scan `roots` (to `depth` levels) for clutter untouched for `stale_days`.
pub fn scan(roots: &[PathBuf], depth: usize, stale_days: u64) -> Scan {
    let mut w = Walk {
        depth,
        stale_days,
        deadline: Instant::now() + BUDGET,
        partial: false,
        items: vec![],
    };
    let mut out = Scan::default();
    for root in usable_roots(roots) {
        let Ok(m) = fs::metadata(&root) else {
            continue;
        };
        w.dir(&root, dev(&m), 1);
        out.roots.push(root);
    }
    w.items.sort_by(|a, b| a.path.cmp(&b.path));
    w.items.dedup_by(|a, b| a.path == b.path); // overlapping roots
    out.items = w.items;
    out.partial = w.partial;
    out
}

/// True when no directory under `dir` is on a different filesystem than `on`.
fn one_filesystem(dir: &Path, on: u64) -> bool {
    let Ok(entries) = fs::read_dir(dir) else {
        return false;
    };
    entries
        .flatten()
        .all(|e| match e.path().symlink_metadata() {
            Ok(m) if m.is_dir() => dev(&m) == on && one_filesystem(&e.path(), on),
            Ok(_) => true,
            Err(_) => false,
        })
}

/// Why `item` may not be removed right now, or None when every check passes. Run immediately
/// before deleting: the scan result is only a list of candidates.
pub fn refusal(item: &Item, scan: &Scan, stale_days: u64) -> Option<&'static str> {
    let path = &item.path;
    let Ok(m) = fs::symlink_metadata(path) else {
        return Some("already gone");
    };
    if !m.is_dir() {
        return Some("not a real directory"); // includes symlinks
    }
    if path.file_name().is_none_or(|n| n != item.kind.basename()) || !plausible(path, item.kind) {
        return Some("no longer looks like build output");
    }
    match path.canonicalize() {
        Ok(c) if &c == path => {}
        _ => return Some("path resolves somewhere else"),
    }
    let Some(root) = scan.roots.iter().find(|r| path.starts_with(r)) else {
        return Some("outside the scan roots");
    };
    let Ok(rm) = fs::metadata(root) else {
        return Some("scan root unreadable");
    };
    if dev(&m) != dev(&rm) || !one_filesystem(path, dev(&m)) {
        return Some("crosses a mount");
    }
    match newest(path) {
        Some(t) if age_days(t) >= stale_days => None,
        _ => Some("touched since the scan"),
    }
}

/// Remove `item` if every check in `refusal` passes.
pub fn remove(item: &Item, scan: &Scan, stale_days: u64) -> Result<(), String> {
    if let Some(why) = refusal(item, scan, stale_days) {
        return Err(why.into());
    }
    fs::remove_dir_all(&item.path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn old(p: &Path) {
        let t = SystemTime::now() - Duration::from_secs(90 * 86_400);
        fs::File::open(p).unwrap().set_modified(t).unwrap();
    }

    /// A stale `<root>/<rel>` of `kind` with its sibling file, scanned.
    fn stale(root: &Path, rel: &str) -> (PathBuf, Scan) {
        let d = root.join(rel);
        fs::create_dir_all(d.join("pkg")).unwrap();
        fs::write(d.join("pkg/f"), "12345").unwrap();
        let sib = if rel.ends_with("target") {
            "Cargo.toml"
        } else {
            "package.json"
        };
        fs::write(d.parent().unwrap().join(sib), "").unwrap();
        for p in [d.join("pkg/f"), d.join("pkg"), d.clone()] {
            old(&p);
        }
        (d, scan(&[root.to_path_buf()], 6, 30))
    }

    fn root(tmp: &tempfile::TempDir) -> PathBuf {
        tmp.path().canonicalize().unwrap()
    }

    #[test]
    fn scans_only_stale_plausible_real_dirs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = root(&tmp);
        let (a, _) = stale(&root, "a/node_modules");
        let (r, _) = stale(&root, "r/target");
        let (fresh, _) = stale(&root, "b/node_modules");
        fs::File::open(&fresh)
            .unwrap()
            .set_modified(SystemTime::now())
            .unwrap();
        let (_, _) = stale(&root, "c/target");
        fs::remove_file(root.join("c/Cargo.toml")).unwrap(); // target without Cargo.toml
        let (_, _) = stale(&root, "g/node_modules");
        fs::remove_file(root.join("g/package.json")).unwrap(); // global-install style
        let real = root.join("elsewhere");
        fs::create_dir_all(&real).unwrap();
        fs::write(root.join("e.json"), "").unwrap();
        fs::create_dir_all(root.join("e")).unwrap();
        fs::write(root.join("e/package.json"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, root.join("e/node_modules")).unwrap();
        let s = scan(std::slice::from_ref(&root), 6, 30);
        let paths: Vec<_> = s.items.iter().map(|i| i.path.clone()).collect();
        assert_eq!(paths, vec![a, r]);
        assert_eq!(s.items[0].size, 5);
        assert!(s.items[0].age_days >= 89);
    }

    #[test]
    fn every_guard_refuses_an_existing_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = root(&tmp);
        let (d, s) = stale(&root, "a/node_modules");
        let item = s.items[0].clone();
        assert_eq!(refusal(&item, &s, 30), None);
        // outside the scan roots
        let other = tempfile::tempdir().unwrap();
        let elsewhere = Scan {
            roots: vec![root_of(&other)],
            ..s.clone()
        };
        assert_eq!(
            refusal(&item, &elsewhere, 30),
            Some("outside the scan roots")
        );
        // touched since the scan
        fs::write(d.join("new"), "x").unwrap();
        assert_eq!(refusal(&item, &s, 30), Some("touched since the scan"));
        fs::remove_file(d.join("new")).unwrap();
        old(&d);
        assert_eq!(refusal(&item, &s, 30), None);
        // basename mismatch
        let renamed = Item {
            kind: Kind::Target,
            ..item.clone()
        };
        assert_eq!(
            refusal(&renamed, &s, 30),
            Some("no longer looks like build output")
        );
        // sibling gone
        fs::remove_file(root.join("a/package.json")).unwrap();
        assert_eq!(
            refusal(&item, &s, 30),
            Some("no longer looks like build output")
        );
        fs::write(root.join("a/package.json"), "").unwrap();
        let (t, ts) = stale(&root, "r/target");
        let titem = ts.items.iter().find(|i| i.path == t).unwrap().clone();
        assert_eq!(refusal(&titem, &ts, 30), None);
        fs::remove_file(root.join("r/Cargo.toml")).unwrap();
        assert_eq!(
            refusal(&titem, &ts, 30),
            Some("no longer looks like build output")
        );
        // symlink in its place
        #[cfg(unix)]
        {
            let keep = root.join("keep");
            fs::create_dir_all(&keep).unwrap();
            fs::remove_dir_all(&d).unwrap();
            std::os::unix::fs::symlink(&keep, &d).unwrap();
            assert_eq!(refusal(&item, &s, 30), Some("not a real directory"));
            assert!(keep.exists());
        }
    }

    fn root_of(t: &tempfile::TempDir) -> PathBuf {
        t.path().canonicalize().unwrap()
    }

    #[test]
    fn mount_check_compares_devices() {
        // A dir tree entirely on one device passes; a different expected device fails.
        let tmp = tempfile::tempdir().unwrap();
        let root = root(&tmp);
        let (d, _) = stale(&root, "a/node_modules");
        let on = dev(&fs::metadata(&d).unwrap());
        assert!(one_filesystem(&d, on));
        assert!(!one_filesystem(&d, on.wrapping_add(1)) || !cfg!(unix));
    }

    #[test]
    fn broad_roots_are_skipped() {
        assert!(scan(&[PathBuf::from("/")], 1, 30).roots.is_empty());
    }
}
