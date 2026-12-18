use std::path::Path;
use std::process::Command;

use jig::{paths, state};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

fn repo() -> (tempfile::TempDir, std::path::PathBuf) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir_all(root.join("a/b")).unwrap();
    git(&root, &["init", "-q"]);
    std::fs::write(root.join("jig.toml"), "").unwrap();
    git(&root, &["add", "jig.toml"]);
    git(&root, &["commit", "-q", "-m", "init"]);
    (tmp, root)
}

#[test]
fn project_root_from_subdir() {
    let (_tmp, root) = repo();
    let p = paths::project(&root.join("a/b")).unwrap();
    assert_eq!(p.root, root);
    assert_eq!(p.git_root.as_deref(), Some(root.as_path()));
    assert_eq!(p.config, Some(root.join("jig.toml")));
}

#[test]
fn trust_key_same_for_worktree() {
    let (tmp, root) = repo();
    // Not canonical: git on Windows can't take a `\\?\` path.
    let wt = tmp.path().join("wt");
    git(&root, &["worktree", "add", "-q", wt.to_str().unwrap()]);
    let a = paths::project(&root).unwrap();
    let b = paths::project(&wt).unwrap();
    assert_ne!(a.root, b.root);
    assert_eq!(a.trust_key(), b.trust_key());
}

#[test]
fn outside_git_root_is_cwd() {
    let tmp = tempfile::tempdir().unwrap();
    let cwd = tmp.path().canonicalize().unwrap();
    let p = paths::project(&cwd).unwrap();
    assert_eq!(p.root, cwd);
    assert!(p.git_root.is_none() && p.common_dir.is_none());
    assert_eq!(p.trust_key(), cwd.to_string_lossy());
}

#[test]
fn concurrent_updates_do_not_lose_writes() {
    let tmp = tempfile::tempdir().unwrap();
    // Only this test touches the environment, so no cross-test race.
    unsafe { std::env::set_var("JIG_STATE_DIR", tmp.path()) };
    let threads: Vec<_> = (0..8)
        .map(|_| {
            std::thread::spawn(|| {
                for _ in 0..25 {
                    state::update::<u64, _>("counter", |n| {
                        *n += 1;
                        Ok(())
                    })
                    .unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    assert_eq!(state::read::<u64>("counter").unwrap(), 200);
}
