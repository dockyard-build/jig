//! Git worktrees: where they live, creating them (copy + setup), listing and removing them,
//! and the registry of the ones jig made. Agents call these functions directly.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::config::Config;
use crate::detect::{self, StackKind};
use crate::git;
use crate::output::{Ctx, JigError};
use crate::paths::Project;
use crate::ports::{self, Block};
use crate::util::git as run_git;
use crate::{brand, state, trust};

const STORE: &str = "worktrees";

/// trust_key -> name -> record.
type Registry = BTreeMap<String, BTreeMap<String, WorktreeRecord>>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WorktreeRecord {
    pub path: PathBuf,
    pub branch: String,
    /// RFC 3339, UTC.
    pub created_at: String,
    pub from: String,
    /// Fields added by later features (ports, agents); kept untouched here.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Serialize)]
pub struct WorktreeInfo {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    /// None when the status couldn't be read (e.g. the directory is gone).
    pub dirty: Option<usize>,
    pub ahead: Option<u32>,
    pub behind: Option<u32>,
    pub managed: bool,
    pub main: bool,
    /// Filled in by the ports feature.
    pub ports: Option<Block>,
    /// Filled in by the agents feature.
    pub agent: Option<Value>,
}

/// What `create` will do, for `--dry-run` and for doing it.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    pub name: String,
    pub dir: PathBuf,
    pub branch: String,
    pub branch_exists: bool,
    pub from: String,
    pub copies: Vec<String>,
    pub setup: Vec<Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Removed {
    pub name: String,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub branch_deleted: bool,
}

pub(crate) fn main_root(project: &Project) -> PathBuf {
    project
        .common_dir
        .as_deref()
        .filter(|c| c.file_name().is_some_and(|n| n == ".git"))
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .or_else(|| project.git_root.clone())
        .unwrap_or_else(|| project.root.clone())
}

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

/// The directory a worktree called `name` lives in.
pub fn path_for(cfg: &Config, project: &Project, name: &str) -> PathBuf {
    let root = main_root(project);
    let repo = root
        .file_name()
        .map_or_else(|| "repo".into(), |n| n.to_string_lossy().into_owned());
    let seg = name.replace('/', "-");
    match cfg.get_str("worktrees.dir") {
        Some(d) => root.join(expand_tilde(&d)).join(&repo).join(seg), // an absolute dir replaces root
        None => root
            .parent()
            .unwrap_or(&root)
            .join(format!("{repo}.worktrees"))
            .join(seg),
    }
}

pub fn expand_tilde(p: &str) -> PathBuf {
    match (p.strip_prefix('~'), dirs::home_dir()) {
        (Some(""), Some(h)) => h,
        (Some(rest), Some(h)) if rest.starts_with('/') => h.join(&rest[1..]),
        _ => PathBuf::from(p),
    }
}

fn invalid(code: &'static str, msg: String) -> anyhow::Error {
    JigError::new(code, msg).into()
}

fn validate_name(root: &Path, name: &str) -> Result<()> {
    if name.starts_with('-')
        || name.contains("@{")
        || name.replace('/', "-").trim_matches('.').is_empty()
        || !git::git_ok(root, &["check-ref-format", "--branch", name])?
    {
        return Err(JigError::new(
            "invalid_branch_name",
            format!("`{name}` is not a valid worktree name"),
        )
        .with_hint("avoid spaces, `..`, `~`, `^`, `:` and a leading `-`")
        .into());
    }
    Ok(())
}

fn string_list(t: &toml::Table, key: &str) -> Result<Vec<String>> {
    let Some(w) = t.get("worktree").and_then(|w| w.as_table()) else {
        return Ok(vec![]);
    };
    match w.get(key) {
        None => Ok(vec![]),
        Some(toml::Value::String(s)) => Ok(vec![s.clone()]),
        Some(toml::Value::Array(a)) => a
            .iter()
            .map(|v| {
                v.as_str().map(String::from).ok_or_else(|| {
                    invalid("invalid_config", format!("worktree.{key} must be strings"))
                })
            })
            .collect(),
        Some(_) => Err(invalid(
            "invalid_config",
            format!("worktree.{key} must be a list of strings"),
        )),
    }
}

/// A copy entry must stay inside the repo: relative, no `..`, and no symlink out.
fn check_copy(root: &Path, entry: &str) -> Result<()> {
    let p = Path::new(entry);
    if entry.is_empty() || !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err(invalid(
            "invalid_copy_path",
            format!(
                "worktree.copy entry `{entry}` must be a path inside the repo (no `..`, not absolute)"
            ),
        ));
    }
    if let Ok(real) = root.join(p).canonicalize()
        && !real.starts_with(canon(root))
    {
        return Err(invalid(
            "invalid_copy_path",
            format!("worktree.copy entry `{entry}` points outside the repo"),
        ));
    }
    Ok(())
}

pub fn detected_install(dir: &Path) -> Option<Vec<String>> {
    let stack = detect::detect(dir).ok()?;
    match (stack.kind, stack.package_manager) {
        (StackKind::Node, Some(pm)) => Some(vec![pm, "install".into()]),
        (StackKind::Rust, _) => Some(vec!["cargo".into(), "fetch".into()]),
        _ => None,
    }
}

/// Validate everything and work out what `create` would do. Touches nothing.
pub fn plan(
    project: &Project,
    cfg: &Config,
    name: &str,
    from: Option<&str>,
    setup: bool,
) -> Result<Plan> {
    let root = main_root(project);
    validate_name(&root, name)?;
    if from.is_some_and(|f| f.starts_with('-')) {
        return Err(JigError::new("usage", "--from must be a ref, not an option").into());
    }
    let dir = path_for(cfg, project, name);
    if dir.exists() {
        return Err(JigError::new(
            "worktree_exists",
            format!("{} already exists", dir.display()),
        )
        .with_hint(format!(
            "`{} wt cd {name}` or pick another name",
            brand::BIN
        ))
        .into());
    }
    let branch_exists = git::git_ok(
        &root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )?;
    let from = match (branch_exists, from) {
        (true, Some(_)) => {
            eprintln!("warning: branch `{name}` exists, ignoring --from");
            name.to_string()
        }
        (true, None) => name.to_string(),
        (false, Some(f)) => f.to_string(),
        (false, None) => git::base_branch(&root)?,
    };
    let t = trust::load_toml(project)?;
    let copies = string_list(&t, "copy")?;
    for c in &copies {
        check_copy(&root, c)?;
    }
    let configured = string_list(&t, "setup")?;
    let mut cmds = Vec::new();
    if setup {
        for c in &configured {
            let argv = shlex::split(c).filter(|a| !a.is_empty()).ok_or_else(|| {
                invalid("invalid_config", format!("can't parse setup command `{c}`"))
            })?;
            cmds.push(argv);
        }
        if configured.is_empty() {
            cmds.extend(detected_install(&root));
        }
    }
    Ok(Plan {
        name: name.to_string(),
        dir,
        branch: name.to_string(),
        branch_exists,
        from,
        copies,
        setup: cmds,
    })
}

pub fn create(
    ctx: &Ctx,
    project: &Project,
    name: &str,
    from: Option<&str>,
) -> Result<WorktreeRecord> {
    create_with(ctx, project, name, from, true)
}

/// `setup = false` skips both configured and detected setup.
pub fn create_with(
    ctx: &Ctx,
    project: &Project,
    name: &str,
    from: Option<&str>,
    setup: bool,
) -> Result<WorktreeRecord> {
    let cfg = Config::load(project)?;
    let p = plan(project, &cfg, name, from, setup)?;
    let root = main_root(project);
    let t = trust::load_toml(project)?;
    let configured = setup && !string_list(&t, "setup")?.is_empty();
    // Trust is decided before anything is created.
    if configured {
        trust::require(ctx, project)?;
    }

    let dir = p.dir.to_string_lossy().into_owned();
    let args: Vec<&str> = if p.branch_exists {
        vec!["worktree", "add", &dir, name]
    } else {
        vec!["worktree", "add", "-b", name, &dir, &p.from]
    };
    run_git(&args, &root)?;

    let rec = WorktreeRecord {
        path: canon(&p.dir),
        branch: p.branch.clone(),
        created_at: now_rfc3339(),
        from: p.from.clone(),
        extra: Map::new(),
    };
    state::update(STORE, |m: &mut Registry| {
        m.entry(project.trust_key())
            .or_default()
            .insert(name.to_string(), rec.clone());
        Ok(())
    })?;

    // Allocated before setup so setup commands see PORT / JIG_PORT_*.
    let port_env = ports::env(&ports::block_for(project, name)?);
    for c in &p.copies {
        copy_entry(&root, &p.dir, c)?;
    }
    // Detection runs against the new checkout so lockfiles from the branch count.
    let cmds = if setup && !configured {
        detected_install(&p.dir).into_iter().collect()
    } else {
        p.setup
    };
    for argv in &cmds {
        run_setup(ctx, &p.dir, name, argv, &port_env)?;
    }
    Ok(rec)
}

fn run_setup(
    ctx: &Ctx,
    dir: &Path,
    name: &str,
    argv: &[String],
    env: &[(String, String)],
) -> Result<()> {
    eprintln!("$ {}", shlex::try_join(argv.iter().map(String::as_str))?);
    let mut cmd = Command::new(&argv[0]);
    // Non-interactive: our stdin may be a protocol channel (`jig mcp`), never the child's.
    if !ctx.interactive {
        cmd.stdin(Stdio::null());
    }
    let why = match cmd
        .args(&argv[1..])
        .current_dir(dir)
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdout(stderr_stdio())
        .status()
    {
        Ok(s) if s.success() => return Ok(()),
        Ok(s) => s.to_string(),
        Err(e) => e.to_string(),
    };
    Err(JigError::new(
        "setup_failed",
        format!("setup command `{}` failed: {why}", argv.join(" ")),
    )
    .with_hint(format!(
        "the worktree was kept at {}; fix it and re-run setup there, or discard it with `{} wt rm {name} --force`",
        dir.display(),
        brand::BIN
    ))
    .into())
}

/// Child stdout goes to our stderr so stdout stays clean for the path / JSON.
fn stderr_stdio() -> Stdio {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        if let Ok(fd) = std::io::stderr().as_fd().try_clone_to_owned() {
            return Stdio::from(fd);
        }
    }
    Stdio::null()
}

fn copy_entry(root: &Path, dir: &Path, entry: &str) -> Result<()> {
    let (src, dst) = (root.join(entry), dir.join(entry));
    if src.symlink_metadata().is_err() {
        eprintln!("warning: worktree.copy: `{entry}` not found, skipping");
        return Ok(());
    }
    // The checkout may come from an untrusted branch: never write through its symlinks.
    let mut cur = dir.to_path_buf();
    for c in Path::new(entry)
        .parent()
        .into_iter()
        .flat_map(Path::components)
    {
        cur.push(c);
        if cur
            .symlink_metadata()
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            eprintln!(
                "warning: worktree.copy: `{entry}` is behind a symlink in the checkout, skipping"
            );
            return Ok(());
        }
    }
    copy_tree(&src, &dst).with_context(|| format!("copying {entry}"))
}

/// Copy a file or directory tree; symlinks are skipped rather than followed.
fn copy_tree(src: &Path, dst: &Path) -> Result<()> {
    let ft = src.symlink_metadata()?.file_type();
    if dst
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        eprintln!("warning: not writing through symlink {}", dst.display());
    } else if ft.is_symlink() {
        eprintln!("warning: skipping symlink {}", src.display());
    } else if ft.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_tree(&e.path(), &dst.join(e.file_name()))?;
        }
    } else {
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::copy(src, dst)?;
    }
    Ok(())
}

fn registry(project: &Project) -> Result<BTreeMap<String, WorktreeRecord>> {
    let mut r: Registry = state::read(STORE)?;
    Ok(r.remove(&project.trust_key()).unwrap_or_default())
}

/// Every registered worktree of every project: (trust key, name, path).
pub fn all_entries() -> Result<Vec<(String, String, PathBuf)>> {
    let r: Registry = state::read(STORE)?;
    Ok(r.into_iter()
        .flat_map(|(k, m)| m.into_iter().map(move |(n, w)| (k.clone(), n, w.path)))
        .collect())
}

/// Drop one registry entry (`sys clean`); the directory is not touched.
pub fn forget(trust_key: &str, name: &str) -> Result<()> {
    state::update(STORE, |m: &mut Registry| {
        if let Some(r) = m.get_mut(trust_key) {
            r.remove(name);
        }
        Ok(())
    })
}

pub fn list(project: &Project) -> Result<Vec<WorktreeInfo>> {
    let root = main_root(project);
    let reg = registry(project)?;
    let by_path: BTreeMap<PathBuf, &String> =
        reg.iter().map(|(n, r)| (canon(&r.path), n)).collect();
    let base = git::base_branch(&root).ok();
    let blocks = ports::blocks(project).unwrap_or_else(|e| {
        eprintln!("warning: port blocks: {e:#}");
        Vec::new()
    });
    let agents = crate::agents::all(project).unwrap_or_default();
    let mut out = Vec::new();
    for (i, w) in git::worktree_list(&root)?.into_iter().enumerate() {
        let path = canon(&w.path);
        let managed = by_path.get(&path);
        let name = managed.map_or_else(
            || {
                path.file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned())
            },
            |n| (*n).clone(),
        );
        let exists = path.exists();
        let (ahead, behind) = match (&w.branch, &base) {
            (Some(b), Some(base)) if exists => git::ahead_behind(&root, b, base)
                .unwrap_or_else(|e| {
                    eprintln!("warning: {}: {e:#}", path.display());
                    None
                })
                .unzip(),
            _ => (None, None),
        };
        let port_key = if i == 0 {
            ".".to_string()
        } else {
            name.clone()
        };
        let agent = crate::agents::by_worktree(&agents, &path)
            .map(|(n, r)| serde_json::json!({ "name": n, "agent": r.agent, "mode": r.mode }));
        out.push(WorktreeInfo {
            name,
            dirty: if exists {
                git::changes(&path)
                    .map_err(|e| eprintln!("warning: {}: {e:#}", path.display()))
                    .ok()
                    .map(|c| c.len())
            } else {
                None
            },
            path,
            branch: w.branch,
            ahead,
            behind,
            managed: managed.is_some(),
            main: i == 0,
            ports: blocks.iter().find(|(n, _)| *n == port_key).map(|(_, b)| *b),
            agent,
        });
    }
    Ok(out)
}

/// The worktree called `name` (its registry name or its directory name).
pub fn find(project: &Project, name: &str) -> Result<WorktreeInfo> {
    let all = list(project)?;
    let hit = all.iter().position(|w| {
        w.name == name
            || w.path
                .file_name()
                .is_some_and(|n| n.to_string_lossy() == name)
    });
    match hit {
        Some(i) => Ok(all.into_iter().nth(i).expect("index from position")),
        None => Err(
            JigError::new("unknown_worktree", format!("no worktree called `{name}`"))
                .with_hint(format!(
                    "worktrees: {}",
                    all.iter()
                        .map(|w| w.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ))
                .into(),
        ),
    }
}

pub fn remove(ctx: &Ctx, project: &Project, name: &str, force: bool) -> Result<()> {
    remove_with(ctx, project, name, force, false, false).map(|_| ())
}

pub fn remove_with(
    _ctx: &Ctx,
    project: &Project,
    name: &str,
    force: bool,
    keep_branch: bool,
    dry_run: bool,
) -> Result<Removed> {
    let root = main_root(project);
    let w = find(project, name)?;
    if w.main {
        return Err(JigError::new("main_worktree", "can't remove the main worktree").into());
    }
    if std::env::current_dir().is_ok_and(|c| canon(&c).starts_with(&w.path)) {
        return Err(JigError::new(
            "inside_worktree",
            format!("you are inside {}", w.path.display()),
        )
        .with_hint("cd out of the worktree first")
        .into());
    }
    let dirty = w.dirty.unwrap_or(0);
    if dirty > 0 && !force {
        return Err(JigError::new(
            "dirty_worktree",
            format!("{} has {} uncommitted change(s)", w.name, dirty),
        )
        .with_hint("commit or stash them, or pass --force to discard them")
        .into());
    }
    let mut out = Removed {
        name: w.name.clone(),
        path: w.path.clone(),
        branch: w.branch.clone(),
        branch_deleted: false,
    };
    let base = git::base_branch(&root)?;
    // Never delete the base branch or whatever the main worktree has checked out.
    let main_branch = git::worktree_list(&root)?
        .into_iter()
        .next()
        .and_then(|m| m.branch);
    let merged = match &w.branch {
        Some(b) if *b == base || Some(b) == main_branch.as_ref() => false,
        Some(b) => git::is_merged(&root, b, &base)?,
        None => false,
    };
    if dry_run {
        out.branch_deleted = merged && !keep_branch;
        return Ok(out);
    }
    let path = w.path.to_string_lossy().into_owned();
    let mut args = vec!["worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(&path);
    run_git(&args, &root)?;

    if let Some(b) = &w.branch
        && !keep_branch
    {
        if merged {
            // -d, never -D: git re-checks that the branch is merged.
            match run_git(&["branch", "-d", b], &root) {
                Ok(_) => out.branch_deleted = true,
                Err(e) => eprintln!("kept branch {b}: {e:#}"),
            }
        } else {
            eprintln!("kept branch {b}: the base/main branch or not merged into {base}");
        }
    }
    state::update(STORE, |m: &mut Registry| {
        if let Some(r) = m.get_mut(&project.trust_key()) {
            r.retain(|_, rec| canon(&rec.path) != w.path);
        }
        Ok(())
    })?;
    if let Err(e) = ports::release(project, &w.name) {
        eprintln!("warning: couldn't release port block: {e:#}");
    }
    Ok(out)
}

/// Drop registry entries whose directory is gone and let git forget them too.
pub fn prune(project: &Project, dry_run: bool) -> Result<Vec<String>> {
    let gone: Vec<String> = registry(project)?
        .into_iter()
        .filter(|(_, r)| !r.path.exists())
        .map(|(n, _)| n)
        .collect();
    if !dry_run {
        run_git(&["worktree", "prune"], &main_root(project))?;
        state::update(STORE, |m: &mut Registry| {
            if let Some(r) = m.get_mut(&project.trust_key()) {
                r.retain(|n, _| !gone.contains(n));
            }
            Ok(())
        })?;
        for n in &gone {
            ports::release(project, n)?;
        }
    }
    Ok(gone)
}

pub(crate) fn now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    rfc3339(secs)
}

/// Civil-from-days (Howard Hinnant's algorithm), UTC.
fn rfc3339(secs: i64) -> String {
    let (days, rem) = (secs.div_euclid(86400), secs.rem_euclid(86400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_rfc3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(rfc3339(1_709_164_800), "2024-02-29T00:00:00Z");
    }

    #[test]
    fn copy_paths_stay_inside() {
        let d = tempfile::tempdir().unwrap();
        assert!(check_copy(d.path(), ".env").is_ok());
        assert!(check_copy(d.path(), "a/b").is_ok());
        assert!(check_copy(d.path(), "../x").is_err());
        assert!(check_copy(d.path(), "/etc/passwd").is_err());
        assert!(check_copy(d.path(), "").is_err());
    }
}
