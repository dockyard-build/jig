use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::Args;
use serde_json::json;
use toml::Value;

use super::{clone, shell};
use crate::config::Config;
use crate::output::{Ctx, JigError, emit};
use crate::paths;
use crate::providers::builtin::STACKS;
use crate::providers::{self, Kind, Request};
use crate::ui::Paint;
use crate::util::{git, run_cmd_err};
use crate::worktree::detected_install;

#[derive(Args)]
pub struct Opts {
    /// Template: a name from `templates.sources`, a builtin stack (nextjs, rust, rust-lib), `gh:owner/repo[/subdir][#ref]`, a git URL (`#ref`, `//subdir`) or a local directory
    pub template: Option<String>,
    /// Directory to create the project in
    pub dir: Option<PathBuf>,
    /// Scaffold even if the directory is not empty
    #[arg(long)]
    pub force: bool,
    /// Skip the dependency install and the initial git commit
    #[arg(long)]
    pub no_post: bool,
    /// Fetch with this template provider instead of the built-in `git`/`builtin`
    #[arg(long, value_name = "NAME")]
    pub provider: Option<String>,
}

fn usage(msg: impl Into<String>) -> anyhow::Error {
    JigError::new("usage", msg).into()
}

fn looks_like_url(s: &str) -> bool {
    s.contains("://") || s.starts_with("git@") || s.ends_with(".git")
}

/// `templates.sources` as (name, source): a table of name = source, or an array of sources
/// named by their last path segment.
fn named_sources(cfg: &Config) -> Result<Vec<(String, String)>> {
    let bad = || {
        JigError::new(
            "bad_config",
            "templates.sources must be a table of name = source, or a list of sources",
        )
    };
    let text = |v: &Value| v.as_str().map(String::from).ok_or_else(bad);
    let mut out = vec![];
    match cfg.get_global("templates.sources") {
        None => {}
        Some(Value::Table(t)) => {
            for (k, v) in &t {
                out.push((k.clone(), text(v)?));
            }
        }
        Some(Value::Array(a)) => {
            for v in &a {
                let s = text(v)?;
                let name =
                    clone::repo_dir_name(s.split('#').next().unwrap_or(&s)).map_err(|_| bad())?;
                out.push((name, s));
            }
        }
        Some(_) => return Err(bad().into()),
    }
    Ok(out)
}

/// Turn a template argument that is not a configured name into a source string.
fn raw_source(s: &str, cwd: &Path) -> Result<String> {
    let pathlike = ["/", "./", "../", "~"].iter().any(|p| s.starts_with(p));
    if STACKS.contains(&s) {
        Ok(format!("builtin:{s}"))
    } else if ["builtin:", "gh:", "https://", "ssh://", "file://", "git@"]
        .iter()
        .any(|p| s.starts_with(p))
        || pathlike
    {
        Ok(s.to_string())
    } else if cwd.join(s).exists() {
        Ok(cwd.join(s).to_string_lossy().into_owned())
    } else {
        Err(usage(format!(
            "unknown template `{s}`: use a name from templates.sources, a builtin stack ({}), a git URL, gh:owner/repo or a local path",
            STACKS.join(", ")
        )))
    }
}

/// `https://user:token@host/…` → `https://host/…`, so credentials never land in a commit message.
fn redact(s: &str) -> String {
    let Some(i) = s.find("://").map(|i| i + 3) else {
        return s.to_string();
    };
    let auth_end = s[i..].find('/').map_or(s.len(), |e| i + e);
    match s[i..auth_end].rfind('@') {
        Some(at) => format!("{}{}", &s[..i], &s[i + at + 1..]),
        None => s.to_string(),
    }
}

/// Ask on stderr; a number picks from `options`, anything else is taken as typed.
fn prompt(question: &str, options: &[String]) -> Result<String> {
    eprintln!("{question}");
    for (i, o) in options.iter().enumerate() {
        eprintln!("  {}) {o}", i + 1);
    }
    eprint!("> ");
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let answer = line.trim();
    Ok(match answer.parse::<usize>() {
        Ok(n) if (1..=options.len()).contains(&n) => options[n - 1].clone(),
        _ => answer.to_string(),
    })
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let project = paths::project(&cwd)?;
    let cfg = Config::load(&project)?;
    let named = named_sources(&cfg)?;
    let is_named = |t: &str| named.iter().any(|(n, _)| n == t);

    // One positional that is a git URL is a repo to clone; with a dir it is a template source.
    if let (Some(t), None) = (&o.template, &o.dir)
        && looks_like_url(t)
        && !is_named(t)
    {
        return Err(usage(format!(
            "`{t}` looks like a git URL, did you mean `{} clone {t}`? (to use it as a template, also give a directory)",
            crate::brand::BIN
        )));
    }

    let (template, dir) = match (o.template, o.dir) {
        (Some(t), Some(d)) => (t, d),
        (t, d) => {
            if ctx.yes || !ctx.interactive {
                return Err(usage(format!(
                    "usage: {} start <template> <dir> (template and dir are required without a terminal)",
                    crate::brand::BIN
                )));
            }
            let t = match t {
                Some(t) => t,
                None => {
                    let options: Vec<String> = named
                        .iter()
                        .map(|(n, _)| n.clone())
                        .chain(STACKS.iter().map(|s| s.to_string()))
                        .collect();
                    prompt("Template?", &options)?
                }
            };
            let d = match d {
                Some(d) => d,
                None => PathBuf::from(prompt("Directory to create the project in?", &[])?),
            };
            if t.is_empty() || d.as_os_str().is_empty() {
                return Err(usage("a template and a directory are required"));
            }
            (t, d)
        }
    };

    let source = match named.iter().find(|(n, _)| *n == template) {
        Some((_, s)) => raw_source(s, &cwd)?,
        None => raw_source(&template, &cwd)?,
    };
    let provider_name = match (&o.provider, source.starts_with("builtin:")) {
        (Some(p), _) => p.as_str(),
        (None, true) => "builtin",
        (None, false) => "git",
    };
    let (provider, _) = providers::resolve(&cfg, &project, ctx, Kind::Template, provider_name)?;

    if dir.exists() {
        let mut entries =
            std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?;
        if entries.next().is_some() && !o.force {
            bail!(
                "{} is not empty (use --force to scaffold anyway)",
                dir.display()
            );
        }
    }
    let existed = dir.exists();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let dest = dir.canonicalize()?;
    let name = dest
        .file_name()
        .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned());
    let had_git = dest.join(".git").exists();
    let label = redact(&source);
    let p = Paint::err();
    eprintln!(
        "{}",
        p.dim(&format!("Setting up {label} in {}", dir.display()))
    );

    let req = Request::new(
        Kind::Template,
        "fetch",
        json!({ "source": source, "dest": dest, "name": name }),
        providers::Context::new(ctx, &project, false),
    );
    let res = match provider.call(&req) {
        Ok(r) => r,
        Err(e) => {
            if !existed {
                let _ = std::fs::remove_dir_all(&dest);
            }
            return Err(e);
        }
    };

    if !o.no_post {
        let install = res["install"].as_bool().unwrap_or(true);
        post_create(&dest, install, had_git, &label);
    }
    emit(ctx, &json!({ "dir": dest, "source": label }), String::new)?;
    eprintln!(
        "{} {}  {}",
        p.mark_ok(),
        p.bold("Created"),
        p.dim(&dest.display().to_string())
    );
    shell::cd_into(&dest)
}

/// Install dependencies and make the first commit. Failures warn: the project is already there.
fn post_create(dest: &Path, install: bool, had_git: bool, label: &str) {
    if install && let Some(argv) = detected_install(dest) {
        let p = Paint::err();
        eprintln!("{}", p.dim(&format!("Running `{}`...", argv.join(" "))));
        let mut cmd = Command::new(&argv[0]);
        if let Err(e) = run_cmd_err(cmd.args(&argv[1..]).current_dir(dest)) {
            eprintln!(
                "{} dependency install failed: {e:#}",
                Paint::err().mark_warn()
            );
        }
    }
    // A template (or scaffolder) that already committed owns the history.
    let committed =
        dest.join(".git").exists() && git(&["rev-parse", "--verify", "-q", "HEAD"], dest).is_ok();
    if had_git || committed {
        return;
    }
    let msg = format!("chore: initial commit from {label}");
    let made = git(&["init", "-q"], dest)
        .and_then(|_| git(&["add", "-A"], dest))
        .and_then(|_| git(&["commit", "-q", "-m", &msg], dest));
    if let Err(e) = made {
        eprintln!(
            "{} skipping initial commit: {e:#}",
            Paint::err().mark_warn()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_credentials() {
        assert_eq!(redact("https://u:t@h/o/r.git"), "https://h/o/r.git");
        assert_eq!(redact("https://h/o@x/r"), "https://h/o@x/r");
        assert_eq!(redact("git@h:o/r.git"), "git@h:o/r.git");
        assert_eq!(redact("gh:o/r"), "gh:o/r");
    }
}
