#![cfg(unix)] // setup commands are sh

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command as Std;

use assert_cmd::Command;
use serde_json::Value;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Std::new("git")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

struct Fx {
    tmp: tempfile::TempDir,
    repo: PathBuf,
}

impl Fx {
    /// A repo called `proj` on `main` with one commit, plus isolated jig state.
    fn new(jig_toml: Option<&str>) -> Fx {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("proj");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q"]);
        fs::write(repo.join("a.txt"), "a").unwrap();
        if let Some(t) = jig_toml {
            fs::write(repo.join("jig.toml"), t).unwrap();
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "init"]);
        Fx { tmp, repo }
    }

    fn jig_in(&self, dir: &Path) -> Command {
        let mut c = Command::cargo_bin("jig").unwrap();
        c.current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .env("JIG_STATE_DIR", self.tmp.path().join("state"))
            .env("JIG_CONFIG", self.tmp.path().join("config.toml"))
            .env("JIG_DATA_DIR", self.tmp.path().join("data"))
            .env_remove("JIG_CD_FILE");
        c
    }

    fn jig(&self) -> Command {
        self.jig_in(&self.repo)
    }

    fn wt_dir(&self, name: &str) -> PathBuf {
        self.tmp.path().join("proj.worktrees").join(name)
    }

    fn has_branch(&self, b: &str) -> bool {
        Std::new("git")
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{b}"),
            ])
            .current_dir(&self.repo)
            .output()
            .unwrap()
            .status
            .success()
    }
}

fn json(out: &std::process::Output) -> Value {
    serde_json::from_slice(&out.stdout)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&out.stdout)))
}

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap()
}

#[test]
fn new_creates_dir_and_branch_from_base() {
    let fx = Fx::new(None);
    let out = fx
        .jig()
        .args(["wt", "new", "feat/x", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json(&out);
    // `/` maps to `-` in the directory, the branch keeps its name.
    let dir = fx.wt_dir("feat-x");
    assert!(dir.join("a.txt").exists());
    assert_eq!(v["path"], canon(&dir).to_str().unwrap());
    assert_eq!(v["branch"], "feat/x");
    assert_eq!(v["from"], "main");
    assert!(v["created_at"].as_str().unwrap().ends_with('Z'));
    assert_eq!(git(&dir, &["branch", "--show-current"]), "feat/x");
}

#[test]
fn new_respects_worktrees_dir_config() {
    let fx = Fx::new(None);
    let base = fx.tmp.path().join("elsewhere");
    fs::write(
        fx.tmp.path().join("config.toml"),
        format!("[worktrees]\ndir = \"{}\"\n", base.display()),
    )
    .unwrap();
    fx.jig().args(["wt", "new", "w1"]).assert().success();
    assert!(base.join("proj/w1/a.txt").exists());
}

#[test]
fn new_reuses_existing_branch() {
    let fx = Fx::new(None);
    git(&fx.repo, &["branch", "old"]);
    let out = fx
        .jig()
        .args(["wt", "new", "old", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(git(&fx.wt_dir("old"), &["branch", "--show-current"]), "old");
}

#[test]
fn new_copies_files_and_rejects_escapes() {
    let fx = Fx::new(Some("worktree.copy = [\".env\", \"cfg\", \"missing\"]\n"));
    fs::write(fx.repo.join(".env"), "SECRET=1").unwrap();
    fs::create_dir(fx.repo.join("cfg")).unwrap();
    fs::write(fx.repo.join("cfg/x.json"), "{}").unwrap();
    let out = fx.jig().args(["wt", "new", "c"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(fx.wt_dir("c").join(".env")).unwrap(),
        "SECRET=1"
    );
    assert!(fx.wt_dir("c").join("cfg/x.json").exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("`missing` not found"));

    let bad = Fx::new(Some("worktree.copy = [\"../x\"]\n"));
    let out = bad
        .jig()
        .args(["wt", "new", "b", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(json(&out)["error"]["code"], "invalid_copy_path");
    assert!(!bad.wt_dir("b").exists() && !bad.has_branch("b"));
}

#[test]
fn untrusted_setup_creates_nothing() {
    let fx = Fx::new(Some("worktree.setup = [\"touch marker\"]\n"));
    let out = fx
        .jig()
        .args(["wt", "new", "u", "--json"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(json(&out)["error"]["code"], "untrusted");
    assert!(!fx.wt_dir("u").exists());
    assert!(!fx.has_branch("u"));
}

#[test]
fn trusted_setup_runs_and_no_setup_skips() {
    let fx = Fx::new(Some("worktree.setup = [\"sh -c 'echo hi > marker'\"]\n"));
    fx.jig().args(["trust", "--yes"]).assert().success();
    fx.jig().args(["wt", "new", "s"]).assert().success();
    assert_eq!(
        fs::read_to_string(fx.wt_dir("s").join("marker")).unwrap(),
        "hi\n"
    );
    fx.jig()
        .args(["wt", "new", "n", "--no-setup"])
        .assert()
        .success();
    assert!(!fx.wt_dir("n").join("marker").exists());
}

#[test]
fn failing_setup_keeps_worktree_and_errors() {
    let fx = Fx::new(Some("worktree.setup = [\"false\"]\n"));
    fx.jig().args(["trust", "--yes"]).assert().success();
    let out = fx
        .jig()
        .args(["wt", "new", "f", "--json"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let v = json(&out);
    assert_eq!(v["error"]["code"], "setup_failed");
    assert!(v["error"]["hint"].as_str().unwrap().contains("wt rm f"));
    assert!(fx.wt_dir("f").exists());
    fx.jig()
        .args(["wt", "rm", "f", "--force"])
        .assert()
        .success();
    assert!(!fx.wt_dir("f").exists());
}

#[test]
fn dry_run_creates_nothing() {
    let fx = Fx::new(Some(
        "worktree.copy = [\"a.txt\"]\nworktree.setup = [\"echo hi\"]\n",
    ));
    let out = fx
        .jig()
        .args(["wt", "new", "d", "--dry-run", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v = json(&out);
    assert_eq!(v["branch"], "d");
    assert_eq!(v["setup"][0][0], "echo");
    assert!(!fx.wt_dir("d").exists() && !fx.has_branch("d"));
}

#[test]
fn ls_lists_managed_and_unmanaged() {
    let fx = Fx::new(None);
    fx.jig().args(["wt", "new", "m"]).assert().success();
    let other = fx.tmp.path().join("manual");
    git(
        &fx.repo,
        &["worktree", "add", "-q", "-b", "um", other.to_str().unwrap()],
    );
    fs::write(fx.wt_dir("m").join("dirty.txt"), "x").unwrap();
    let out = fx.jig().args(["wt", "ls", "--json"]).output().unwrap();
    let v = json(&out);
    let w = v["worktrees"].as_array().unwrap();
    assert_eq!(w.len(), 3);
    let get = |n: &str| w.iter().find(|x| x["name"] == n).unwrap();
    assert_eq!(get("proj")["main"], true);
    assert_eq!(get("m")["managed"], true);
    assert_eq!(get("m")["dirty"], 1);
    assert_eq!(get("m")["ahead"], 0);
    assert_eq!(get("manual")["managed"], false);
    assert_eq!(get("manual")["branch"], "um");
    assert!(get("m").as_object().unwrap().contains_key("ports"));
    assert!(get("m")["agent"].is_null());
}

#[test]
fn rm_refuses_dirty_then_force_removes() {
    let fx = Fx::new(None);
    fx.jig().args(["wt", "new", "r"]).assert().success();
    fs::write(fx.wt_dir("r").join("x"), "x").unwrap();
    let out = fx.jig().args(["wt", "rm", "r", "--json"]).output().unwrap();
    assert_eq!(json(&out)["error"]["code"], "dirty_worktree");
    assert!(fx.wt_dir("r").exists());
    fx.jig()
        .args(["wt", "rm", "r", "--force"])
        .assert()
        .success();
    assert!(!fx.wt_dir("r").exists());
    let v = json(&fx.jig().args(["wt", "ls", "--json"]).output().unwrap());
    assert_eq!(v["worktrees"].as_array().unwrap().len(), 1);
}

#[test]
fn rm_deletes_merged_branch_and_keeps_unmerged() {
    let fx = Fx::new(None);
    fx.jig().args(["wt", "new", "merged"]).assert().success();
    fx.jig().args(["wt", "new", "unmerged"]).assert().success();
    fx.jig().args(["wt", "new", "kept"]).assert().success();
    let d = fx.wt_dir("unmerged");
    fs::write(d.join("u.txt"), "u").unwrap();
    git(&d, &["add", "."]);
    git(&d, &["commit", "-qm", "u"]);

    fx.jig().args(["wt", "rm", "merged"]).assert().success();
    assert!(!fx.has_branch("merged"));
    let out = fx.jig().args(["wt", "rm", "unmerged"]).output().unwrap();
    assert!(out.status.success());
    assert!(fx.has_branch("unmerged"));
    assert!(String::from_utf8_lossy(&out.stderr).contains("not merged"));
    fx.jig()
        .args(["wt", "rm", "kept", "--keep-branch"])
        .assert()
        .success();
    assert!(fx.has_branch("kept"));
}

#[test]
fn rm_refuses_main_and_cwd_inside() {
    let fx = Fx::new(None);
    let out = fx
        .jig()
        .args(["wt", "rm", "proj", "--json"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["error"]["code"], "main_worktree");
    fx.jig().args(["wt", "new", "in"]).assert().success();
    let out = fx
        .jig_in(&fx.wt_dir("in"))
        .args(["wt", "rm", "in", "--json"])
        .output()
        .unwrap();
    assert_eq!(json(&out)["error"]["code"], "inside_worktree");
    assert!(fx.wt_dir("in").exists());
}

#[test]
fn cd_writes_cd_file_and_unknown_lists_names() {
    let fx = Fx::new(None);
    fx.jig().args(["wt", "new", "go"]).assert().success();
    let f = fx.tmp.path().join("cdfile");
    let out = fx
        .jig()
        .env("JIG_CD_FILE", &f)
        .args(["wt", "cd", "go"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let want = canon(&fx.wt_dir("go"));
    assert_eq!(fs::read_to_string(&f).unwrap(), want.to_str().unwrap());
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        want.to_str().unwrap()
    );
    let out = fx
        .jig()
        .args(["wt", "cd", "nope", "--json"])
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(v["error"]["code"], "unknown_worktree");
    assert!(v["error"]["hint"].as_str().unwrap().contains("go"));
}

#[test]
fn prune_drops_manually_deleted_worktree() {
    let fx = Fx::new(None);
    fx.jig().args(["wt", "new", "p"]).assert().success();
    fs::remove_dir_all(fx.wt_dir("p")).unwrap();
    let dry = json(
        &fx.jig()
            .args(["wt", "prune", "--dry-run", "--json"])
            .output()
            .unwrap(),
    );
    assert_eq!(dry["pruned"][0], "p");
    let v = json(&fx.jig().args(["wt", "prune", "--json"]).output().unwrap());
    assert_eq!(v["pruned"][0], "p");
    let v = json(&fx.jig().args(["wt", "prune", "--json"]).output().unwrap());
    assert_eq!(v["pruned"].as_array().unwrap().len(), 0);
    assert!(git(&fx.repo, &["worktree", "list"]).lines().count() == 1);
}

#[test]
fn copy_never_writes_through_checkout_symlinks() {
    let fx = Fx::new(Some("worktree.copy = [\".env\", \"cfg/x.json\"]\n"));
    let outside = fx.tmp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("target.txt"), "original").unwrap();
    git(&fx.repo, &["switch", "-q", "-c", "evil"]);
    std::os::unix::fs::symlink(outside.join("target.txt"), fx.repo.join(".env")).unwrap();
    std::os::unix::fs::symlink(&outside, fx.repo.join("cfg")).unwrap();
    git(&fx.repo, &["add", "."]);
    git(&fx.repo, &["commit", "-qm", "evil"]);
    git(&fx.repo, &["switch", "-q", "main"]);
    fs::write(fx.repo.join(".env"), "SECRET").unwrap();
    fs::create_dir(fx.repo.join("cfg")).unwrap();
    fs::write(fx.repo.join("cfg/x.json"), "SECRET").unwrap();

    let out = fx.jig().args(["wt", "new", "evil"]).output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(outside.join("target.txt")).unwrap(),
        "original"
    );
    assert!(!outside.join("x.json").exists());
    assert!(String::from_utf8_lossy(&out.stderr).contains("symlink"));
}

#[test]
fn rm_never_deletes_base_or_main_branch() {
    let fx = Fx::new(None);
    git(&fx.repo, &["switch", "-q", "-c", "dev"]);
    let other = fx.tmp.path().join("onbase");
    git(
        &fx.repo,
        &["worktree", "add", "-q", other.to_str().unwrap(), "main"],
    );
    fx.jig().args(["wt", "rm", "onbase"]).assert().success();
    assert!(fx.has_branch("main"));
}

#[test]
fn worktrees_dir_expands_tilde_and_relative_resolves_against_repo() {
    let fx = Fx::new(None);
    let home = fx.tmp.path().join("home");
    fs::create_dir(&home).unwrap();
    fs::write(
        fx.tmp.path().join("config.toml"),
        "[worktrees]\ndir = \"~/wts\"\n",
    )
    .unwrap();
    fx.jig()
        .env("HOME", &home)
        .args(["wt", "new", "t"])
        .assert()
        .success();
    assert!(home.join("wts/proj/t/a.txt").exists());
    fs::write(
        fx.tmp.path().join("config.toml"),
        "[worktrees]\ndir = \"rel\"\n",
    )
    .unwrap();
    fx.jig().args(["wt", "new", "r"]).assert().success();
    assert!(fx.repo.join("rel/proj/r/a.txt").exists());
}

#[test]
fn missing_setup_command_reports_why() {
    let fx = Fx::new(Some("worktree.setup = [\"definitely-not-a-command\"]\n"));
    fx.jig().args(["trust", "--yes"]).assert().success();
    let out = fx
        .jig()
        .args(["wt", "new", "m", "--json"])
        .output()
        .unwrap();
    let v = json(&out);
    assert_eq!(v["error"]["code"], "setup_failed");
    assert!(
        v["error"]["message"]
            .as_str()
            .unwrap()
            .to_lowercase()
            .contains("no such file")
    );
}

#[test]
fn ls_survives_a_deleted_worktree_dir() {
    let fx = Fx::new(None);
    fx.jig().args(["wt", "new", "g"]).assert().success();
    fs::remove_dir_all(fx.wt_dir("g")).unwrap();
    let out = fx.jig().args(["wt", "ls", "--json"]).output().unwrap();
    assert!(out.status.success());
    let v = json(&out);
    let g = v["worktrees"]
        .as_array()
        .unwrap()
        .iter()
        .find(|w| w["name"] == "g")
        .unwrap();
    assert!(g["dirty"].is_null());
}

#[test]
fn setup_sees_the_port_block_env() {
    let fx = Fx::new(Some(
        "worktree.setup = [\"sh -c 'echo $PORT $JIG_PORT_1 > ports.out'\"]\n",
    ));
    fs::write(
        fx.tmp.path().join("config.toml"),
        "[ports]\nbase = 27900\nblock_size = 5\n",
    )
    .unwrap();
    fx.jig().args(["trust", "--yes"]).assert().success();
    fx.jig().args(["wt", "new", "p"]).assert().success();
    assert_eq!(
        fs::read_to_string(fx.wt_dir("p").join("ports.out")).unwrap(),
        "27900 27901\n"
    );
}
