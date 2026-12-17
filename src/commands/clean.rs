use std::fs;
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::output::Ctx;
use crate::util::human_bytes;

/// Artifact directories looked for at the top level of the current directory.
const ARTIFACT_DIRS: &[&str] = &[
    "node_modules",
    "target",
    ".next",
    "dist",
    "build",
    ".turbo",
    ".svelte-kit",
    ".parcel-cache",
    "coverage",
];
/// Directories never descended into when hunting for .DS_Store files.
const SKIP_DIRS: &[&str] = &["node_modules", ".git"];

pub fn run(ctx: &Ctx, dry_run: bool) -> Result<()> {
    let found = find(Path::new("."))?;
    if found.is_empty() {
        eprintln!("Nothing to clean");
        return Ok(());
    }

    let mut total = 0;
    for (path, size) in &found {
        total += size;
        println!("{:>10}  {}", human_bytes(*size as f64), path.display());
    }
    eprintln!(
        "{} item(s), {} total",
        found.len(),
        human_bytes(total as f64)
    );
    if dry_run {
        return Ok(());
    }

    if !ctx.yes {
        if !std::io::stdin().is_terminal() {
            bail!("refusing to delete without confirmation; pass --yes");
        }
        eprint!("Remove these? [y/N] ");
        std::io::stderr().flush()?;
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer)?;
        if !matches!(answer.trim(), "y" | "Y" | "yes") {
            eprintln!("Aborted");
            return Ok(());
        }
    }

    for (path, _) in &found {
        // Only real dirs/files are collected (never symlinks); remove_dir_all doesn't follow links inside.
        let res = if path.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        res.with_context(|| format!("removing {}", path.display()))?;
    }
    eprintln!("Removed {}", human_bytes(total as f64));
    Ok(())
}

/// Top-level artifact dirs plus .DS_Store files anywhere below `root`, with sizes.
fn find(root: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let mut found = Vec::new();
    for name in ARTIFACT_DIRS {
        let path = root.join(name);
        // symlink_metadata: a symlinked node_modules is skipped, not followed.
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            found.push((path.clone(), dir_size(&path)));
        }
    }
    find_ds_store(root, true, &mut found)?;
    Ok(found)
}

fn find_ds_store(dir: &Path, top: bool, found: &mut Vec<(PathBuf, u64)>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))? {
        let entry = entry?;
        let ty = entry.file_type()?; // does not follow symlinks
        let name = entry.file_name();
        let path = entry.path();
        if ty.is_dir() {
            let is_artifact = top && ARTIFACT_DIRS.iter().any(|a| name == *a);
            if !is_artifact && !SKIP_DIRS.iter().any(|s| name == *s) {
                find_ds_store(&path, false, found)?;
            }
        } else if ty.is_file() && name == ".DS_Store" {
            found.push((path, entry.metadata()?.len()));
        }
    }
    Ok(())
}

/// Apparent size of a directory tree, not following symlinks. Unreadable entries count as 0.
fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(t) if t.is_file() => e.metadata().map_or(0, |m| m.len()),
            _ => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_artifacts_and_ds_store_without_descending() {
        let root = std::env::temp_dir().join(format!("jig-clean-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        fs::write(root.join("node_modules/pkg/index.js"), "12345").unwrap();
        fs::write(root.join("node_modules/.DS_Store"), "x").unwrap();
        fs::create_dir_all(root.join("src/build")).unwrap();
        fs::create_dir_all(root.join("dist")).unwrap();
        fs::write(root.join("dist/.DS_Store"), "x").unwrap();
        fs::write(root.join("src/.DS_Store"), "xx").unwrap();
        fs::write(root.join("src/main.rs"), "").unwrap();

        let found = find(&root).unwrap();
        let names: Vec<_> = found
            .iter()
            .map(|(p, s)| (p.strip_prefix(&root).unwrap().to_owned(), *s))
            .collect();
        assert!(names.contains(&(PathBuf::from("node_modules"), 6)));
        assert!(names.contains(&(PathBuf::from("src/.DS_Store"), 2)));
        assert!(names.contains(&(PathBuf::from("dist"), 1)));
        assert_eq!(names.len(), 3, "{names:?}"); // nested src/build is not an artifact; dist/.DS_Store not listed twice
        fs::remove_dir_all(&root).unwrap();
    }
}
