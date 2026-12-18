//! `jig run|check|build|test`: the project's own commands (trusted jig.toml) or detected ones.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::Instant;

use anyhow::Result;
use clap::Args;
use serde::Serialize;

use crate::detect::{self, StackKind};
use crate::output::{Ctx, JigError, emit};
use crate::paths::{self, Project};
use crate::{brand, ports, trust, worktree};

#[derive(Args)]
pub struct Opts {
    /// Print the commands that would run and stop
    #[arg(long)]
    dry_run: bool,
    /// Extra arguments appended to the (last) command, after `--`
    #[arg(last = true)]
    args: Vec<String>,
}

#[derive(Args)]
pub struct CheckOpts {
    /// Run only these steps (comma separated names, or 1-based positions)
    #[arg(long, value_delimiter = ',')]
    only: Vec<String>,
    /// Print the commands that would run and stop
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Task {
    Run,
    Check,
    Build,
    Test,
}

impl Task {
    fn key(self) -> &'static str {
        match self {
            Task::Run => "run",
            Task::Check => "check",
            Task::Build => "build",
            Task::Test => "test",
        }
    }
}

struct Step {
    name: String,
    argv: Vec<String>,
    /// Extra args need a `--` first (`npm run x -- ...`, `cargo run -- ...`).
    sep: bool,
}

impl Step {
    fn new(name: &str, argv: &[&str], sep: bool) -> Step {
        Step {
            name: name.to_string(),
            argv: argv.iter().map(|s| s.to_string()).collect(),
            sep,
        }
    }
}

#[derive(Serialize)]
struct StepResult {
    name: String,
    argv: Vec<String>,
    ok: bool,
    exit_code: Option<i32>,
    duration_ms: u64,
}

#[derive(Serialize)]
pub struct Report {
    steps: Vec<StepResult>,
    ok: bool,
}

impl Report {
    pub fn ok(&self) -> bool {
        self.ok
    }

    /// The summary table `check` prints.
    pub fn table(&self) -> String {
        let w = self.steps.iter().map(|s| s.name.len()).max().unwrap_or(0);
        let mut out = String::new();
        for s in &self.steps {
            out += &format!(
                "{:<w$}  {:<4}  {:.1}s\n",
                s.name,
                if s.ok { "ok" } else { "FAIL" },
                s.duration_ms as f64 / 1000.0
            );
        }
        out
    }
}

fn invalid(key: &str, why: &str) -> anyhow::Error {
    JigError::new(
        "invalid_config",
        format!("{} `{key}` {why}", brand::PROJECT_FILE),
    )
    .into()
}

/// The commands from the project file's `key`: one string, or (unless `single`) an array.
fn configured(key: &str, v: &toml::Value, single: bool) -> Result<Vec<Vec<String>>> {
    let items: Vec<&toml::Value> = match v {
        toml::Value::Array(a) if !single => a.iter().collect(),
        v => vec![v],
    };
    let what = if single {
        "must be one command string"
    } else {
        "must be a command string or an array of them"
    };
    items
        .into_iter()
        .map(|i| {
            let s = i.as_str().ok_or_else(|| invalid(key, what))?;
            match shlex::split(s) {
                Some(argv) if !argv.is_empty() => Ok(argv),
                _ => Err(invalid(
                    key,
                    &format!("has a command that can't be parsed: {s}"),
                )),
            }
        })
        .collect()
}

/// `check` label: the word after the program, skipping a `run` (`pnpm run lint` -> `lint`).
fn label(argv: &[String]) -> String {
    match &argv[1..] {
        [r, x, ..] if r == "run" => x.clone(),
        [x, ..] => x.clone(),
        [] => argv[0].clone(),
    }
}

fn has_make_target(root: &Path, target: &str) -> bool {
    std::fs::read_to_string(root.join("Makefile")).is_ok_and(|s| {
        s.lines().any(|l| {
            l.strip_prefix(target)
                .and_then(|r| r.strip_prefix(':'))
                .is_some_and(|r| !r.starts_with('='))
        })
    })
}

/// Commands inferred from the project's files; empty when nothing matches.
fn detected(task: Task, root: &Path) -> Result<Vec<Step>> {
    let stack = detect::detect(root)?;
    if stack.kind == StackKind::Node {
        let pm = stack.package_manager.as_deref().unwrap_or("npm");
        let has: Vec<&str> = match task {
            Task::Run => ["dev", "start"].into(),
            Task::Check => ["typecheck", "lint", "test"].into(),
            Task::Build => ["build"].into(),
            Task::Test => ["test"].into(),
        };
        let mut found = has.into_iter().filter(|s| stack.scripts.contains_key(*s));
        let scripts: Vec<&str> = if task == Task::Run {
            found.next().into_iter().collect()
        } else {
            found.collect()
        };
        if !scripts.is_empty() {
            return Ok(scripts
                .into_iter()
                .map(|s| Step::new(s, &[pm, "run", s], pm == "npm"))
                .collect());
        }
    }
    if root.join("Cargo.toml").exists() {
        return Ok(match task {
            Task::Run => vec![Step::new("run", &["cargo", "run"], true)],
            Task::Check => vec![
                Step::new(
                    "lint",
                    &["cargo", "clippy", "--all-targets", "--", "-D", "warnings"],
                    false,
                ),
                Step::new("test", &["cargo", "test"], false),
            ],
            Task::Build => vec![Step::new("build", &["cargo", "build", "--release"], false)],
            Task::Test => vec![Step::new("test", &["cargo", "test"], false)],
        });
    }
    if root.join("go.mod").exists() {
        return Ok(match task {
            Task::Run => vec![Step::new("run", &["go", "run", "."], false)],
            Task::Check => vec![
                Step::new("lint", &["go", "vet", "./..."], false),
                Step::new("test", &["go", "test", "./..."], false),
            ],
            Task::Build => vec![Step::new("build", &["go", "build", "./..."], false)],
            Task::Test => vec![Step::new("test", &["go", "test", "./..."], false)],
        });
    }
    let targets: &[&str] = match task {
        Task::Run => &["dev", "run"],
        Task::Check => &["check", "lint"],
        Task::Build => &["build"],
        Task::Test => &["test"],
    };
    Ok(targets
        .iter()
        .find(|t| has_make_target(root, t))
        .map(|t| Step::new(t, &["make", t], false))
        .into_iter()
        .collect())
}

/// The steps for `task`: the project file's (after trust), else detected.
fn plan(ctx: &Ctx, project: &Project, task: Task) -> Result<Vec<Step>> {
    let table = trust::load_toml(project)?;
    if let Some(v) = table.get(task.key()) {
        trust::require_table(ctx, project, &table, &mut std::io::stdin().lock())?;
        return Ok(configured(task.key(), v, task == Task::Run)?
            .into_iter()
            .map(|argv| Step {
                name: label(&argv),
                argv,
                sep: false,
            })
            .collect());
    }
    let steps = detected(task, &project.root)?;
    if steps.is_empty() {
        return Err(
            JigError::new("no_command", format!("nothing to {} here", task.key()))
                .with_hint(format!(
                    "add \"{} = ...\" to {}",
                    task.key(),
                    brand::PROJECT_FILE
                ))
                .into(),
        );
    }
    Ok(steps)
}

/// Name of the worktree `root` is in ("." for the main checkout).
fn worktree_name(project: &Project) -> String {
    worktree::list(project)
        .ok()
        .and_then(|all| {
            all.into_iter()
                .filter(|w| project.root.starts_with(&w.path))
                .max_by_key(|w| w.path.components().count())
                .map(|w| if w.main { ".".into() } else { w.name })
        })
        .unwrap_or_else(|| ".".into())
}

fn port_block(project: &Project) -> Result<ports::Block> {
    ports::block_for(project, &worktree_name(project))
}

/// Replace `{{port}}` (the only variable) in every token.
fn substitute(steps: &mut [Step], project: &Project) -> Result<()> {
    if !steps
        .iter()
        .any(|s| s.argv.iter().any(|a| a.contains("{{port}}")))
    {
        return Ok(());
    }
    let port = port_block(project)?.base.to_string();
    for a in steps.iter_mut().flat_map(|s| s.argv.iter_mut()) {
        *a = a.replace("{{port}}", &port);
    }
    Ok(())
}

fn append_args(steps: &mut [Step], extra: &[String]) {
    if let Some(last) = steps.last_mut().filter(|_| !extra.is_empty()) {
        if last.sep {
            last.argv.push("--".into());
        }
        last.argv.extend_from_slice(extra);
    }
}

fn dry_run(ctx: &Ctx, steps: &[Step]) -> Result<()> {
    let doc = serde_json::json!({
        "steps": steps.iter().map(|s| serde_json::json!({"name": s.name, "argv": s.argv})).collect::<Vec<_>>(),
    });
    emit(ctx, &doc, || {
        steps
            .iter()
            .map(|s| {
                format!(
                    "{}\n",
                    shlex::try_join(s.argv.iter().map(String::as_str)).unwrap_or_default()
                )
            })
            .collect()
    })
}

fn command(argv: &[String], dir: &Path, env: &[(String, String)], ctx: &Ctx) -> Command {
    let mut c = Command::new(&argv[0]);
    c.args(&argv[1..])
        .current_dir(dir)
        .envs(env.iter().cloned());
    if ctx.json {
        // stdout belongs to the JSON document.
        c.stdout(Stdio::from(std::io::stderr()));
    }
    c
}

fn run_step(step: &Step, dir: &Path, env: &[(String, String)], ctx: &Ctx) -> StepResult {
    let start = Instant::now();
    let status = command(&step.argv, dir, env, ctx).status();
    let (ok, exit_code) = match status {
        Ok(s) => (s.success(), s.code()),
        Err(e) => {
            let prog = &step.argv[0];
            if e.kind() == std::io::ErrorKind::NotFound {
                eprintln!("error: `{prog}` not found, install it and make sure it is on your PATH");
            } else {
                eprintln!("error: failed to run `{prog}`: {e}");
            }
            (false, None)
        }
    };
    StepResult {
        name: step.name.clone(),
        argv: step.argv.clone(),
        ok,
        exit_code,
        duration_ms: start.elapsed().as_millis() as u64,
    }
}

/// Run the steps in order; `keep_going` decides whether a failure stops the rest.
fn run_steps(
    ctx: &Ctx,
    dir: &Path,
    env: &[(String, String)],
    steps: &[Step],
    keep_going: bool,
) -> Report {
    let mut results = Vec::new();
    for s in steps {
        let r = run_step(s, dir, env, ctx);
        let failed = !r.ok;
        results.push(r);
        if failed && !keep_going {
            break;
        }
    }
    let ok = results.iter().all(|r| r.ok);
    Report { steps: results, ok }
}

fn validate_only(steps: &[Step], only: &[String]) -> Result<()> {
    let valid = |s: &str| {
        steps
            .iter()
            .enumerate()
            .any(|(i, st)| st.name == s || (i + 1).to_string() == s)
    };
    if let Some(bad) = only.iter().find(|o| !valid(o)) {
        let names: Vec<String> = steps
            .iter()
            .enumerate()
            .map(|(i, s)| format!("{} ({})", s.name, i + 1))
            .collect();
        return Err(JigError::new(
            "usage",
            format!("unknown check `{bad}`; valid: {}", names.join(", ")),
        )
        .into());
    }
    Ok(())
}

/// Run the project's checks in `project.root`, all of them even after a failure.
pub fn check(ctx: &Ctx, project: &Project, only: &[String]) -> Result<Report> {
    let mut steps = plan(ctx, project, Task::Check)?;
    validate_only(&steps, only)?;
    if !only.is_empty() {
        steps = steps
            .into_iter()
            .enumerate()
            .filter(|(i, s)| {
                only.iter()
                    .any(|o| *o == s.name || *o == (i + 1).to_string())
            })
            .map(|(_, s)| s)
            .collect();
    }
    substitute(&mut steps, project)?;
    let env = ports::env(&port_block(project)?);
    Ok(run_steps(ctx, &project.root, &env, &steps, true))
}

pub fn run_check(ctx: &Ctx, o: CheckOpts) -> Result<ExitCode> {
    let project = paths::project(&std::env::current_dir()?)?;
    if o.dry_run {
        let mut steps = plan(ctx, &project, Task::Check)?;
        validate_only(&steps, &o.only)?;
        substitute(&mut steps, &project)?;
        dry_run(ctx, &steps)?;
        return Ok(ExitCode::SUCCESS);
    }
    let report = check(ctx, &project, &o.only)?;
    emit(ctx, &report, || report.table())?;
    Ok(if report.ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

/// `build` and `test`: sequential, stop at the first failure, exit with its code.
pub fn run_build_test(ctx: &Ctx, task: Task, o: Opts) -> Result<ExitCode> {
    let project = paths::project(&std::env::current_dir()?)?;
    let mut steps = plan(ctx, &project, task)?;
    append_args(&mut steps, &o.args);
    substitute(&mut steps, &project)?;
    if o.dry_run {
        dry_run(ctx, &steps)?;
        return Ok(ExitCode::SUCCESS);
    }
    let env = ports::env(&port_block(&project)?);
    let report = run_steps(ctx, &project.root, &env, &steps, false);
    if ctx.json {
        emit(ctx, &report, String::new)?;
    }
    Ok(report
        .steps
        .iter()
        .find(|s| !s.ok)
        .map_or(ExitCode::SUCCESS, |s| {
            ExitCode::from(s.exit_code.map_or(1, |c| u8::try_from(c).unwrap_or(1)))
        }))
}

/// `run`: the one dev command, with this worktree's ports. Replaces jig on unix, so the
/// terminal, stdin and Ctrl-C belong to the child.
pub fn run_dev(ctx: &Ctx, o: Opts) -> Result<ExitCode> {
    let project = paths::project(&std::env::current_dir()?)?;
    let mut steps = plan(ctx, &project, Task::Run)?;
    append_args(&mut steps, &o.args);
    substitute(&mut steps, &project)?;
    if o.dry_run {
        dry_run(ctx, &steps)?;
        return Ok(ExitCode::SUCCESS);
    }
    let block = port_block(&project)?;
    eprintln!("{}: http://localhost:{}", brand::BIN, block.base);
    let step = &steps[0];
    let dir: PathBuf = project.root.clone();
    let env = ports::env(&block);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let e = command(&step.argv, &dir, &env, ctx).exec();
        Err(anyhow::Error::new(e).context(format!("failed to run `{}`", step.argv[0])))
    }
    #[cfg(not(unix))]
    {
        let r = run_step(step, &dir, &env, ctx);
        Ok(if r.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}
