use std::collections::BTreeMap;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::Args;
use serde_json::{Value, json};

use super::{clone, shell};
use crate::config::Config;
use crate::output::{Ctx, JigError, emit};
use crate::paths;
use crate::providers::builtin::STACKS;
use crate::providers::builtin::templates;
use crate::providers::{self, Kind, Request};
use crate::registry;
use crate::scaffold;
use crate::trust;
use crate::ui::Paint;
use crate::util::{git, redact, run_cmd_err};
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
    /// Answer a template question up front (repeatable), e.g. `--set database=sqlite`
    #[arg(long = "set", value_name = "KEY=VALUE", value_parser = scaffold::parse_set)]
    pub set: Vec<(String, String)>,
    /// Show the answers, versions, files and commands, create nothing
    #[arg(long)]
    pub dry_run: bool,
}

fn usage(msg: impl Into<String>) -> anyhow::Error {
    JigError::new("usage", msg).into()
}

fn looks_like_url(s: &str) -> bool {
    s.contains("://") || s.starts_with("git@") || s.ends_with(".git")
}

/// `templates.sources` as (name, source): a table of name = source, or an array of sources
/// named by their last path segment.
pub(crate) fn named_sources(cfg: &Config) -> Result<Vec<(String, String)>> {
    let bad = || {
        JigError::new(
            "bad_config",
            "templates.sources must be a table of name = source, or a list of sources",
        )
    };
    let text = |v: &toml::Value| v.as_str().map(String::from).ok_or_else(bad);
    let mut out = vec![];
    match cfg.get_global("templates.sources") {
        None => {}
        Some(toml::Value::Table(t)) => {
            for (k, v) in &t {
                out.push((k.clone(), text(v)?));
            }
        }
        Some(toml::Value::Array(a)) => {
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

/// Ask on stderr; a number picks from `options` (name, note), anything else is taken as typed.
fn prompt(question: &str, options: &[(String, String)]) -> Result<String> {
    let p = Paint::err();
    let w = options.iter().map(|(n, _)| n.len()).max().unwrap_or(0);
    eprintln!("{question}");
    for (i, (name, note)) in options.iter().enumerate() {
        eprintln!("  {}) {name:<w$}  {}", i + 1, p.dim(note));
    }
    eprint!("> ");
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let answer = line.trim();
    Ok(match answer.parse::<usize>() {
        Ok(n) if (1..=options.len()).contains(&n) => options[n - 1].0.clone(),
        _ => answer.to_string(),
    })
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
    let cwd = std::env::current_dir()?;
    let project = paths::project(&cwd)?;
    let cfg = Config::load(&project)?;
    let named = named_sources(&cfg)?;
    let is_named = |t: &str| named.iter().any(|(n, _)| n == t);
    let profiles = registry::profiles()?;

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

    let (template, dir) = match (o.template.clone(), o.dir.clone()) {
        (Some(t), Some(d)) => (t, d),
        (t, d) => {
            if ctx.yes || !ctx.interactive {
                return Err(usage(format!(
                    "usage: {} create <template> <dir> (template and dir are required without a terminal)",
                    crate::brand::BIN
                )));
            }
            let t = match t {
                Some(t) => t,
                None => {
                    let options: Vec<(String, String)> = profiles
                        .iter()
                        .map(|(n, p)| {
                            let about = p.description.clone().unwrap_or_default();
                            (n.clone(), format!("profile  {about}"))
                        })
                        .chain(named.iter().map(|(n, s)| (n.clone(), redact(s))))
                        .chain(
                            STACKS
                                .iter()
                                .map(|s| (s.to_string(), "built-in stack".into())),
                        )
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

    if let Some(p) = profiles.get(&template) {
        if is_named(&template) {
            return Err(JigError::new(
                "name_taken",
                format!("`{template}` is both an added profile and a templates.sources name"),
            )
            .with_hint("rename one of them in your config, or re-add the profile with --as")
            .into());
        }
        if o.provider.is_some() {
            return Err(usage("--provider can't be used with an added profile"));
        }
        check_empty(&dir, o.force)?;
        let root = registry::profile_dir(&template)?;
        if !root.is_dir() {
            return Err(JigError::new(
                "profile_missing",
                format!("profile `{template}`'s files are gone from {}", root.display()),
            )
            .with_hint(format!(
                "remove it and add it again: `{b} profile rm {template}`, then `{b} profile add {}`",
                p.origin.label(),
                b = crate::brand::BIN
            ))
            .into());
        }
        let fetched = templates::Fetched::stored(root, p.commit.clone());
        let label = format!("{template} ({})", p.origin.label());
        return from_manifest(
            ctx,
            &o,
            fetched,
            &label,
            &registry::trust_key(&template),
            &dir,
        );
    }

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

    check_empty(&dir, o.force)?;
    let label = redact(&source);
    if provider_name == "git" {
        let fetched = templates::fetch(&source, ctx.json)?;
        let key = format!("template:{label}");
        return from_manifest(ctx, &o, fetched, &label, &key, &dir);
    }
    if !o.set.is_empty() {
        return Err(usage(format!(
            "--set needs a template with questions; `{label}` is fetched by the `{provider_name}` provider"
        )));
    }
    if o.dry_run {
        return emit(
            ctx,
            &json!({ "dry_run": true, "dir": dir, "source": label, "provider": provider_name }),
            || {
                format!(
                    "would create {} from {label} with the `{provider_name}` template provider\n",
                    dir.display()
                )
            },
        );
    }

    let existed = dir.exists();
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let dest = dir.canonicalize()?;
    let name = dest
        .file_name()
        .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned());
    let had_git = dest.join(".git").exists();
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
        if res["install"].as_bool().unwrap_or(true)
            && let Some(argv) = detected_install(&dest)
        {
            install(&dest, &argv);
        }
        initial_commit(&dest, had_git, &label);
    }
    done(ctx, &dest, json!({ "dir": dest, "source": label }))
}

/// Report the new project and cd into it.
fn done(ctx: &Ctx, dest: &Path, doc: Value) -> Result<()> {
    emit(ctx, &doc, String::new)?;
    let p = Paint::err();
    eprintln!(
        "{} {}  {}",
        p.mark_ok(),
        p.bold("Created"),
        p.dim(&dest.display().to_string())
    );
    shell::cd_into(dest)
}

/// Each argument of a step with the variables filled in; a list answer standing alone as an
/// argument becomes one argument per item, anywhere else it is comma-joined.
fn step_argv(run: &[String], vars: &BTreeMap<String, Value>) -> Result<Vec<String>> {
    let joined: BTreeMap<String, Value> = vars
        .iter()
        .map(|(k, v)| match v {
            Value::Array(_) => (k.clone(), json!(scaffold::display(v))),
            _ => (k.clone(), v.clone()),
        })
        .collect();
    let mut out = vec![];
    for arg in run {
        let whole = arg
            .strip_prefix("{{")
            .and_then(|a| a.strip_suffix("}}"))
            .and_then(|k| vars.get(k.trim()));
        match whole {
            Some(Value::Array(items)) => out.extend(items.iter().map(scaffold::display)),
            _ => out.push(providers::template::substitute(arg, &joined)?),
        }
    }
    Ok(out)
}

/// Refuse a non-empty target directory unless `--force`.
fn check_empty(dir: &Path, force: bool) -> Result<()> {
    if dir.exists() {
        let mut entries =
            std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
        if entries.next().is_some() && !force {
            bail!(
                "{} is not empty (use --force to scaffold anyway)",
                dir.display()
            );
        }
    }
    Ok(())
}

/// A template with its manifest (git, local or an added profile): ask, check everything, then
/// write and run. `key` is what its commands are approved under.
fn from_manifest(
    ctx: &Ctx,
    o: &Opts,
    fetched: templates::Fetched,
    label: &str,
    key: &str,
    dir: &Path,
) -> Result<()> {
    let root = &fetched.root;
    let m = templates::manifest(root)?;
    let prompting = ctx.interactive && !ctx.yes;
    let mut stdin = std::io::stdin().lock();
    let input: Option<&mut dyn BufRead> = if prompting { Some(&mut stdin) } else { None };
    let answers = scaffold::answers(&m, &o.set, input)?;
    drop(stdin);
    let versions = scaffold::versions(&m, &o.set)?;
    let abs = dir
        .canonicalize()
        .or_else(|_| std::path::absolute(dir))
        .with_context(|| format!("resolving {}", dir.display()))?;
    let name = abs
        .file_name()
        .map_or_else(|| "project".into(), |n| n.to_string_lossy().into_owned());
    let vars = templates::vars(&name, &answers, &versions);
    let inc = templates::Include::new(&m, &answers);
    let rendered = templates::render(root, &m, &inc, &vars)?;

    let mut values: BTreeMap<String, Value> = answers.clone();
    values.extend(versions.iter().map(|(k, v)| (k.clone(), json!(v))));
    values.insert("name".into(), json!(name));
    let mut commands: Vec<Vec<String>> = vec![];
    let install_argv = m.post.install.then(|| detected_install(root)).flatten();
    commands.extend(install_argv.clone());
    for (i, s) in m.steps.iter().enumerate() {
        if scaffold::holds(s.when.as_ref(), &answers) {
            commands.push(step_argv(&s.run, &values).with_context(|| format!("steps[{i}]"))?);
        }
    }
    let shown: Vec<String> = commands.iter().map(|c| join(c)).collect();

    if o.dry_run {
        let files = templates::files(root, &inc)?;
        let doc = json!({
            "dry_run": true, "dir": dir, "source": label, "commit": fetched.commit,
            "answers": answers, "versions": versions, "files": files,
            "commands": if o.no_post { vec![] } else { shown.clone() },
        });
        return emit(ctx, &doc, || {
            let p = Paint::out();
            let mut s = format!(
                "{}\n",
                p.title(&format!("would create {}", dir.display()), label)
            );
            let w = answers
                .keys()
                .chain(versions.keys())
                .map(String::len)
                .chain([6])
                .max()
                .unwrap_or(6);
            if let Some(c) = &fetched.commit {
                s += &format!("  {}\n", p.row("commit", w, c));
            }
            for (k, v) in &answers {
                s += &format!("  {}\n", p.row(k, w, &scaffold::display(v)));
            }
            for (k, v) in &versions {
                s += &format!("  {}\n", p.row(k, w, v));
            }
            s += &format!("\n{}\n", p.heading("files"));
            for f in &files {
                s += &format!("  {}\n", scaffold::printable(f));
            }
            if !o.no_post && !shown.is_empty() {
                s += &format!("\n{}\n", p.heading("commands"));
                for c in &shown {
                    s += &format!("  {c}\n");
                }
            }
            s
        });
    }

    // Approve before writing, so a script without a terminal fails with nothing created.
    let mut run_commands = !o.no_post;
    if run_commands && fetched.remote() && !commands.is_empty() {
        let fp = trust::fingerprint_of(&json!({
            "source": label,
            "commit": fetched.commit,
            "install": install_argv.is_some(),
            "steps": m.steps.iter().map(|s| json!({ "run": s.run, "when": s.when })).collect::<Vec<_>>(),
        }));
        run_commands = approve(ctx, key, &fp, label, &fetched, &shown)?;
    }

    let existed = dir.exists();
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let dest = dir.canonicalize()?;
    let had_git = dest.join(".git").exists();
    let p = Paint::err();
    eprintln!(
        "{}",
        p.dim(&format!("Setting up {label} in {}", dir.display()))
    );
    if let Err(e) = templates::write(root, &dest, &inc, &rendered) {
        if !existed {
            let _ = std::fs::remove_dir_all(&dest);
        }
        return Err(e);
    }

    let mut skipped: Vec<String> = vec![];
    let mut failed = None;
    if !o.no_post {
        if run_commands {
            let mut cmds = commands.iter();
            if let Some(argv) = &install_argv {
                cmds.next();
                install(&dest, argv);
            }
            for argv in cmds {
                eprintln!("{}", p.dim(&format!("Running `{}`...", join(argv))));
                let mut cmd = Command::new(&argv[0]);
                if let Err(e) = run_cmd_err(cmd.args(&argv[1..]).current_dir(&dest)) {
                    failed = Some(format!("`{}` failed: {e:#}", join(argv)));
                    break;
                }
            }
        } else if !shown.is_empty() {
            eprintln!(
                "{} skipped, not approved: {}",
                p.mark_warn(),
                shown
                    .iter()
                    .map(|c| format!("`{c}`"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            skipped = shown;
        }
        if failed.is_none() {
            initial_commit(&dest, had_git, label);
        }
    }
    if let Some(msg) = failed {
        return Err(JigError::new("step_failed", msg)
            .with_hint(format!(
                "the files are in {}; the remaining steps and the initial commit were skipped",
                dest.display()
            ))
            .into());
    }
    done(
        ctx,
        &dest,
        json!({
            "dir": dest, "source": label, "commit": fetched.commit,
            "answers": answers, "versions": versions, "skipped": skipped,
        }),
    )
}

/// A command as shown to the user; anything that could steer the terminal is escaped.
fn join(argv: &[String]) -> String {
    scaffold::printable(
        &shlex::try_join(argv.iter().map(String::as_str)).unwrap_or_else(|_| argv.join(" ")),
    )
}

/// Ask before running a remote template's commands (see [`trust::ask`]). False when declined.
fn approve(
    ctx: &Ctx,
    key: &str,
    fp: &str,
    label: &str,
    fetched: &templates::Fetched,
    shown: &[String],
) -> Result<bool> {
    trust::ask(
        ctx,
        key,
        fp,
        &format!("`{label}`"),
        "check them with --dry-run, then pass --yes (or run it in a terminal)",
        || {
            let p = Paint::err();
            eprintln!(
                "{}\n  {}\n  {}\n",
                p.title("This template runs commands", ""),
                p.row("source", 6, label),
                p.row("commit", 6, fetched.commit.as_deref().unwrap_or("-"))
            );
            for c in shown {
                eprintln!("  {c}");
            }
            eprintln!(
                "\n{}",
                p.dim("A package install can run the packages' own install scripts.")
            );
        },
    )
}

/// Install dependencies; a failure warns, the project is already there.
fn install(dest: &Path, argv: &[String]) {
    let p = Paint::err();
    eprintln!("{}", p.dim(&format!("Running `{}`...", argv.join(" "))));
    let mut cmd = Command::new(&argv[0]);
    if let Err(e) = run_cmd_err(cmd.args(&argv[1..]).current_dir(dest)) {
        eprintln!("{} dependency install failed: {e:#}", p.mark_warn());
    }
}

/// Make the first commit, unless the directory already had git or the template committed.
fn initial_commit(dest: &Path, had_git: bool, label: &str) {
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
