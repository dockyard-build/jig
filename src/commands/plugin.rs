//! `jig plugin`: list, install, remove and update plugins.

use std::io::BufRead;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::{Deserialize, Serialize};

use crate::brand;
use crate::output::{Ctx, JigError, emit};
use crate::paths::plugins_dir;
use crate::plugins;
use crate::util::{git, run_cmd};

#[derive(Subcommand)]
pub enum Action {
    /// List installed and discovered plugins
    Ls,
    /// Install a plugin from a git URL, gh:owner/repo, or a local directory
    Install {
        /// Git URL, `gh:owner/repo` or a path to a directory with a plugin.toml
        source: String,
    },
    /// Remove an installed plugin and its binaries
    Rm {
        /// Plugin name
        name: String,
    },
    /// Pull and rebuild git-installed plugins (all of them when no name is given)
    Update {
        /// Plugin name
        name: Option<String>,
    },
}

/// The `plugin.toml` in a plugin's source directory.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct Manifest {
    pub name: String,
    pub version: Option<String>,
    #[serde(default = "one")]
    pub protocol: u32,
    pub about: Option<String>,
    /// Build command as argv (no shell), run in the plugin's source dir.
    #[serde(default)]
    pub build: Vec<String>,
    /// Paths (relative to the source dir) of the executables to link.
    #[serde(default)]
    pub bin: Vec<String>,
    #[serde(default)]
    pub provides: Vec<String>,
}

fn one() -> u32 {
    1
}

const MANIFEST: &str = "plugin.toml";

impl Manifest {
    fn read(dir: &Path) -> Result<Manifest> {
        let p = dir.join(MANIFEST);
        let text =
            std::fs::read_to_string(&p).with_context(|| format!("reading {}", p.display()))?;
        let m: Manifest =
            toml::from_str(&text).with_context(|| format!("parsing {}", p.display()))?;
        if m.name.is_empty()
            || !m
                .name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!(
                "plugin name `{}` must be letters, digits, `-` or `_`",
                m.name
            );
        }
        if m.protocol != 1 {
            bail!(
                "plugin `{}` needs protocol {}, this jig speaks 1",
                m.name,
                m.protocol
            );
        }
        for b in &m.bin {
            let path = Path::new(b);
            if path.is_absolute()
                || path
                    .components()
                    .any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))
            {
                bail!("bin `{b}` must be a relative path inside the plugin's directory");
            }
            let file = path
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !file.starts_with(brand::PLUGIN_PREFIX) {
                bail!("bin `{b}` must be named `{}<name>`", brand::PLUGIN_PREFIX);
            }
        }
        Ok(m)
    }

    fn describe(&self) -> String {
        let build = if self.build.is_empty() {
            "(none)".to_string()
        } else {
            self.build.join(" ")
        };
        format!(
            "  build: {build}\n  bins:  {}",
            if self.bin.is_empty() {
                "(none)".into()
            } else {
                self.bin.join(", ")
            }
        )
    }
}

pub fn run(ctx: &Ctx, action: Action) -> Result<()> {
    match action {
        Action::Ls => ls(ctx),
        Action::Install { source } => install(ctx, &source),
        Action::Rm { name } => rm(ctx, &name),
        Action::Update { name } => update(ctx, name.as_deref()),
    }
}

fn ls(ctx: &Ctx) -> Result<()> {
    let list = plugins::discover_described();
    emit(ctx, &list, || {
        if list.is_empty() {
            return "No plugins found\n".into();
        }
        let w = list.iter().map(|p| p.name.len()).max().unwrap_or(0);
        list.iter()
            .map(|p| {
                format!(
                    "{:<w$}  {:<8}  {}  ({})\n",
                    p.name,
                    p.version.as_deref().unwrap_or("-"),
                    p.about.as_deref().unwrap_or(""),
                    p.path.display()
                )
            })
            .collect()
    })
}

/// Ask `Install plugin? [y/N]`; the manifest summary was already shown.
fn confirm(ctx: &Ctx, what: &str, input: &mut impl BufRead) -> Result<()> {
    if ctx.yes {
        return Ok(());
    }
    if !ctx.interactive {
        return Err(JigError::new(
            "confirmation_required",
            format!("{what} needs confirmation, pass --yes to approve"),
        )
        .into());
    }
    eprint!("{what}? [y/N] ");
    let mut line = String::new();
    input.read_line(&mut line)?;
    if !matches!(line.trim().to_lowercase().as_str(), "y" | "yes") {
        bail!("cancelled");
    }
    Ok(())
}

fn src_dir() -> Result<PathBuf> {
    Ok(plugins_dir()?.join("src"))
}

fn bin_dir() -> Result<PathBuf> {
    Ok(plugins_dir()?.join("bin"))
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (name, ty) = (e.file_name(), e.file_type()?);
        if name == ".git" || name == "target" || ty.is_symlink() {
            continue;
        }
        if ty.is_dir() {
            copy_dir(&e.path(), &to.join(&name))?;
        } else {
            std::fs::copy(e.path(), to.join(&name))?;
        }
    }
    Ok(())
}

fn git_url(source: &str) -> Option<String> {
    if let Some(rest) = source.strip_prefix("gh:") {
        return Some(format!("https://github.com/{rest}"));
    }
    (source.contains("://") || source.starts_with("git@")).then(|| source.to_string())
}

fn build(m: &Manifest, dir: &Path) -> Result<()> {
    let Some((prog, args)) = m.build.split_first() else {
        return Ok(());
    };
    // Build output goes to stderr so stdout stays clean for data.
    run_cmd(
        Command::new(prog)
            .args(args)
            .current_dir(dir)
            .stdout(Stdio::from(std::io::stderr())),
    )
    .with_context(|| format!("building plugin `{}`", m.name))
}

/// Link (unix) or copy (elsewhere) each bin into the plugin bin dir, after checking it resolves inside `dir`.
fn link_bins(m: &Manifest, dir: &Path) -> Result<Vec<PathBuf>> {
    let root = dir.canonicalize()?;
    let bins = bin_dir()?;
    std::fs::create_dir_all(&bins)?;
    let mut out = vec![];
    for b in &m.bin {
        let target = dir
            .join(b)
            .canonicalize()
            .with_context(|| format!("bin `{b}` was not produced"))?;
        if !target.starts_with(&root) {
            bail!("bin `{b}` must resolve inside the plugin's directory");
        }
        let link = bins.join(target.file_name().expect("file"));
        let _ = std::fs::remove_file(&link);
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link)?;
        #[cfg(not(unix))]
        std::fs::copy(&target, &link)?;
        out.push(link);
    }
    Ok(out)
}

fn install(ctx: &Ctx, source: &str) -> Result<()> {
    let src_root = src_dir()?;
    std::fs::create_dir_all(&src_root)?;
    let staging = src_root.join(format!(".staging-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let result = stage_and_install(ctx, source, &src_root, &staging);
    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn stage_and_install(ctx: &Ctx, source: &str, src_root: &Path, staging: &Path) -> Result<()> {
    if let Some(url) = git_url(source) {
        run_cmd(
            Command::new("git")
                .args(["clone", "--depth", "1", "--", &url])
                .arg(staging)
                .stdout(Stdio::from(std::io::stderr())),
        )?;
    } else {
        let p = Path::new(source);
        if !p.is_dir() {
            bail!("`{source}` is not a git URL, gh:owner/repo or a directory");
        }
        copy_dir(p, staging)?;
    }
    let m = Manifest::read(staging)?;
    let dest = src_root.join(&m.name);
    if dest.exists() {
        bail!(
            "plugin `{}` is already installed; use `{} plugin update {0}` or `rm` it first",
            m.name,
            brand::BIN
        );
    }
    eprintln!(
        "Install plugin `{}` {} from {source}:\n{}",
        m.name,
        m.version.as_deref().unwrap_or(""),
        m.describe()
    );
    confirm(
        ctx,
        "Run this build and install",
        &mut std::io::stdin().lock(),
    )?;
    std::fs::rename(staging, &dest)?;
    let done = build(&m, &dest).and_then(|()| link_bins(&m, &dest));
    let bins = match done {
        Ok(b) => b,
        Err(e) => {
            let _ = std::fs::remove_dir_all(&dest);
            return Err(e);
        }
    };
    emit(
        ctx,
        &serde_json::json!({ "installed": m.name, "bins": bins }),
        || format!("Installed `{}`\n", m.name),
    )
}

fn rm(ctx: &Ctx, name: &str) -> Result<()> {
    let dir = src_dir()?.join(name);
    if name.contains(['/', '\\']) || name.starts_with('.') || !dir.is_dir() {
        bail!("plugin `{name}` is not installed");
    }
    if let Ok(m) = Manifest::read(&dir) {
        for b in &m.bin {
            if let Some(f) = Path::new(b).file_name() {
                let _ = std::fs::remove_file(bin_dir()?.join(f));
            }
        }
    }
    std::fs::remove_dir_all(&dir)?;
    emit(ctx, &serde_json::json!({ "removed": name }), || {
        format!("Removed `{name}`\n")
    })
}

fn update(ctx: &Ctx, name: Option<&str>) -> Result<()> {
    let root = src_dir()?;
    let names: Vec<String> = match name {
        Some(n) => vec![n.to_string()],
        None => std::fs::read_dir(&root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.path().join(".git").exists())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect(),
    };
    let mut updated = vec![];
    for n in &names {
        let dir = root.join(n);
        if n.contains(['/', '\\']) || !dir.is_dir() {
            bail!("plugin `{n}` is not installed");
        }
        if !dir.join(".git").exists() {
            bail!("plugin `{n}` was not installed from git, reinstall it to update");
        }
        let before = Manifest::read(&dir)?;
        git(&["pull", "--ff-only"], &dir)?;
        let m = Manifest::read(&dir)?;
        if (m.build.as_slice(), m.bin.as_slice())
            != (before.build.as_slice(), before.bin.as_slice())
        {
            eprintln!("Plugin `{n}` changed its build or bins:\n{}", m.describe());
            confirm(ctx, "Run this build", &mut std::io::stdin().lock())?;
        }
        build(&m, &dir)?;
        link_bins(&m, &dir)?;
        updated.push(m.name);
    }
    emit(ctx, &serde_json::json!({ "updated": updated }), || {
        format!("Updated {} plugin(s)\n", updated.len())
    })
}
