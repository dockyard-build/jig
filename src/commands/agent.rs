//! `jig agent`: coding agents working in parallel, each in its own worktree with its own ports.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use clap::Subcommand;
use serde_json::{Value, json};

use crate::agents::status::{self, Status};
use crate::agents::{self, Record, runtime};
use crate::agents::{hooks, launch};
use crate::commands::{gh, tasks};
use crate::config::Config;
use crate::output::{self, Ctx, JigError, emit};
use crate::paths::{self, Project};
use crate::providers::{Context, Kind, Request};
use crate::ui::{self, Paint};
use crate::util::{git as run_git, printable};
use crate::{brand, git, ports, trust, worktree};

const DEFAULT_IDLE_MINUTES: u64 = 5;
const MERGE_METHODS: &[&str] = &["squash", "merge", "rebase"];

#[derive(Subcommand)]
pub enum Action {
    /// Start an agent on a task in a new worktree (branch `agent/<name>`) with its own ports
    New {
        /// What the agent should do (passed to it as its prompt)
        task: String,
        /// Agent provider (default: config `agent.default`)
        #[arg(long)]
        agent: Option<String>,
        /// Run unattended with the agent's headless mode
        #[arg(long)]
        auto: bool,
        /// Start the branch from this ref (default: the base branch)
        #[arg(long)]
        from: Option<String>,
        /// Name for the agent (default: from the task)
        #[arg(long)]
        name: Option<String>,
        /// Print the plan and the command, create nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// List agents with their status, changes, ports and age
    Ls,
    /// Attach to an agent's session (or follow its log when it runs without tmux)
    Attach { name: String },
    /// Print an agent's log
    Logs {
        name: String,
        /// Keep printing new output until Ctrl-C
        #[arg(short, long)]
        follow: bool,
        /// How many lines from the end
        #[arg(short = 'n', long, default_value_t = 200)]
        lines: usize,
    },
    /// Stop an agent (its worktree stays)
    Stop {
        name: String,
        /// Show what would happen, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Show what an agent changed compared with where it started, and run the checks
    Review {
        name: String,
        /// Run the checks even when the agent changed build files (package.json, Makefile, ...)
        #[arg(long)]
        check: bool,
    },
    /// Push an agent's branch and open a pull request (needs `gh`)
    Pr {
        name: String,
        /// Open the PR as a draft
        #[arg(long)]
        draft: bool,
        /// Show what would happen, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Merge an agent's open pull request (`git.merge_method`, default squash; needs `gh`)
    Merge {
        name: String,
        /// Show what would happen, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop an agent, free its ports, remove its worktree, and delete its branch if merged
    Rm {
        name: String,
        /// Remove even with uncommitted changes
        #[arg(long)]
        force: bool,
        /// Also delete an unmerged branch (needs --force)
        #[arg(long)]
        delete_branch: bool,
        /// Show what would happen, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Make coding agents create and clean worktrees through jig (hooks and a skill)
    Hooks {
        #[command(subcommand)]
        action: HooksAction,
    },
}

#[derive(Subcommand)]
pub enum HooksAction {
    /// Install the hooks and skill (re-running is safe)
    Install {
        #[arg(value_enum, default_value_t = Which::All)]
        agent: Which,
        /// Show the files it would write, write nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove exactly what install added
    Uninstall {
        #[arg(value_enum, default_value_t = Which::All)]
        agent: Which,
        /// Show the files it would change, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Which agents have jig's hooks installed, and where
    Status,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Which {
    Claude,
    Codex,
    All,
}

impl Which {
    fn agents(self) -> Vec<hooks::Agent> {
        match self {
            Which::Claude => vec![hooks::Agent::Claude],
            Which::Codex => vec![hooks::Agent::Codex],
            Which::All => hooks::Agent::ALL.to_vec(),
        }
    }
}

fn run_hooks(ctx: &Ctx, action: HooksAction) -> Result<()> {
    let (agents, dry_run, install) = match action {
        HooksAction::Status => {
            let all = hooks::Agent::ALL
                .into_iter()
                .map(hooks::status)
                .collect::<Result<Vec<_>>>()?;
            return emit(ctx, &json!({ "agents": all }), || {
                let p = Paint::out();
                let shown = |f: &Option<std::path::PathBuf>| {
                    f.as_ref()
                        .map_or_else(|| p.dim("not installed"), |f| f.display().to_string())
                };
                let rows: Vec<Vec<String>> = all
                    .iter()
                    .map(|s| vec![s.agent.to_string(), shown(&s.hooks), shown(&s.skill)])
                    .collect();
                format!("{}\n", ui::table(p, &["agent", "hooks", "skill"], &rows))
            });
        }
        HooksAction::Install { agent, dry_run } => (agent.agents(), dry_run, true),
        HooksAction::Uninstall { agent, dry_run } => (agent.agents(), dry_run, false),
    };
    let changes = agents
        .into_iter()
        .map(|a| {
            if install {
                hooks::install(a, dry_run)
            } else {
                hooks::uninstall(a, dry_run)
            }
        })
        .collect::<Result<Vec<_>>>()?;
    let key = if install { "installed" } else { "uninstalled" };
    emit(ctx, &json!({ key: changes, "dry_run": dry_run }), || {
        let verb = match (install, dry_run) {
            (true, true) => "would write",
            (true, false) => "wrote",
            (false, true) => "would remove from",
            (false, false) => "removed from",
        };
        let p = Paint::out();
        let mut s = String::new();
        for c in &changes {
            if c.files.is_empty() {
                s += &format!("{} {}  {}\n", p.dim("-"), c.agent, p.dim("nothing to do"));
            }
            for f in &c.files {
                let mark = if dry_run { p.dim("-") } else { p.mark_ok() };
                s += &format!("{mark} {}  {} {}\n", c.agent, p.dim(verb), f.display());
            }
            if let Some(n) = &c.note {
                s += &format!("{} {}  {n}\n", p.mark_warn(), c.agent);
            }
        }
        s
    })
}

fn project() -> Result<Project> {
    paths::project(&std::env::current_dir()?)
}

pub fn run(ctx: &Ctx, action: Action) -> Result<()> {
    if let Action::Hooks { action } = action {
        return run_hooks(ctx, action);
    }
    let project = project()?;
    match action {
        Action::New {
            task,
            agent,
            auto,
            from,
            name,
            dry_run,
        } => new(
            ctx,
            &project,
            &task,
            agent,
            auto,
            from.as_deref(),
            name,
            dry_run,
        ),
        Action::Ls => ls(ctx, &project),
        Action::Attach { name } => attach(ctx, &project, &name),
        Action::Logs {
            name,
            follow,
            lines,
        } => {
            let rec = agents::get(&project, &name)?;
            if ctx.json && follow {
                return Err(no_stream());
            }
            let text = runtime::tail(&rec.log, lines)?;
            if ctx.json && !follow {
                return emit(
                    ctx,
                    &json!({ "name": name, "log": rec.log, "text": text }),
                    String::new,
                );
            }
            print!("{text}");
            if follow {
                let len = std::fs::metadata(&rec.log).map_or(0, |m| m.len());
                runtime::follow(&rec.log, len)?;
            }
            Ok(())
        }
        Action::Stop { name, dry_run } => {
            let rec = agents::get(&project, &name)?;
            if dry_run {
                return emit(
                    ctx,
                    &json!({ "dry_run": true, "would_stop": name, "session": rec.session, "pid": rec.pid }),
                    || format!("{}\n", Paint::out().dim(&format!("would stop {name}"))),
                );
            }
            let was = runtime::stop(rec.session.as_deref(), rec.pid, rec.pid_id.as_deref())?;
            emit(ctx, &json!({ "name": name, "stopped": was }), || {
                let p = Paint::out();
                if was {
                    format!("{} stopped {name}\n", p.mark_ok())
                } else {
                    format!("{} {name} was not running\n", p.mark_warn())
                }
            })
        }
        Action::Review { name, check } => review(ctx, &project, &name, check),
        Action::Pr {
            name,
            draft,
            dry_run,
        } => {
            let rec = agents::get(&project, &name)?;
            let base = pr_base(&project, &rec.from)?;
            if dry_run {
                return emit(
                    ctx,
                    &json!({ "dry_run": true, "would_push": rec.branch, "base": base, "draft": draft }),
                    || {
                        format!(
                            "{}\n",
                            Paint::out().dim(&format!(
                                "would push {} and open a PR into {base}",
                                rec.branch
                            ))
                        )
                    },
                );
            }
            git::require_gh()?;
            let (url, created) = gh::push_and_open(&rec.worktree, &rec.branch, &base, draft)?;
            emit(
                ctx,
                &json!({ "name": name, "url": url, "created": created }),
                || format!("{url}\n"),
            )
        }
        Action::Merge { name, dry_run } => merge(ctx, &project, &name, dry_run),
        Action::Rm {
            name,
            force,
            delete_branch,
            dry_run,
        } => rm(ctx, &project, &name, force, delete_branch, dry_run),
        Action::Hooks { .. } => unreachable!("handled before the project lookup"),
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Is `name` free: no agent, branch or worktree directory uses it?
fn free(project: &Project, cfg: &Config, existing: &[String], name: &str) -> Result<bool> {
    let branch = agents::branch_for(name);
    let root = worktree::main_root(project);
    Ok(!existing.iter().any(|n| n == name)
        && !git::git_ok(
            &root,
            &[
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{branch}"),
            ],
        )?
        && !worktree::path_for(cfg, project, &branch).exists())
}

fn pick_name(project: &Project, cfg: &Config, task: &str, name: Option<String>) -> Result<String> {
    let existing: Vec<String> = agents::all(project)?.into_keys().collect();
    if let Some(n) = name {
        if !agents::valid_name(&n) {
            return Err(JigError::new(
                "usage",
                format!("agent name `{n}` must be lowercase letters, digits and `-` (at most 40)"),
            )
            .into());
        }
        if !free(project, cfg, &existing, &n)? {
            return Err(
                JigError::new("agent_exists", format!("`{n}` is already taken"))
                    .with_hint("pick another --name")
                    .into(),
            );
        }
        return Ok(n);
    }
    let base = agents::slug(task);
    for i in 1.. {
        let n = if i == 1 {
            base.clone()
        } else {
            format!("{base}-{i}")
        };
        if free(project, cfg, &existing, &n)? {
            return Ok(n);
        }
    }
    unreachable!("names run out after the integers do")
}

/// jig.toml defines commands `agent new` would run.
fn defines_commands(project: &Project) -> Result<bool> {
    let t = trust::load_toml(project)?;
    let setup = t
        .get("worktree")
        .and_then(|w| w.as_table())
        .is_some_and(|w| w.contains_key("setup"));
    Ok(setup || t.contains_key("run"))
}

#[allow(clippy::too_many_arguments)]
fn new(
    ctx: &Ctx,
    project: &Project,
    task: &str,
    agent: Option<String>,
    auto: bool,
    from: Option<&str>,
    name: Option<String>,
    dry_run: bool,
) -> Result<()> {
    if task.trim().is_empty() {
        return Err(JigError::new("usage", "the task is empty").into());
    }
    // The task is passed to the agent CLI as an argument: one starting with `-` would be a flag.
    if task.trim_start().starts_with('-') {
        return Err(JigError::new("usage", "the task can't start with `-`")
            .with_hint("reword it, e.g. start with a verb")
            .into());
    }
    // Before anything is created: a non-TTY on an untrusted repo fails here.
    if !dry_run && defines_commands(project)? {
        trust::require(ctx, project)?;
    }
    let mut cfg = Config::load(project)?;
    let agent = match agent {
        Some(a) => a,
        None => launch::default_agent(ctx, &mut cfg, project)?,
    };
    let (provider, origin) = launch::resolve(ctx, &cfg, project, &agent)?;
    let mode = launch::mode(&cfg, &agent, auto);
    launch::check_mode(provider.as_ref(), mode)?;
    let name = pick_name(project, &cfg, task, name)?;
    let branch = agents::branch_for(&name);
    let use_tmux = runtime::tmux_available();
    let runtime_label = if use_tmux { "tmux" } else { "detached" };

    if dry_run {
        let plan = worktree::plan(project, &cfg, &branch, from, true)?;
        let spec = launch::spec(
            ctx,
            &cfg,
            project,
            provider.as_ref(),
            &origin,
            task,
            mode,
            &plan.dir,
            None,
            true,
        )?;
        let doc = json!({
            "dry_run": true,
            "name": name,
            "agent": agent,
            "mode": mode,
            "branch": branch,
            "from": plan.from,
            "worktree": plan.dir,
            "setup": plan.setup,
            "runtime": runtime_label,
            "argv": spec.argv,
        });
        return emit(ctx, &doc, || {
            let p = Paint::out();
            let rows = [
                ("worktree", plan.dir.display().to_string()),
                ("branch", format!("{branch}  from {}", plan.from)),
                (
                    "run",
                    format!(
                        "{}  {}",
                        p.dim(&format!("({runtime_label}, {mode})")),
                        shlex::try_join(spec.argv.iter().map(String::as_str)).unwrap_or_default()
                    ),
                ),
            ];
            let mut s = format!("{}\n", p.title("agent new", &format!("{name}, dry run")));
            for (l, v) in rows {
                s += &format!("  {}\n", p.row(l, 8, &v));
            }
            s
        });
    }

    let wt = worktree::create(ctx, project, &branch, from)?;
    let started = (|| -> Result<(Record, ports::Block)> {
        let block = ports::block_for(project, &branch)?;
        let spec = launch::spec(
            ctx,
            &cfg,
            project,
            provider.as_ref(),
            &origin,
            task,
            mode,
            &wt.path,
            Some(block.base),
            false,
        )?;
        let dir = agents::dir(project)?;
        std::fs::create_dir_all(&dir)?;
        let log = dir.join(format!("{name}.log"));
        let mut env = ports::env(&block);
        env.extend(spec.env.iter().cloned());
        if spec.prompt_file {
            let f = dir.join(format!("{name}.prompt"));
            std::fs::write(&f, task)?;
            env.push((
                format!("{}PROMPT_FILE", brand::ENV_PREFIX),
                f.to_string_lossy().into_owned(),
            ));
        }
        let cwd = spec.cwd.clone().unwrap_or_else(|| wt.path.clone());
        let rec_exit = log.with_extension("exit");
        let s = runtime::start(
            &agents::session_name(project, &name),
            &cwd,
            &spec.argv,
            &env,
            &log,
            &rec_exit,
        )?;
        let rec = Record {
            agent: agent.clone(),
            mode,
            branch: branch.clone(),
            worktree: wt.path.clone(),
            session: s.session,
            pid: s.pid,
            pid_id: s.pid_id,
            log,
            created_at: worktree::now_rfc3339(),
            created_unix: now_unix(),
            task: task.to_string(),
            from: wt.from.clone(),
        };
        if let Err(e) = agents::insert(project, &name, &rec) {
            // Untracked, it could never be stopped later.
            if let Err(e2) = runtime::stop(rec.session.as_deref(), rec.pid, rec.pid_id.as_deref()) {
                eprintln!(
                    "{} couldn't stop the agent: {e2:#}",
                    Paint::err().mark_warn()
                );
            }
            return Err(e);
        }
        let mut who = serde_json::Map::new();
        who.insert("created_by".into(), json!(format!("agent:{agent}")));
        if let Some(s) = &rec.session {
            who.insert("session".into(), json!(s));
        }
        if let Err(e) = worktree::tag(project, &branch, who) {
            eprintln!(
                "{} couldn't record who made the worktree: {e:#}",
                Paint::err().mark_warn()
            );
        }
        Ok((rec, block))
    })();
    let (rec, block) = match started {
        Ok(x) => x,
        Err(e) => {
            // Nothing is running: don't leave a worktree, port block or files behind.
            if let Err(e2) = worktree::remove_with(ctx, project, &branch, true, false, false) {
                eprintln!(
                    "{} couldn't remove {}: {e2:#}",
                    Paint::err().mark_warn(),
                    wt.path.display()
                );
            }
            remove_files(project, &name);
            return Err(e);
        }
    };
    let attach = format!("{} agent attach {name}", brand::BIN);
    let mut v = serde_json::to_value(&rec)?;
    v["name"] = json!(name);
    v["ports"] = json!(block);
    v["attach"] = json!(attach);
    emit(ctx, &v, || {
        let p = Paint::out();
        let mut s = format!(
            "{} started {name}  {}\n",
            p.mark_ok(),
            p.dim(&format!("({agent}, {mode})"))
        );
        s += &format!(
            "  {}\n",
            p.row("worktree", 8, &rec.worktree.display().to_string())
        );
        s += &format!("  {}\n", p.row("ports", 8, &block.range().to_string()));
        s += &format!("\n{}\n", p.next(&attach));
        s
    })
}

fn idle(cfg: &Config) -> Duration {
    let mins = cfg
        .get_str("agent.idle_minutes")
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_IDLE_MINUTES);
    Duration::from_secs(mins * 60)
}

fn age(secs: u64) -> String {
    match secs {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s if s < 86_400 => format!("{}h", s / 3600),
        s => format!("{}d", s / 86_400),
    }
}

fn status_of(ctx: &Ctx, cfg: &Config, project: &Project, rec: &Record) -> Status {
    let resolved = launch::resolve(ctx, cfg, project, &rec.agent).ok();
    let req = |params: Value| {
        Request::new(
            Kind::Agent,
            "status",
            params,
            Context::new(ctx, project, false),
        )
    };
    status::status(
        rec,
        resolved.as_ref().map(|(p, o)| (p.as_ref(), o)),
        req,
        idle(cfg),
    )
}

fn ls(ctx: &Ctx, project: &Project) -> Result<()> {
    let cfg = Config::load(project)?;
    let blocks = ports::blocks(project).unwrap_or_default();
    let now = now_unix();
    let rows: Vec<Value> = agents::all(project)?
        .into_iter()
        .map(|(name, rec)| {
            let st = status_of(ctx, &cfg, project, &rec);
            let changed = git::changes(&rec.worktree).ok().map(|c| c.len());
            let block = blocks
                .iter()
                .find(|(n, _)| *n == rec.branch)
                .map(|(_, b)| *b);
            json!({
                "name": name,
                "agent": rec.agent,
                "mode": rec.mode,
                "branch": rec.branch,
                "status": st.state,
                "detail": st.detail,
                "changed": changed,
                "ports": block,
                "age_secs": now.saturating_sub(rec.created_unix),
                "worktree": rec.worktree,
                "session": rec.session,
                "pid": rec.pid,
            })
        })
        .collect();
    emit(ctx, &json!({ "agents": rows }), || {
        let p = Paint::out();
        if rows.is_empty() {
            return format!("{}\n", p.title("agents", "none running"));
        }
        let cells: Vec<Vec<String>> = rows
            .iter()
            .map(|r| {
                let status = printable(r["status"].as_str().unwrap_or("")).into_owned();
                let status = match status.as_str() {
                    "working" => p.ok(&status),
                    "failed" => p.bad(&status),
                    "waiting" => p.warn(&status),
                    "done" => p.dim(&status),
                    _ => status,
                };
                vec![
                    printable(r["name"].as_str().unwrap_or("")).into_owned(),
                    printable(r["agent"].as_str().unwrap_or("")).into_owned(),
                    r["mode"].as_str().unwrap_or("").to_string(),
                    printable(r["branch"].as_str().unwrap_or("")).into_owned(),
                    status,
                    r["changed"]
                        .as_u64()
                        .map_or("?".into(), |n| format!("{n} changed")),
                    r["ports"]["base"].as_u64().map_or("-".into(), |b| {
                        format!("{b}-{}", b + r["ports"]["size"].as_u64().unwrap_or(1) - 1)
                    }),
                    age(r["age_secs"].as_u64().unwrap_or(0)),
                ]
            })
            .collect();
        let header = [
            "name", "agent", "mode", "branch", "status", "changes", "ports", "age",
        ];
        format!("{}\n", ui::table(p, &header, &cells))
    })
}

fn no_stream() -> anyhow::Error {
    JigError::new("usage", "--json can't stream an agent's output")
        .with_hint("drop --json, or use `agent logs <name>` without -f")
        .into()
}

fn attach(ctx: &Ctx, project: &Project, name: &str) -> Result<()> {
    let rec = agents::get(project, name)?;
    if ctx.json {
        return Err(no_stream());
    }
    if let Some(s) = &rec.session {
        if runtime::session_alive(s) {
            return runtime::attach(s);
        }
        eprintln!(
            "{}",
            Paint::err().dim(&format!("{name}'s tmux session has ended; its log:"))
        );
        print!("{}", runtime::tail(&rec.log, 200)?);
        return Ok(());
    }
    eprintln!(
        "{}",
        Paint::err().dim(&format!(
            "{name} runs without tmux; following {} (Ctrl-C to stop)",
            rec.log.display()
        ))
    );
    runtime::follow(&rec.log, 0)
}

/// Files that decide what the checks run: an agent changing one could run anything.
const BUILD_FILES: &[&str] = &[
    "package.json",
    "Makefile",
    "GNUmakefile",
    "makefile",
    "Cargo.toml",
    "go.mod",
    brand::PROJECT_FILE,
];

/// May the checks run? Yes unless the agent changed build files; then only with `--check` or a
/// yes at a terminal after seeing the commands.
fn checks_allowed(ctx: &Ctx, project: &Project, files: &[String], forced: bool) -> Result<bool> {
    let changed = files.iter().any(|f| {
        let base = f.rsplit('/').next().unwrap_or(f);
        BUILD_FILES.contains(&base)
    });
    if !changed || forced {
        return Ok(true);
    }
    if !ctx.interactive {
        eprintln!(
            "{} check skipped: build files changed on the agent branch (use --check to run)",
            Paint::err().mark_warn()
        );
        return Ok(false);
    }
    eprintln!(
        "{} the agent changed build files; the checks would run:",
        Paint::err().mark_warn()
    );
    for l in tasks::check_lines(ctx, project)? {
        eprintln!("  {}", Paint::err().dim(&l));
    }
    let yes = output::confirm(ctx, "Run them")?;
    if !yes {
        eprintln!("{}", Paint::err().dim("check skipped"));
    }
    Ok(yes)
}

fn review(ctx: &Ctx, project: &Project, name: &str, force_check: bool) -> Result<()> {
    let rec = agents::get(project, name)?;
    let range = format!("{}...HEAD", rec.from);
    let stat = run_git(&["diff", "--stat", &range], &rec.worktree)?;
    let files: Vec<String> = run_git(&["diff", "--name-only", &range], &rec.worktree)?
        .lines()
        .map(String::from)
        .collect();
    let uncommitted: Vec<String> = git::changes(&rec.worktree)?
        .into_iter()
        .map(|c| c.path)
        .collect();
    let mut doc = json!({
        "name": name,
        "base": rec.from,
        "stat": stat,
        "files": files,
        "uncommitted": uncommitted,
    });
    // The checks run in the agent's worktree; a project with none (or untrusted ones) only
    // loses this section, not the review.
    let check = || {
        let r = paths::project(&rec.worktree).and_then(|p| {
            // Uncommitted (and untracked) edits run too, so they count as changes.
            let touched: Vec<String> = files.iter().chain(&uncommitted).cloned().collect();
            if !checks_allowed(ctx, &p, &touched, force_check)? {
                return Ok(None);
            }
            tasks::check(ctx, &p, &[]).map(Some)
        });
        r.unwrap_or_else(|e| {
            eprintln!("{} check skipped: {e:#}", Paint::err().mark_warn());
            None
        })
    };
    if ctx.json {
        doc["check"] = json!(check());
    }
    emit(ctx, &doc, || {
        let p = Paint::out();
        let mut s = format!("{}\n", p.title("agent review", name));
        if stat.is_empty() {
            s += &format!("  {}\n", p.dim(&format!("no commits since {}", rec.from)));
        } else {
            for l in stat.lines() {
                s += &format!("  {l}\n");
            }
        }
        if !uncommitted.is_empty() {
            s += &format!("\n{}\n", p.heading("Uncommitted"));
            for f in &uncommitted {
                s += &format!("  {f}\n");
            }
        }
        s
    })?;
    if !ctx.json
        && let Some(r) = check()
    {
        print!("{}", r.table());
    }
    Ok(())
}

/// The branch a PR for an agent started from `from` targets: `from` as a local branch name
/// (`origin/main` → `main`), else the repo's default branch.
fn pr_base(project: &Project, from: &str) -> Result<String> {
    let root = worktree::main_root(project);
    let name = from.strip_prefix("origin/").unwrap_or(from);
    if git::git_ok(
        &root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )? {
        return Ok(name.to_string());
    }
    git::base_branch(&root)
}

fn merge(ctx: &Ctx, project: &Project, name: &str, dry_run: bool) -> Result<()> {
    let rec = agents::get(project, name)?;
    git::require_gh()?;
    let cfg = Config::load(project)?;
    let method = cfg
        .get_str("git.merge_method")
        .unwrap_or_else(|| "squash".into());
    if !MERGE_METHODS.contains(&method.as_str()) {
        return Err(JigError::new(
            "invalid_config",
            format!(
                "git.merge_method must be one of {}",
                MERGE_METHODS.join(", ")
            ),
        )
        .into());
    }
    let root = worktree::main_root(project);
    let Some(url) = git::open_pr(&root, &rec.branch) else {
        return Err(
            JigError::new("no_pr", format!("{name} has no open pull request"))
                .with_hint(format!("{} agent pr {name}", brand::BIN))
                .into(),
        );
    };
    if dry_run {
        return emit(
            ctx,
            &json!({ "dry_run": true, "would_merge": url, "method": method }),
            || {
                format!(
                    "{}\n",
                    Paint::out().dim(&format!("would merge {url} ({method})"))
                )
            },
        );
    }
    git::gh(
        &root,
        &[
            "pr",
            "merge",
            &url,
            &format!("--{method}"),
            "--delete-branch",
        ],
    )?;
    emit(
        ctx,
        &json!({ "name": name, "url": url, "method": method }),
        || format!("{} merged {url}\n", Paint::out().mark_ok()),
    )
}

/// The agent's log, exit code and prompt files.
fn remove_files(project: &Project, name: &str) {
    if let Ok(d) = agents::dir(project) {
        for ext in ["log", "exit", "prompt"] {
            let _ = std::fs::remove_file(d.join(format!("{name}.{ext}")));
        }
    }
}

fn rm(
    ctx: &Ctx,
    project: &Project,
    name: &str,
    force: bool,
    delete_branch: bool,
    dry_run: bool,
) -> Result<()> {
    if delete_branch && !force {
        return Err(JigError::new("usage", "--delete-branch needs --force").into());
    }
    let rec = agents::get(project, name)?;
    let root = worktree::main_root(project);
    let wt_exists = worktree::find(project, &rec.branch).is_ok();
    // Refuse (dirty, or you're inside it) before stopping anything.
    if wt_exists {
        worktree::remove_with(ctx, project, &rec.branch, force, true, true)?;
    }
    if dry_run {
        let wt = wt_exists.then_some(&rec.worktree);
        return emit(
            ctx,
            &json!({ "dry_run": true, "would_remove": name, "worktree": wt, "branch": rec.branch }),
            || {
                format!(
                    "{}\n",
                    Paint::out().dim(&format!("would stop and remove {name}"))
                )
            },
        );
    }
    runtime::stop(rec.session.as_deref(), rec.pid, rec.pid_id.as_deref())?;
    if wt_exists {
        worktree::remove_with(ctx, project, &rec.branch, force, true, false)?;
    } else {
        ports::release(project, &rec.branch)?;
    }

    let b = &rec.branch;
    let tip = git::rev_parse(&root, &format!("refs/heads/{b}")).ok();
    let base = git::base_branch(&root).ok();
    let git_merged = tip.is_some()
        && [Some(rec.from.as_str()), base.as_deref()]
            .into_iter()
            .flatten()
            .any(|into| git::is_merged(&root, b, into).unwrap_or(false));
    let pr_merged = !git_merged
        && git::gh_available()
        && tip.as_deref().is_some_and(|t| git::pr_merged(&root, b, t));
    let branch_deleted = if tip.is_none() {
        false
    } else if git_merged || pr_merged || delete_branch {
        // -D only where git can't see the merge (squash) or you asked; else git re-checks.
        let flag = if git_merged { "-d" } else { "-D" };
        match run_git(&["branch", flag, b], &root) {
            Ok(_) => true,
            Err(e) => {
                eprintln!("{} kept branch {b}: {e:#}", Paint::err().mark_warn());
                false
            }
        }
    } else {
        eprintln!(
            "{} kept branch {b}: not merged (`{} agent pr {name}` opens a PR; `--force --delete-branch` deletes it)",
            Paint::err().mark_warn(),
            brand::BIN
        );
        false
    };
    agents::remove(project, name)?;
    remove_files(project, name);
    emit(
        ctx,
        &json!({ "removed": name, "branch": b, "branch_deleted": branch_deleted }),
        || {
            format!(
                "{} removed {name}{}\n",
                Paint::out().mark_ok(),
                if branch_deleted {
                    format!(" and branch {b}")
                } else {
                    String::new()
                }
            )
        },
    )
}
