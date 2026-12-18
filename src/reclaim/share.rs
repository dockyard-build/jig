//! Is a node_modules really a copy, or shared with the package store (APFS clones, hard links)?

use std::fs;
use std::path::{Path, PathBuf};

use crate::clutter::dev;

/// Fewest sampled files sharing blocks for a node_modules to still count as shared.
pub(super) const SHARED_MIN: f64 = 0.5;

/// pnpm or bun installed this node_modules (their installs clone or hard-link from a store).
pub(super) fn store_tree(owner: &Path, nm: &Path) -> bool {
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
pub(super) fn shared_fraction(reference: &Path, other: &Path) -> Option<f64> {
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
pub(super) fn copy_cause(owner: &Path) -> String {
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

#[cfg(test)]
mod tests {
    #[cfg(target_os = "macos")]
    use super::*;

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
}
