//! Where jig keeps its files, and how a working directory maps to a project.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

use crate::brand;
use crate::util::git;

fn env_path(name: &str) -> Option<PathBuf> {
    std::env::var_os(format!("{}{name}", brand::ENV_PREFIX)).map(PathBuf::from)
}

fn home() -> Result<PathBuf> {
    dirs::home_dir().ok_or_else(|| anyhow!("can't find your home directory"))
}

/// `$JIG_CONFIG`, else `~/.config/jig/config.toml` on every OS.
pub fn config_file() -> Result<PathBuf> {
    match env_path("CONFIG") {
        Some(p) => Ok(p),
        None => Ok(home()?.join(".config").join(brand::DIR).join("config.toml")),
    }
}

/// `$JIG_STATE_DIR`, else `~/.local/state/jig`.
pub fn state_dir() -> Result<PathBuf> {
    match env_path("STATE_DIR") {
        Some(p) => Ok(p),
        None => Ok(home()?.join(".local/state").join(brand::DIR)),
    }
}

/// `$JIG_DATA_DIR`, else `~/.local/share/jig`.
pub fn data_dir() -> Result<PathBuf> {
    match env_path("DATA_DIR") {
        Some(p) => Ok(p),
        None => Ok(home()?.join(".local/share").join(brand::DIR)),
    }
}

pub fn plugins_dir() -> Result<PathBuf> {
    Ok(data_dir()?.join("plugins"))
}

/// The config file from before the rename, if one exists. `$JIG_LEGACY_CONFIG` overrides the search.
pub fn legacy_config_file() -> Option<PathBuf> {
    if let Some(p) = env_path("LEGACY_CONFIG") {
        return Some(p);
    }
    // "thunk" is the pre-rename name of this tool; it is only ever spelled out here.
    let old = Path::new("thunk").join("config.toml");
    [
        dirs::config_dir().map(|d| d.join(&old)),
        dirs::home_dir().map(|d| d.join(".config").join(&old)),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.is_file())
}

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

#[derive(Debug, Clone)]
pub struct Project {
    pub root: PathBuf,
    pub git_root: Option<PathBuf>,
    /// The shared `.git` directory, identical across worktrees of one repo.
    pub common_dir: Option<PathBuf>,
    pub config: Option<PathBuf>,
}

impl Project {
    /// Identity used for trust decisions: the same for every worktree of a repo.
    pub fn trust_key(&self) -> String {
        let p = self.common_dir.as_ref().unwrap_or(&self.root);
        canon(p).to_string_lossy().into_owned()
    }
}

/// Find the project for `cwd`: the nearest project file up to the git root (outside git: up to
/// $HOME), else the git root, else `cwd`.
pub fn project(cwd: &Path) -> Result<Project> {
    let cwd = cwd
        .canonicalize()
        .with_context(|| format!("resolving {}", cwd.display()))?;
    let git_root = git(&["rev-parse", "--show-toplevel"], &cwd)
        .ok()
        .map(|s| canon(Path::new(&s)));
    let common_dir = git(&["rev-parse", "--git-common-dir"], &cwd)
        .ok()
        .map(|s| canon(&cwd.join(s)));
    // Outside git the walk never leaves $HOME (and stays in cwd when cwd isn't under it), so a
    // stray jig.toml in a shared parent like /tmp can't configure your directories.
    let home = dirs::home_dir().map(|h| canon(&h));
    let config = cwd
        .ancestors()
        .take_while(|d| {
            *d == cwd.as_path()
                || git_root.is_some()
                || home.as_ref().is_some_and(|h| d.starts_with(h))
        })
        .map(|d| d.join(brand::PROJECT_FILE))
        .find(|f| f.is_file())
        .filter(|f| git_root.as_ref().is_none_or(|g| f.starts_with(g)));
    let root = match (&config, &git_root) {
        (Some(f), _) => f.parent().unwrap_or(&cwd).to_path_buf(),
        (None, Some(g)) => g.clone(),
        (None, None) => cwd,
    };
    Ok(Project {
        root,
        git_root,
        common_dir,
        config,
    })
}
