//! Git-style plugins: executables named `jig-<name>` found in the plugin bin dir or on `$PATH`.

use std::ffi::OsString;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use clap::CommandFactory;
use serde::{Deserialize, Serialize};

use crate::brand;
use crate::cli::Cli;
use crate::output::{Ctx, JigError, hint};
use crate::paths::{self, Project};

#[derive(Debug, Clone, Serialize)]
pub struct Plugin {
    pub name: String,
    pub path: PathBuf,
    pub about: Option<String>,
    pub version: Option<String>,
    pub protocol: Option<u32>,
}

#[derive(Deserialize)]
struct Described {
    about: Option<String>,
    version: Option<String>,
    protocol: Option<u32>,
}

/// Names of built-in subcommands; plugins can never shadow these.
pub fn builtin_names() -> Vec<String> {
    let mut v: Vec<String> = Cli::command()
        .get_subcommands()
        .map(|c| c.get_name().to_string())
        .collect();
    v.push("help".into());
    v
}

fn is_executable(p: &Path) -> bool {
    let Ok(md) = p.metadata() else { return false };
    if !md.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::PermissionsExt::mode(&md.permissions()) & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn search_dirs() -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = paths::plugins_dir()
        .into_iter()
        .map(|d| d.join("bin"))
        .collect();
    if let Some(p) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&p));
    }
    dirs
}

/// `jig-<name>` files in `dir`, as (name, path), executable or not.
fn candidates(dir: &Path) -> Vec<(String, PathBuf)> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return vec![];
    };
    rd.flatten()
        .filter_map(|e| {
            let file = e.file_name().to_string_lossy().into_owned();
            let name = file.strip_prefix(brand::PLUGIN_PREFIX)?;
            let name = name.strip_suffix(".exe").unwrap_or(name);
            (!name.is_empty()).then(|| (name.to_string(), e.path()))
        })
        .collect()
}

/// Every runnable plugin, first match wins (plugin bin dir, then `$PATH`), sorted by name.
pub fn discover() -> Vec<Plugin> {
    let builtins = builtin_names();
    let provider = brand::PROVIDER_PREFIX
        .strip_prefix(brand::PLUGIN_PREFIX)
        .unwrap_or("provider-");
    let mut found: Vec<Plugin> = vec![];
    for dir in search_dirs() {
        for (name, path) in candidates(&dir) {
            if name.starts_with(provider)
                || builtins.contains(&name)
                || found.iter().any(|p| p.name == name)
                || !is_executable(&path)
            {
                continue;
            }
            found.push(Plugin {
                name,
                path,
                about: None,
                version: None,
                protocol: None,
            });
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// Ask the plugin to describe itself (`--jig-describe`, 2s limit). Failures are ignored.
pub fn describe(p: &mut Plugin) {
    let Ok(mut child) = Command::new(&p.path)
        .arg("--jig-describe")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return;
    };
    let mut out = child.stdout.take().expect("piped");
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        let _ = tx.send(s);
    });
    let body = rx.recv_timeout(Duration::from_secs(2));
    if body.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    if let Ok(d) = body
        .map_err(|_| ())
        .and_then(|b| serde_json::from_str::<Described>(&b).map_err(|_| ()))
    {
        p.about = d.about;
        p.version = d.version;
        p.protocol = d.protocol;
    }
}

/// `discover()` with `describe` applied to each.
pub fn discover_described() -> Vec<Plugin> {
    let mut v = discover();
    v.iter_mut().for_each(describe);
    v
}

/// The `PLUGINS` block for `--help`, or None when there are no plugins.
pub fn help_section() -> Option<String> {
    let ps = discover_described();
    if ps.is_empty() {
        return None;
    }
    let w = ps.iter().map(|p| p.name.len()).max().unwrap_or(0);
    let mut s = String::from("PLUGINS:\n");
    for p in &ps {
        s.push_str(&format!(
            "  {:<w$}  {}\n",
            p.name,
            p.about.as_deref().unwrap_or("")
        ));
    }
    Some(s)
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut cur = vec![i + 1];
        for (j, cb) in b.iter().enumerate() {
            cur.push(
                (prev[j] + usize::from(ca != *cb))
                    .min(prev[j + 1] + 1)
                    .min(cur[j] + 1),
            );
        }
        prev = cur;
    }
    prev[b.len()]
}

/// The closest known command or plugin name, if one is near enough to be a likely typo.
pub fn suggest(name: &str) -> Option<String> {
    let mut names = builtin_names();
    names.extend(discover().into_iter().map(|p| p.name));
    names
        .into_iter()
        .map(|n| (edit_distance(name, &n), n))
        .filter(|(d, _)| *d <= 2.max(name.len() / 3))
        .min_by_key(|(d, _)| *d)
        .map(|(_, n)| n)
}

/// Whether a git checkout at `root` is a linked worktree (its `.git` is not the common dir).
fn linked_worktree(project: &Project) -> Option<&Path> {
    let (g, c) = (project.git_root.as_deref()?, project.common_dir.as_deref()?);
    (g.join(".git").canonicalize().ok()? != c).then_some(g)
}

/// Run plugin `name` with the jig context in its environment; returns the plugin's exit code.
pub fn exec(ctx: &Ctx, project: &Project, name: &str, args: &[OsString]) -> Result<ExitCode> {
    let plugin = discover()
        .into_iter()
        .find(|p| p.name == name)
        .ok_or_else(|| not_found(name))?;
    let var = |s: &str| format!("{}{s}", brand::ENV_PREFIX);
    let mut cmd = Command::new(&plugin.path);
    cmd.args(args)
        .current_dir(std::env::current_dir()?)
        .env(var("VERSION"), env!("CARGO_PKG_VERSION"))
        .env(var("PROJECT_ROOT"), &project.root)
        .env(var("CONFIG"), paths::config_file()?)
        .env(var("STATE_DIR"), paths::state_dir()?);
    if let Some(w) = linked_worktree(project) {
        cmd.env(var("WORKTREE"), w);
    }
    if ctx.json {
        cmd.env(var("JSON"), "1");
    }
    // JIG_CD_FILE (from `jig init`) is inherited from our own environment untouched.
    let status = cmd
        .status()
        .with_context(|| format!("failed to run {}", plugin.path.display()))?;
    Ok(match status.code() {
        Some(c) => ExitCode::from(c.clamp(0, 255) as u8),
        None => ExitCode::from(1), // killed by a signal
    })
}

fn not_found(name: &str) -> anyhow::Error {
    let file = format!("{}{name}", brand::PLUGIN_PREFIX);
    for dir in search_dirs() {
        let p = dir.join(&file);
        if p.is_file() && !is_executable(&p) {
            return hint(
                JigError::new(
                    "plugin_not_executable",
                    format!("plugin {} is not executable", p.display()),
                )
                .into(),
                format!("chmod +x {}", p.display()),
            );
        }
    }
    anyhow!("unknown command `{name}`")
}

/// The usage error (exit 2) for an unknown command, with a did-you-mean when one is close.
pub fn unknown_command(name: &str) -> ! {
    let mut msg = format!("unrecognized subcommand '{name}'");
    if let Some(s) = suggest(name) {
        msg.push_str(&format!("\n\n  tip: a similar subcommand exists: '{s}'"));
    }
    Cli::command()
        .error(clap::error::ErrorKind::InvalidSubcommand, msg)
        .exit()
}

/// True when `name` resolves to a plugin file that exists but can't be run (so we can say so).
pub fn exists_but_broken(name: &str) -> bool {
    let file = format!("{}{name}", brand::PLUGIN_PREFIX);
    search_dirs().iter().any(|d| {
        let p = d.join(&file);
        p.is_file() && !is_executable(&p)
    })
}
