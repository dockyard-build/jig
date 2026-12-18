//! Filesystem helpers shared by the reclaim engine (which `sys` and `sys clean` also use):
//! scan roots, devices, ages. Nothing here follows a symlink or crosses a mount.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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

/// True when no directory under `dir` is on a different filesystem than `on`.
pub(crate) fn one_filesystem(dir: &Path, on: u64) -> bool {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mount_check_compares_devices() {
        let tmp = tempfile::tempdir().unwrap();
        let d = tmp.path().join("a/node_modules/pkg");
        fs::create_dir_all(&d).unwrap();
        let on = dev(&fs::metadata(&d).unwrap());
        assert!(one_filesystem(tmp.path(), on));
        assert!(!one_filesystem(tmp.path(), on.wrapping_add(1)) || !cfg!(unix));
    }

    #[test]
    fn broad_roots_are_skipped() {
        assert!(usable_roots(&[PathBuf::from("/")]).is_empty());
    }
}
