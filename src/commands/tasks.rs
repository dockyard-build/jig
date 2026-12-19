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
use crate::ui::Paint;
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
    /// The summary table `check` prints.
    pub fn table(&self) -> String {
        let p = Paint::out();
        let w = self.steps.iter().map(|s| s.name.len()).max().unwrap_or(0);
        let passed = self.steps.iter().filter(|s| s.ok).count();
        let detail = if self.ok {
            format!("{passed} passed")
        } else {
            format!("{} failed, {passed} passed", self.steps.len() - passed)
        };
        let mut out = format!("{}\n", p.title("check", &detail));
        for s in &self.steps {
            let mark = if s.ok { p.mark_ok() } else { p.mark_bad() };
            let secs = p.dim(&format!("{:.1}s", s.duration_ms as f64 / 1000.0));
            out += &format!("  {mark} {:<w$}  {secs}\n", s.name);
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
    if items.is_empty() {
        return Err(invalid(key, "has no commands"));
    }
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
    // make's own lookup order.
    let text = ["GNUmakefile", "makefile", "Makefile"]
        .iter()
        .find_map(|f| std::fs::read_to_string(root.join(f)).ok());
    text.is_some_and(|s| {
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
        trust::require_loaded(ctx, project, &table)?;
        let mut steps: Vec<Step> = configured(task.key(), v, task == Task::Run)?
            .into_iter()
            .map(|argv| Step {
                name: label(&argv),
                argv,
                sep: false,
            })
            .collect();
        dedupe(&mut steps);
        return Ok(steps);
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

/// Repeated names get -2, -3 (the next suffix no step already has) so `--only` can tell them apart.
fn dedupe(steps: &mut [Step]) {
    let mut taken: std::collections::HashSet<String> =
        steps.iter().map(|s| s.name.clone()).collect();
    let mut seen = std::collections::HashSet::new();
    for s in steps.iter_mut() {
        if seen.insert(s.name.clone()) {
            continue;
        }
        let base = s.name.clone();
        let n = (2..)
            .find(|n| !taken.contains(&format!("{base}-{n}")))
            .unwrap();
        s.name = format!("{base}-{n}");
        taken.insert(s.name.clone());
        seen.insert(s.name.clone());
    }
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

/// Replace `{{port}}` (the only variable) in every token. The worktree's port block is
/// allocated only when a token needs it or `always` (`run`).
fn ports_for(project: &Project, steps: &mut [Step], always: bool) -> Result<Option<ports::Block>> {
    let used = steps
        .iter()
        .any(|s| s.argv.iter().any(|a| a.contains("{{port}}")));
    if !used && !always {
        return Ok(None);
    }
    // Allocation is only attempted when it is needed, so a failure is an error.
    let block = port_block(project)?;
    let port = block.base.to_string();
    for a in steps.iter_mut().flat_map(|s| s.argv.iter_mut()) {
        *a = a.replace("{{port}}", &port);
    }
    Ok(Some(block))
}

fn env_of(b: Option<ports::Block>) -> Vec<(String, String)> {
    b.as_ref().map(ports::env).unwrap_or_default()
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

fn announce(argv: &[String]) {
    let line = shlex::try_join(argv.iter().map(String::as_str)).unwrap_or_default();
    eprintln!("{}", Paint::err().dim(&format!("$ {line}")));
}

fn run_step(step: &Step, dir: &Path, env: &[(String, String)], ctx: &Ctx) -> StepResult {
    announce(&step.argv);
    let start = Instant::now();
    let status = command(&step.argv, dir, env, ctx).status();
    let (ok, exit_code) = match status {
        Ok(s) => (s.success(), s.code()),
        Err(e) => {
            let prog = &step.argv[0];
            if e.kind() == std::io::ErrorKind::NotFound {
                eprintln!(
                    "{} `{prog}` not found, install it and make sure it is on your PATH",
                    Paint::err().mark_bad()
                );
            } else {
                eprintln!("{} failed to run `{prog}`: {e}", Paint::err().mark_bad());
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

/// Indexes of the steps `o` names: by name first, else by 1-based position.
fn matching(steps: &[Step], o: &str) -> Vec<usize> {
    let by_name: Vec<usize> = (0..steps.len()).filter(|&i| steps[i].name == o).collect();
    if !by_name.is_empty() {
        return by_name;
    }
    match o.parse::<usize>() {
        Ok(n) if (1..=steps.len()).contains(&n) => vec![n - 1],
        _ => vec![],
    }
}

/// The steps `--only` names (all when empty); an unknown name is a usage error.
fn select(steps: Vec<Step>, only: &[String]) -> Result<Vec<Step>> {
    if let Some(bad) = only.iter().find(|o| matching(&steps, o).is_empty()) {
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
    if only.is_empty() {
        return Ok(steps);
    }
    let keep: Vec<usize> = only.iter().flat_map(|o| matching(&steps, o)).collect();
    Ok(steps
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keep.contains(i))
        .map(|(_, s)| s)
        .collect())
}

/// The project's check commands as shell-quoted lines, run nothing.
pub fn check_lines(ctx: &Ctx, project: &Project) -> Result<Vec<String>> {
    Ok(plan(ctx, project, Task::Check)?
        .iter()
        .map(|s| shlex::try_join(s.argv.iter().map(String::as_str)).unwrap_or_default())
        .collect())
}

/// Run the project's checks in `project.root`, all of them even after a failure.
pub fn check(ctx: &Ctx, project: &Project, only: &[String]) -> Result<Report> {
    let mut steps = select(plan(ctx, project, Task::Check)?, only)?;
    let env = env_of(ports_for(project, &mut steps, false)?);
    Ok(run_steps(ctx, &project.root, &env, &steps, true))
}

pub fn run_check(ctx: &Ctx, o: CheckOpts) -> Result<ExitCode> {
    let project = paths::project(&std::env::current_dir()?)?;
    if o.dry_run {
        let mut steps = select(plan(ctx, &project, Task::Check)?, &o.only)?;
        ports_for(&project, &mut steps, false)?;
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
    let block = ports_for(&project, &mut steps, false)?;
    if o.dry_run {
        dry_run(ctx, &steps)?;
        return Ok(ExitCode::SUCCESS);
    }
    let env = env_of(block);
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
    // A dry run only allocates when the command itself needs a port.
    let block = ports_for(&project, &mut steps, !o.dry_run)?;
    if o.dry_run {
        dry_run(ctx, &steps)?;
        return Ok(ExitCode::SUCCESS);
    }
    let block = block.expect("run always has a port block");
    eprintln!(
        "{}  http://localhost:{}",
        Paint::err().bold(brand::BIN),
        block.base
    );
    let step = &steps[0];
    let dir: PathBuf = project.root.clone();
    let env = ports::env(&block);
    #[cfg(unix)]
    {
        announce(&step.argv);
        use std::os::unix::process::CommandExt;
        let e = command(&step.argv, &dir, &env, ctx).exec();
        Err(anyhow::Error::new(e).context(format!("failed to run `{}`", step.argv[0])))
    }
    #[cfg(not(unix))]
    {
        let r = run_step(step, &dir, &env, ctx);
        // (run_step announces again; harmless on this fallback path)
        Ok(if r.ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(names: &[&str]) -> Vec<Step> {
        names.iter().map(|n| Step::new(n, &["x"], false)).collect()
    }

    fn names(s: &[Step]) -> Vec<&str> {
        s.iter().map(|s| s.name.as_str()).collect()
    }

    #[test]
    fn dedupe_never_collides() {
        let mut s = steps(&["lint", "lint", "lint-2", "lint"]);
        dedupe(&mut s);
        assert_eq!(names(&s), ["lint", "lint-3", "lint-2", "lint-4"]);
    }

    #[test]
    fn only_prefers_names_over_positions() {
        let s = steps(&["a", "2", "c"]);
        // "2" is a label here, so it is not the second position.
        assert_eq!(
            names(&select(steps(&["a", "2", "c"]), &["2".into()]).unwrap()),
            ["2"]
        );
        assert_eq!(matching(&s, "3"), vec![2]);
        assert!(select(steps(&["a", "b"]), &["3".into()]).is_err());
    }
}
