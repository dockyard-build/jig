use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::json;

use crate::output::{Ctx, JigError, cancelled, confirm, emit};
use crate::paths;
use crate::ui::Paint;
use crate::util::{git, human_bytes};

/// Artifact directories looked for at the top level of the project, each with the file that must
/// sit beside it for the directory to count as that tool's output.
const ARTIFACT_DIRS: &[(&str, &str)] = &[
    ("node_modules", "package.json"),
    ("target", "Cargo.toml"),
    (".next", "package.json"),
    ("dist", "package.json"),
    ("build", "package.json"),
    (".turbo", "package.json"),
    (".svelte-kit", "package.json"),
    (".parcel-cache", "package.json"),
    ("coverage", "package.json"),
];
/// Directories never descended into when hunting for .DS_Store files.
const SKIP_DIRS: &[&str] = &["node_modules", ".git"];

pub fn run(ctx: &Ctx, dry_run: bool) -> Result<()> {
    let project = paths::project(&std::env::current_dir()?)?;
    if project.git_root.is_none() {
        return Err(
            JigError::new("not_a_repo", "`clean` only runs inside a git repository")
                .with_hint("cd into a project first")
                .into(),
        );
    }
    let root = project.root;
    let found = find(&root)?;
    // Anything git tracks is source, not output.
    let mut kept = Vec::with_capacity(found.len());
    for f in found {
        if !is_tracked(&root, &f.0)? {
            kept.push(f);
        }
    }
    let found = kept;
    let total: u64 = found.iter().map(|(_, s)| s).sum();
    let listing = |p: Paint| -> String {
        found
            .iter()
            .map(|(path, s)| {
                format!(
                    "  {}  {}\n",
                    p.dim(&format!("{:>10}", human_bytes(*s as f64))),
                    path.display()
                )
            })
            .collect()
    };
    let items: Vec<_> = found
        .iter()
        .map(|(p, s)| json!({ "path": p, "bytes": s }))
        .collect();

    if dry_run {
        return emit(
            ctx,
            &json!({ "dry_run": true, "would_remove": items, "bytes": total }),
            || {
                let p = Paint::out();
                if found.is_empty() {
                    return format!("{}\n", p.title("clean", "nothing to clean"));
                }
                format!(
                    "{}\n{}\n  {}\n\n  {}\n",
                    p.title("clean", "dry run"),
                    listing(p),
                    p.dim(&format!("would free {}", human_bytes(total as f64))),
                    p.next(&format!("{} clean", crate::brand::BIN))
                )
            },
        );
    }
    if found.is_empty() {
        return emit(ctx, &json!({ "removed": [], "freed_bytes": 0 }), || {
            format!("{}\n", Paint::out().title("clean", "nothing to clean"))
        });
    }
    if ctx.interactive && !ctx.yes {
        eprint!("{}", listing(Paint::err()));
    }
    if !confirm(
        ctx,
        &format!("Remove these ({})", human_bytes(total as f64)),
    )? {
        return Err(cancelled());
    }
    let mut removed = vec![];
    for (path, _) in &found {
        // Only real dirs/files are collected (never symlinks); remove_dir_all doesn't follow links inside.
        let res = if path.is_dir() {
            fs::remove_dir_all(path)
        } else {
            fs::remove_file(path)
        };
        res.with_context(|| format!("removing {}", path.display()))?;
        removed.push(path.clone());
    }
    emit(
        ctx,
        &json!({ "removed": removed, "freed_bytes": total }),
        || {
            format!(
                "{} removed {}\n",
                Paint::out().mark_ok(),
                human_bytes(total as f64)
            )
        },
    )
}

/// Does git track `path` (a file, or anything under a dir)? Asked per path, case-insensitively,
/// so a tracked `Build/` on a case-insensitive disk still counts and no symlink is resolved.
pub(crate) fn is_tracked(root: &Path, path: &Path) -> Result<bool> {
    let Ok(rel) = path.strip_prefix(root) else {
        return Ok(true); // not ours to judge: keep it
    };
    let mut spec = format!(":(icase){}", rel.to_string_lossy());
    if path.is_dir() {
        spec.push('/');
    }
    Ok(!git(&["ls-files", "--", &spec], root)?.is_empty())
}

/// Plausible top-level artifact dirs plus .DS_Store files anywhere below `root`, with sizes.
fn find(root: &Path) -> Result<Vec<(PathBuf, u64)>> {
    let mut found = Vec::new();
    // The on-disk name must match exactly: on a case-insensitive disk `build` would open `Build`.
    for entry in fs::read_dir(root).with_context(|| format!("reading {}", root.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some((_, sibling)) = ARTIFACT_DIRS.iter().find(|(a, _)| name == *a) else {
            continue;
        };
        // file_type doesn't follow symlinks: a symlinked node_modules is skipped.
        if entry.file_type()?.is_dir() && root.join(sibling).is_file() {
            let path = entry.path();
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
            let is_artifact = top && ARTIFACT_DIRS.iter().any(|(a, _)| name == *a);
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
        fs::write(root.join("package.json"), "{}").unwrap();
        fs::create_dir_all(root.join("target")).unwrap(); // no Cargo.toml: not Rust output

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
