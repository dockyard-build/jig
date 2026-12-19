//! `jig plugin`: list, install, remove and update plugins.

use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::{Deserialize, Serialize};

use crate::brand;
use crate::output::{self, Ctx, emit};
use crate::paths::plugins_dir;
use crate::plugins;
use crate::ui::{self, Paint};
use crate::util::{git, run_cmd};

#[derive(Subcommand)]
pub enum Action {
    /// List installed and discovered plugins
    Ls,
    /// Install a plugin from a git URL, gh:owner/repo, or a local directory
    Install {
        /// Git URL, `gh:owner/repo` or a path to a directory with a plugin.toml
        source: String,
        /// Fetch and show the manifest, install nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove an installed plugin and its binaries
    Rm {
        /// Plugin name
        name: String,
        /// Show what would be removed, remove nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Pull and rebuild git-installed plugins (all of them when no name is given)
    Update {
        /// Plugin name
        name: Option<String>,
        /// List the plugins that would be pulled and rebuilt, change nothing
        #[arg(long)]
        dry_run: bool,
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
                "plugin `{}` needs protocol {}, this {} speaks 1",
                m.name,
                m.protocol,
                brand::BIN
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

    fn describe(&self, p: Paint) -> String {
        let build = if self.build.is_empty() {
            "(none)".to_string()
        } else {
            self.build.join(" ")
        };
        let bins = if self.bin.is_empty() {
            "(none)".into()
        } else {
            self.bin.join(", ")
        };
        format!(
            "  {}\n  {}",
            p.row("build", 5, &build),
            p.row("bins", 5, &bins)
        )
    }
}

pub fn run(ctx: &Ctx, action: Action) -> Result<()> {
    match action {
        Action::Ls => ls(ctx),
        Action::Install { source, dry_run } => install(ctx, &source, dry_run),
        Action::Rm { name, dry_run } => rm(ctx, &name, dry_run),
        Action::Update { name, dry_run } => update(ctx, name.as_deref(), dry_run),
    }
}

fn ls(ctx: &Ctx) -> Result<()> {
    let list = plugins::discover_described();
    emit(ctx, &list, || {
        let p = Paint::out();
        if list.is_empty() {
            return format!("{}\n", p.dim("No plugins found"));
        }
        let rows: Vec<Vec<String>> = list
            .iter()
            .map(|x| {
                vec![
                    x.name.clone(),
                    x.version.clone().unwrap_or_else(|| "-".into()),
                    x.about.clone().unwrap_or_default(),
                    x.path.display().to_string(),
                ]
            })
            .collect();
        format!(
            "{}\n\n{}\n",
            p.title("plugins", &list.len().to_string()),
            ui::indent(&ui::table(p, &["name", "version", "about", "path"], &rows))
        )
    })
}

/// Ask `<what>? [y/N]` (the manifest summary was already shown); a no is `cancelled`.
fn confirm(ctx: &Ctx, what: &str) -> Result<()> {
    if !output::confirm(ctx, what)? {
        return Err(output::cancelled());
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

/// Is `link` a symlink into the plugin whose (canonical) source dir is `root`? The target is
/// resolved against the link's dir and canonicalised (its parent, if the target itself is gone).
fn links_into(link: &Path, root: &Path) -> bool {
    let Ok(t) = std::fs::read_link(link) else {
        return false;
    };
    let t = link.parent().map_or(t.clone(), |d| d.join(&t));
    let resolved = t.canonicalize().ok().or_else(|| {
        let parent = t.parent()?.canonicalize().ok()?;
        Some(parent.join(t.file_name()?))
    });
    resolved.is_some_and(|r| r.starts_with(root))
}

/// Link (unix) or copy (elsewhere) each bin into the plugin bin dir, after checking it resolves
/// inside `dir`. Never replaces a bin another plugin (or anything else) owns; on failure the
/// links this call created are removed again.
fn link_bins(m: &Manifest, dir: &Path) -> Result<Vec<PathBuf>> {
    let root = dir.canonicalize()?;
    let bins = bin_dir()?;
    std::fs::create_dir_all(&bins)?;
    let (mut out, mut created) = (vec![], vec![]);
    let result = (|| -> Result<()> {
        for b in &m.bin {
            let target = dir
                .join(b)
                .canonicalize()
                .with_context(|| format!("bin `{b}` was not produced"))?;
            if !target.starts_with(&root) {
                bail!("bin `{b}` must resolve inside the plugin's directory");
            }
            let link = bins.join(target.file_name().expect("file"));
            let exists = std::fs::symlink_metadata(&link).is_ok();
            // Limit: off unix bins are copies, so ownership can't be checked there.
            if exists && cfg!(unix) && !links_into(&link, &root) {
                bail!(
                    "{} already exists and doesn't belong to plugin `{}`",
                    link.display(),
                    m.name
                );
            }
            // Made at a temp name and renamed over, so a failure never leaves the bin missing.
            let tmp = bins.join(format!(
                ".{}.tmp-{}",
                link.file_name().expect("file").to_string_lossy(),
                std::process::id()
            ));
            let _ = std::fs::remove_file(&tmp);
            #[cfg(unix)]
            let made = std::os::unix::fs::symlink(&target, &tmp);
            #[cfg(not(unix))]
            let made = std::fs::copy(&target, &tmp).map(|_| ());
            if let Err(e) = made.and_then(|()| std::fs::rename(&tmp, &link)) {
                let _ = std::fs::remove_file(&tmp);
                return Err(e.into());
            }
            if !exists {
                created.push(link.clone());
            }
            out.push(link);
        }
        Ok(())
    })();
    if let Err(e) = result {
        for l in &created {
            let _ = std::fs::remove_file(l);
        }
        return Err(e);
    }
    Ok(out)
}

fn install(ctx: &Ctx, source: &str, dry_run: bool) -> Result<()> {
    let src_root = src_dir()?;
    std::fs::create_dir_all(&src_root)?;
    let staging = src_root.join(format!(".staging-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&staging);
    let result = stage_and_install(ctx, source, &src_root, &staging, dry_run);
    let _ = std::fs::remove_dir_all(&staging);
    result
}

fn stage_and_install(
    ctx: &Ctx,
    source: &str,
    src_root: &Path,
    staging: &Path,
    dry_run: bool,
) -> Result<()> {
    if let Some(url) = git_url(source) {
        run_cmd(
            crate::util::git_cmd()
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
    if dry_run {
        return emit(
            ctx,
            &serde_json::json!({
                "dry_run": true, "would_install": m.name, "version": m.version,
                "build": m.build, "bins": m.bin,
            }),
            || {
                let p = Paint::out();
                format!(
                    "{}\n{}\n",
                    p.title(
                        &format!("would install plugin `{}`", m.name),
                        &format!("{} from {source}", m.version.as_deref().unwrap_or(""))
                    ),
                    m.describe(p)
                )
            },
        );
    }
    let p = Paint::err();
    eprintln!(
        "{}\n{}",
        p.title(
            &format!("Install plugin `{}`", m.name),
            &format!("{} from {source}", m.version.as_deref().unwrap_or(""))
        ),
        m.describe(p)
    );
    confirm(ctx, "Run this build and install")?;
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
        || {
            let p = Paint::out();
            format!("{} Installed `{}`\n", p.mark_ok(), m.name)
        },
    )
}

fn rm(ctx: &Ctx, name: &str, dry_run: bool) -> Result<()> {
    let dir = src_dir()?.join(name);
    if name.contains(['/', '\\']) || name.starts_with('.') || !dir.is_dir() {
        bail!("plugin `{name}` is not installed");
    }
    // Only links that resolve into this plugin: a same-named bin of another plugin stays.
    let root = dir.canonicalize()?;
    let links: Vec<PathBuf> = match Manifest::read(&dir) {
        Ok(m) => m
            .bin
            .iter()
            .filter_map(|b| Path::new(b).file_name())
            .map(|f| bin_dir().map(|d| d.join(f)))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|l| links_into(l, &root))
            .collect(),
        Err(_) => vec![],
    };
    if dry_run {
        return emit(
            ctx,
            &serde_json::json!({ "dry_run": true, "would_remove": name, "dir": dir, "bins": links }),
            || {
                let p = Paint::out();
                format!(
                    "would remove `{name}`  {}\n",
                    p.dim(&dir.display().to_string())
                )
            },
        );
    }
    for l in &links {
        let _ = std::fs::remove_file(l);
    }
    std::fs::remove_dir_all(&dir)?;
    emit(ctx, &serde_json::json!({ "removed": name }), || {
        format!("{} Removed `{name}`\n", Paint::out().mark_ok())
    })
}

fn update(ctx: &Ctx, name: Option<&str>, dry_run: bool) -> Result<()> {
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
    for n in &names {
        let dir = root.join(n);
        if n.contains(['/', '\\']) || !dir.is_dir() {
            bail!("plugin `{n}` is not installed");
        }
        if !dir.join(".git").exists() {
            bail!("plugin `{n}` was not installed from git, reinstall it to update");
        }
    }
    if dry_run {
        return emit(
            ctx,
            &serde_json::json!({ "dry_run": true, "would_update": names }),
            || {
                names
                    .iter()
                    .map(|n| format!("would pull and rebuild `{n}`\n"))
                    .collect()
            },
        );
    }
    let mut updated = vec![];
    for n in &names {
        let dir = root.join(n);
        let before = Manifest::read(&dir)?;
        git(&["pull", "--ff-only"], &dir)?;
        let m = Manifest::read(&dir)?;
        if (m.build.as_slice(), m.bin.as_slice())
            != (before.build.as_slice(), before.bin.as_slice())
        {
            let p = Paint::err();
            eprintln!(
                "{} Plugin `{n}` changed its build or bins:\n{}",
                p.mark_warn(),
                m.describe(p)
            );
            confirm(ctx, "Run this build")?;
        }
        build(&m, &dir)?;
        link_bins(&m, &dir)?;
        updated.push(m.name);
    }
    emit(ctx, &serde_json::json!({ "updated": updated }), || {
        format!(
            "{} Updated {} plugin(s)\n",
            Paint::out().mark_ok(),
            updated.len()
        )
    })
}

#[cfg(all(test, unix))]
mod link_tests {
    use super::links_into;

    #[test]
    fn relative_and_dangling_links_resolve_against_the_link_dir() {
        let d = tempfile::tempdir().unwrap();
        let base = d.path().canonicalize().unwrap();
        let (plug, other, bin) = (base.join("src/p"), base.join("src/q"), base.join("bin"));
        for p in [&plug, &other, &bin] {
            std::fs::create_dir_all(p).unwrap();
        }
        std::fs::write(plug.join("jig-x"), "").unwrap();
        std::os::unix::fs::symlink("../src/p/jig-x", bin.join("rel")).unwrap();
        std::os::unix::fs::symlink("../src/p/gone", bin.join("dangling")).unwrap();
        std::os::unix::fs::symlink("../src/p/../q/jig-y", bin.join("escape")).unwrap();
        assert!(links_into(&bin.join("rel"), &plug));
        assert!(links_into(&bin.join("dangling"), &plug));
        assert!(!links_into(&bin.join("escape"), &plug));
    }
}
