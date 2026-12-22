//! `jig profile`: add, list, show, update and remove shared profiles for `jig create`.

use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Subcommand;
use serde_json::{Value, json};

use super::{clone, start};
use crate::brand;
use crate::config::Config;
use crate::output::{self, Ctx, JigError, emit};
use crate::paths;
use crate::providers::builtin::STACKS;
use crate::providers::builtin::templates;
use crate::registry::{self, Contents, Origin, Profile};
use crate::scaffold::{self, Manifest};
use crate::trust;
use crate::ui::{self, Paint};

#[derive(Subcommand)]
pub enum Action {
    /// Add profiles from a source: one profile, or a registry index listing several
    Add {
        /// `gh:owner/repo[/subdir][#ref]`, a git URL (`#ref`, `//subdir`) or a directory in a git repo
        source: String,
        /// Items of a registry to add (default: every profile it lists)
        items: Vec<String>,
        /// Add it under this name instead (one profile only)
        #[arg(long = "as", value_name = "NAME")]
        rename: Option<String>,
        /// Show what would be added, add nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// List added profiles
    Ls,
    /// Show a profile: where it came from, its questions, versions and commands
    Show { name: String },
    /// Move profiles to the newest commit of their source, showing what changed first
    Update {
        /// Profile name (default: all)
        name: Option<String>,
        /// Show what changed, update nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove a profile, its files and its approval
    Rm {
        name: String,
        /// Show what would be removed, remove nothing
        #[arg(long)]
        dry_run: bool,
    },
}

pub fn run(ctx: &Ctx, action: Action) -> Result<()> {
    match action {
        Action::Add {
            source,
            items,
            rename,
            dry_run,
        } => add(ctx, &source, &items, rename, dry_run),
        Action::Ls => ls(ctx),
        Action::Show { name } => show(ctx, &name),
        Action::Update { name, dry_run } => update(ctx, name.as_deref(), dry_run),
        Action::Rm { name, dry_run } => rm(ctx, &name, dry_run),
    }
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(12)]
}

/// The error for a name no profile has.
fn unknown(name: &str) -> anyhow::Error {
    JigError::new("unknown_profile", format!("no profile `{name}` is added"))
        .with_hint(format!("`{} profile ls` lists them", brand::BIN))
        .into()
}

/// A name for a single-profile source with no `name` in its manifest: its subdir or repo name.
fn derived_name(origin: &Origin) -> Option<String> {
    let last = match &origin.subdir {
        Some(s) => s.rsplit('/').next().map(String::from),
        None => clone::repo_dir_name(&origin.url).ok(),
    };
    last.filter(|n| registry::name_ok(n))
}

/// A profile name must not clash with another profile, a built-in stack or a template name.
fn check_free(name: &str, cfg: &Config) -> Result<()> {
    if !registry::name_ok(name) {
        return Err(registry::usage(format!(
            "profile name `{name}` must be letters, digits, `-` and `_`"
        )));
    }
    if registry::profiles()?.contains_key(name) {
        return Err(registry::taken(name, "an added profile"));
    }
    if STACKS.contains(&name) {
        return Err(registry::taken(name, "a built-in stack"));
    }
    if start::named_sources(cfg)?.iter().any(|(n, _)| n == name) {
        return Err(registry::taken(name, "a name in templates.sources"));
    }
    Ok(())
}

/// One profile picked from a source: its name, index item, files and manifest.
struct Pick {
    name: String,
    item: Option<String>,
    root: PathBuf,
    manifest: Manifest,
    description: Option<String>,
}

/// The profiles a fetched source offers: the named items of its index, or its one profile.
fn picks(origin: &Origin, root: &Path, items: &[String]) -> Result<Vec<Pick>> {
    let label = origin.label();
    match registry::contents(root, &label)? {
        Contents::Index(idx) => registry::select(&idx, "profile", items)?
            .into_iter()
            .map(|it| {
                let root = registry::item_root(root, it)?;
                let manifest = templates::manifest(&root)?;
                Ok(Pick {
                    name: it.name.clone(),
                    item: Some(it.name.clone()),
                    description: it.description.clone().or(manifest.description.clone()),
                    root,
                    manifest,
                })
            })
            .collect(),
        Contents::Profile(manifest) => {
            if !items.is_empty() {
                return Err(registry::usage(format!(
                    "`{label}` is a single profile, not a registry: it has no items to pick"
                )));
            }
            let name = manifest
                .name
                .clone()
                .filter(|n| registry::name_ok(n))
                .or_else(|| derived_name(origin))
                .ok_or_else(|| {
                    registry::usage("this profile has no usable name: pass --as <name>")
                })?;
            Ok(vec![Pick {
                name,
                item: None,
                description: manifest.description.clone(),
                root: root.to_path_buf(),
                manifest,
            }])
        }
    }
}

fn add(
    ctx: &Ctx,
    source: &str,
    items: &[String],
    rename: Option<String>,
    dry_run: bool,
) -> Result<()> {
    let cfg = Config::load(&paths::project(&std::env::current_dir()?)?)?;
    let origin = Origin::parse(source)?;
    let label = origin.label();
    let fetched = origin.fetch(ctx.json)?;
    let commit = fetched.commit.clone().unwrap_or_default();
    let mut picks = picks(&origin, &fetched.root, items)?;
    if picks.is_empty() {
        return Err(JigError::new("no_profiles", format!("`{label}` lists no profiles")).into());
    }
    if let Some(n) = rename {
        if picks.len() != 1 {
            return Err(registry::usage(format!(
                "--as names one profile, and `{label}` has {}: name the item to add",
                picks.len()
            )));
        }
        picks[0].name = n;
    }
    for (i, p) in picks.iter().enumerate() {
        check_free(&p.name, &cfg)?;
        if picks[..i].iter().any(|o| o.name == p.name) {
            return Err(registry::taken(&p.name, "listed twice in this source"));
        }
    }
    let rows: Vec<Value> = picks
        .iter()
        .map(|p| {
            json!({
                "name": p.name, "item": p.item, "source": label, "commit": commit,
                "description": p.description,
            })
        })
        .collect();
    if dry_run {
        return emit(ctx, &json!({ "dry_run": true, "would_add": rows }), || {
            let p = Paint::out();
            picks
                .iter()
                .map(|x| {
                    format!(
                        "would add `{}`  {}\n",
                        x.name,
                        p.dim(&format!("{label} @ {}", short(&commit)))
                    )
                })
                .collect()
        });
    }
    for p in &picks {
        let stage = registry::staging(&p.name)?;
        let saved = registry::snapshot(&p.root, &stage).and_then(|()| {
            registry::save(
                &p.name,
                Profile {
                    origin: origin.without_credentials(),
                    item: p.item.clone(),
                    commit: commit.clone(),
                    description: p.description.clone(),
                },
                false,
            )
        });
        let installed = saved.and_then(|()| {
            registry::install_snapshot(&p.name, &stage).inspect_err(|_| {
                let _ = registry::forget(&p.name);
            })
        });
        if let Err(e) = installed {
            let _ = std::fs::remove_dir_all(&stage);
            return Err(e);
        }
    }
    emit(ctx, &json!({ "added": rows }), || {
        let p = Paint::out();
        let mut s = String::new();
        for x in &picks {
            s += &format!(
                "{} Added `{}`  {}\n",
                p.mark_ok(),
                x.name,
                p.dim(&format!("{label} @ {}", short(&commit)))
            );
        }
        s += &format!(
            "  {}\n",
            p.next(&format!("{} create {} <dir>", brand::BIN, picks[0].name))
        );
        s
    })
}

fn ls(ctx: &Ctx) -> Result<()> {
    let all = registry::profiles()?;
    let rows: Vec<Value> = all
        .iter()
        .map(|(n, p)| {
            json!({
                "name": n, "source": p.origin.label(), "ref": p.origin.git_ref,
                "item": p.item, "commit": p.commit, "description": p.description,
            })
        })
        .collect();
    emit(ctx, &rows, || {
        let p = Paint::out();
        if all.is_empty() {
            return format!(
                "{}\n  {}\n",
                p.dim("No profiles added"),
                p.next(&format!("{} profile add <source>", brand::BIN))
            );
        }
        let cells: Vec<Vec<String>> = all
            .iter()
            .map(|(n, x)| {
                vec![
                    n.clone(),
                    short(&x.commit).to_string(),
                    x.origin.label(),
                    x.description.clone().unwrap_or_default(),
                ]
            })
            .collect();
        format!(
            "{}\n{}\n",
            p.title("profiles", &all.len().to_string()),
            ui::indent(&ui::table(
                p,
                &["name", "commit", "source", "description"],
                &cells
            ))
        )
    })
}

fn question_line(q: &scaffold::Question) -> String {
    let ty = format!("{:?}", q.qtype).to_lowercase();
    let default = q
        .default
        .as_ref()
        .map(|d| format!(" = {d}"))
        .unwrap_or_else(|| match q.qtype {
            scaffold::QType::Multiselect => " = []".into(),
            _ => " (required)".into(),
        });
    let options = if q.options.is_empty() {
        String::new()
    } else {
        format!(" [{}]", q.options.join(", "))
    };
    format!("{} {ty}{options}{default}", q.key)
}

fn show(ctx: &Ctx, name: &str) -> Result<()> {
    let all = registry::profiles()?;
    let p = all.get(name).ok_or_else(|| unknown(name))?;
    let dir = registry::profile_dir(name)?;
    let m = templates::manifest(&dir)?;
    let questions: Vec<String> = m
        .questions
        .iter()
        .map(|q| scaffold::printable(&question_line(q)))
        .collect();
    let versions: Vec<String> = m
        .versions
        .iter()
        .map(|(k, v)| format!("{k} = npm {}@{}", v.npm, v.tag))
        .collect();
    let commands = registry::command_lines(&m);
    let doc = json!({
        "name": name, "source": p.origin.label(), "ref": p.origin.git_ref, "item": p.item,
        "commit": p.commit, "description": p.description, "dir": dir,
        "questions": questions, "versions": versions, "commands": commands,
    });
    emit(ctx, &doc, || {
        let c = Paint::out();
        let mut s = format!(
            "{}\n",
            c.title(name, p.description.as_deref().unwrap_or(""))
        );
        s += &format!("  {}\n", c.row("source", 6, &p.origin.label()));
        if let Some(i) = &p.item {
            s += &format!("  {}\n", c.row("item", 6, i));
        }
        s += &format!("  {}\n", c.row("commit", 6, &p.commit));
        for (head, lines) in [
            ("questions", &questions),
            ("versions", &versions),
            ("commands", &commands),
        ] {
            if !lines.is_empty() {
                s += &format!("\n{}\n", c.heading(head));
                for l in lines {
                    s += &format!("  {l}\n");
                }
            }
        }
        s
    })
}

/// What `update` found for one profile.
struct Found {
    name: String,
    record: Profile,
    new_commit: String,
    root: PathBuf,
    description: Option<String>,
    report: Value,
    _fetched: templates::Fetched,
}

/// Fetch a profile's source again and compare it with what is stored. None when up to date.
fn check_update(ctx: &Ctx, name: &str, record: &Profile) -> Result<Option<Found>> {
    let fetched = record.origin.fetch(ctx.json)?;
    let new_commit = fetched.commit.clone().unwrap_or_default();
    if new_commit == record.commit {
        return Ok(None);
    }
    let items: Vec<String> = record.item.iter().cloned().collect();
    let pick = picks(&record.origin, &fetched.root, &items)?
        .into_iter()
        .next()
        .ok_or_else(|| anyhow::anyhow!("`{name}` is no longer in its source"))?;
    let dir = registry::profile_dir(name)?;
    let changes = registry::changes(&dir, &pick.root)?;
    let before = registry::command_lines(&templates::manifest(&dir)?);
    let after = registry::command_lines(&pick.manifest);
    let report = json!({
        "name": name, "from": record.commit, "to": new_commit, "files": changes,
        "commands_changed": before != after, "commands_before": before, "commands_after": after,
    });
    Ok(Some(Found {
        name: name.into(),
        record: record.clone(),
        new_commit,
        root: pick.root,
        description: pick.description,
        report,
        _fetched: fetched,
    }))
}

fn describe(f: &Found) -> String {
    let p = Paint::err();
    let r = &f.report;
    let list = |k: &str| -> Vec<String> {
        r["files"][k]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut s = format!(
        "{}\n",
        p.title(
            &format!(
                "`{}` {} → {}",
                f.name,
                short(&f.record.commit),
                short(&f.new_commit)
            ),
            &f.record.origin.label()
        )
    );
    for (mark, k) in [("+", "added"), ("-", "removed"), ("~", "changed")] {
        for x in list(k) {
            s += &format!("  {mark} {}\n", scaffold::printable(&x));
        }
    }
    if r["commands_changed"] == json!(true) {
        s += &format!("  {} its commands changed:\n", p.mark_warn());
        for l in r["commands_before"].as_array().into_iter().flatten() {
            s += &format!("    - {}\n", l.as_str().unwrap_or_default());
        }
        for l in r["commands_after"].as_array().into_iter().flatten() {
            s += &format!("    + {}\n", l.as_str().unwrap_or_default());
        }
    }
    s
}

fn update(ctx: &Ctx, name: Option<&str>, dry_run: bool) -> Result<()> {
    let all = registry::profiles()?;
    let names: Vec<String> = match name {
        Some(n) if !all.contains_key(n) => return Err(unknown(n)),
        Some(n) => vec![n.into()],
        None => all.keys().cloned().collect(),
    };
    let mut found = vec![];
    let mut current = vec![];
    for n in &names {
        match check_update(ctx, n, &all[n])? {
            Some(f) => found.push(f),
            None => current.push(n.clone()),
        }
    }
    let reports: Vec<&Value> = found.iter().map(|f| &f.report).collect();
    if dry_run || found.is_empty() {
        return emit(
            ctx,
            &json!({ "dry_run": dry_run, "updates": reports, "up_to_date": current }),
            || {
                let p = Paint::out();
                let mut s: String = found.iter().map(describe).collect();
                for n in &current {
                    s += &format!("{} `{n}` is up to date\n", p.mark_ok());
                }
                s
            },
        );
    }
    let mut updated = vec![];
    for f in &found {
        eprint!("{}", describe(f));
        let what = format!("Update `{}` to {}", f.name, short(&f.new_commit));
        if !output::confirm(ctx, &what)? {
            eprintln!(
                "{} kept `{}` at {}",
                Paint::err().dim("·"),
                f.name,
                short(&f.record.commit)
            );
            continue;
        }
        let stage = registry::staging(&f.name)?;
        registry::snapshot(&f.root, &stage)
            .and_then(|()| registry::install_snapshot(&f.name, &stage))
            .inspect_err(|_| {
                let _ = std::fs::remove_dir_all(&stage);
            })?;
        registry::save(
            &f.name,
            Profile {
                commit: f.new_commit.clone(),
                description: f.description.clone(),
                ..f.record.clone()
            },
            true,
        )?;
        updated.push(&f.report);
    }
    emit(
        ctx,
        &json!({ "updated": updated, "up_to_date": current }),
        || {
            let p = Paint::out();
            let mut s = String::new();
            for r in &updated {
                s += &format!(
                    "{} Updated `{}` to {}\n",
                    p.mark_ok(),
                    r["name"].as_str().unwrap_or_default(),
                    short(r["to"].as_str().unwrap_or_default())
                );
            }
            for n in &current {
                s += &format!("{} `{n}` is up to date\n", p.mark_ok());
            }
            s
        },
    )
}

fn rm(ctx: &Ctx, name: &str, dry_run: bool) -> Result<()> {
    if !registry::profiles()?.contains_key(name) {
        return Err(unknown(name));
    }
    let dir = registry::profile_dir(name)?;
    if dry_run {
        return emit(
            ctx,
            &json!({ "dry_run": true, "would_remove": name, "dir": dir }),
            || {
                format!(
                    "would remove `{name}`  {}\n",
                    Paint::out().dim(&dir.display().to_string())
                )
            },
        );
    }
    if dir.exists() {
        std::fs::remove_dir_all(&dir)?;
    }
    registry::forget(name)?;
    trust::forget(&registry::trust_key(name))?;
    emit(ctx, &json!({ "removed": name }), || {
        format!("{} Removed `{name}`\n", Paint::out().mark_ok())
    })
}
