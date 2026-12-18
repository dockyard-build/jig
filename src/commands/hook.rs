//! `jig hook <event>`: what agent hooks call, with the agent's JSON on stdin.
//!
//! Worktree creation and removal fail loudly (the agent must not carry on in the wrong place);
//! session start and stop never fail — a broken hook must not trap or block an agent.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Result;
use clap::{Args, ValueEnum};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::output::{Ctx, JigError};
use crate::paths::{self, Project};
use crate::util::git;
use crate::{brand, guard, ports, procs, reclaim, state, worktree};

#[derive(Clone, Copy, ValueEnum)]
pub enum Event {
    WorktreeCreate,
    WorktreeRemove,
    SessionStart,
    Stop,
}

#[derive(Args)]
pub struct Opts {
    event: Event,
    /// The agent calling (recorded on worktrees it creates)
    #[arg(long, default_value = "claude")]
    agent: String,
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<ExitCode> {
    let mut raw = String::new();
    let read = std::io::stdin().read_to_string(&mut raw);
    match o.event {
        Event::WorktreeCreate => {
            read?;
            let dir = create(ctx, &raw, &o.agent)?;
            println!("{}", dir.display());
            Ok(ExitCode::SUCCESS)
        }
        Event::WorktreeRemove => {
            read?;
            remove(&raw)
        }
        Event::SessionStart => {
            let v = json!({"hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": session_context(&raw),
            }});
            println!("{v}");
            Ok(ExitCode::SUCCESS)
        }
        Event::Stop => {
            if read.is_ok()
                && let Some(reason) = stop_reason(&raw)
            {
                println!("{}", json!({"decision": "block", "reason": reason}));
            }
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn bad_input(event: &str, e: impl std::fmt::Display) -> anyhow::Error {
    JigError::new("bad_hook_input", format!("{event} hook input: {e}")).into()
}

fn repo_project(cwd: &Path) -> Result<Project> {
    let p = paths::project(cwd)?;
    if p.git_root.is_none() {
        return Err(JigError::new(
            "not_a_repo",
            format!("{} is not inside a git repository", cwd.display()),
        )
        .into());
    }
    Ok(p)
}

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

#[derive(Deserialize)]
struct CreateIn {
    name: String,
    cwd: Option<PathBuf>,
    session_id: Option<String>,
}

/// Create the agent's worktree the jig way and return its directory.
fn create(ctx: &Ctx, raw: &str, agent: &str) -> Result<PathBuf> {
    let input: CreateIn = serde_json::from_str(raw).map_err(|e| bad_input("WorktreeCreate", e))?;
    let cwd = match input.cwd {
        Some(c) => c,
        None => std::env::current_dir()?,
    };
    let project = repo_project(&cwd)?;
    let name = format!("worktree-{}", input.name);
    let dir = worktree::path_for(&Config::load(&project)?, &project, &name);
    let created_by = format!("agent:{agent}");
    // Asked again for one it already made (a retry): the same directory.
    if dir.is_dir()
        && let Some(rec) = worktree::record(&project, &name)?
        && rec.extra.get("created_by").and_then(Value::as_str) == Some(created_by.as_str())
        && canon(&rec.path) == canon(&dir)
    {
        return Ok(rec.path);
    }
    // The agent refuses a worktree inside another checkout; say why instead of failing later.
    if let Some(top) = enclosing_checkout(&dir) {
        return Err(JigError::new(
            "worktree_inside_checkout",
            format!(
                "{} would be inside the git checkout {}",
                dir.display(),
                top.display()
            ),
        )
        .with_hint("set worktrees.dir to a directory outside any repository (`jig config`)")
        .into());
    }
    let root = worktree::main_root(&project);
    let branch_existed = crate::git::git_ok(
        &root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{name}"),
        ],
    )?;
    let existed = dir.exists();
    // What was there before, so a rollback only undoes what this run made.
    let before = Before {
        record: worktree::record(&project, &name)?,
        block: ports::blocks(&project)?.iter().any(|(w, _)| *w == name),
        branch: branch_existed,
    };
    let rec = match worktree::create_with(ctx, &project, &name, None, true) {
        Ok(r) => r,
        Err(e) => {
            if !existed {
                rollback(&project, &root, &name, &dir, &before);
            }
            return Err(e);
        }
    };
    let mut tag = Map::new();
    tag.insert("created_by".into(), Value::from(created_by));
    if let Some(s) = input.session_id {
        tag.insert("session".into(), Value::from(s));
    }
    worktree::tag(&project, &name, tag)?;
    Ok(rec.path)
}

/// What existed under the new worktree's name before this run.
struct Before {
    record: Option<worktree::WorktreeRecord>,
    block: bool,
    branch: bool,
}

/// Undo a creation that failed part way: the worktree (it is ours and brand new), and the
/// registry entry, port block and branch only if this run made them (the branch also only if
/// it has nothing of its own). A record that was there before is put back as it was.
fn rollback(project: &Project, root: &Path, name: &str, dir: &Path, before: &Before) {
    let d = dir.to_string_lossy();
    if dir.exists() {
        let _ = git(&["worktree", "remove", "--force", &d], root);
    }
    let _ = git(&["worktree", "prune"], root);
    if !before.branch
        && let Ok(base) = crate::git::base_branch(root)
        && git(&["rev-list", "--count", &format!("{base}..{name}")], root).is_ok_and(|n| n == "0")
    {
        let _ = git(&["branch", "-D", name], root);
    }
    let _ = match &before.record {
        None => worktree::forget(&project.trust_key(), name),
        Some(r) => worktree::put(project, name, r.clone()),
    };
    if !before.block {
        let _ = ports::release(project, name);
    }
    eprintln!("{}: rolled back the worktree {}", brand::BIN, dir.display());
}

/// The git checkout holding `dir` (or its nearest existing parent), if any.
fn enclosing_checkout(dir: &Path) -> Option<PathBuf> {
    let existing = dir.ancestors().find(|d| d.is_dir())?;
    git(&["rev-parse", "--show-toplevel"], existing)
        .ok()
        .map(PathBuf::from)
}

#[derive(Deserialize)]
struct RemoveIn {
    worktree_path: PathBuf,
}

/// `wt done --remove` for the agent's worktree: kept (exit 1) when anything in it is unsaved.
fn remove(raw: &str) -> Result<ExitCode> {
    let input: RemoveIn = serde_json::from_str(raw).map_err(|e| bad_input("WorktreeRemove", e))?;
    if !input.worktree_path.exists() {
        return Ok(ExitCode::SUCCESS);
    }
    let path = canon(&input.worktree_path);
    let project = repo_project(&path)?;
    let w = worktree::list(&project)?
        .into_iter()
        .find(|w| !w.main && canon(&w.path) == path)
        .ok_or_else(|| {
            JigError::new(
                "unknown_worktree",
                format!("{} is not a linked worktree", path.display()),
            )
        })?;
    let d = worktree::done(&project, Some(&w.name), true, false)?;
    match d.unsaved {
        Some(why) => {
            eprintln!(
                "{}: kept {}: {why}. Commit and push it, then `{} wt done {}`.",
                brand::BIN,
                path.display(),
                brand::BIN,
                w.name
            );
            Ok(ExitCode::FAILURE)
        }
        None => {
            eprintln!("{}: removed {}", brand::BIN, path.display());
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn session_context(raw: &str) -> String {
    let b = brand::BIN;
    let mut s = format!(
        "Git worktrees on this machine are managed with `{b}`. Create one with `{b} wt new <name>` \
         (never `git worktree add` directly); `{b} wt ls` lists them. When the work in a worktree \
         is committed and pushed or merged, run `{b} wt done` inside it: it stops its dev servers, \
         deletes its build output and removes it. `{b} reclaim` shows disk space held by old \
         worktrees and build output."
    );
    if let Some(note) = disk_note(raw) {
        s += " ";
        s += &note;
    }
    s
}

/// A warning when free disk is under the guard's warn budget.
fn disk_note(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    let cwd = PathBuf::from(v.get("cwd")?.as_str()?);
    let cfg = Config::load(&paths::project(&cwd).ok()?).ok()?;
    let b = guard::Budgets::load(&cfg).ok()?;
    let free = reclaim::free_bytes(&cwd).ok()?;
    (free < b.disk_warn_gb * 1_000_000_000).then(|| {
        format!(
            "Disk is low: {} free (warn below {} GB). Finish worktrees you no longer need with \
             `{} wt done` and avoid new installs or builds.",
            crate::util::human_bytes(free as f64),
            b.disk_warn_gb,
            brand::BIN
        )
    })
}

/// The reminder to block a stop with, once per session and situation; None allows the stop.
fn stop_reason(raw: &str) -> Option<String> {
    let v: Value = serde_json::from_str(raw).ok()?;
    if v.get("stop_hook_active").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let cwd = Path::new(v.get("cwd")?.as_str()?).canonicalize().ok()?;
    let session = v.get("session_id").and_then(Value::as_str).unwrap_or("");
    let project = repo_project(&cwd).ok()?;
    let w = worktree::list(&project)
        .ok()?
        .into_iter()
        .filter(|w| !w.main && cwd.starts_with(canon(&w.path)))
        .max_by_key(|w| w.path.as_os_str().len())?;

    let all = procs::snapshot();
    let mut running: Vec<&procs::Proc> = procs::inside(&all, &w.path)
        .into_iter()
        .filter(|p| {
            procs::is_dev_tool(p)
                && !procs::editor_or_agent(&all, p)
                && !procs::agent_spawned(&all, p)
        })
        .collect();
    running.sort_by_key(|p| p.pid);
    let dirty = w.dirty.unwrap_or(0);
    let finished = dirty == 0
        && w.branch
            .as_deref()
            .is_some_and(|b| finished(&worktree::main_root(&project), b));

    let mut notes = vec![];
    if dirty > 0 {
        notes.push(format!(
            "it has {dirty} uncommitted change(s): commit them, or tell the user why not"
        ));
    }
    if !running.is_empty() {
        let list: Vec<String> = running
            .iter()
            .map(|p| format!("{} (pid {})", p.name, p.pid))
            .collect();
        notes.push(format!(
            "dev processes are still running in it: {}; stop them if you no longer need them",
            list.join(", ")
        ));
    }
    if finished {
        notes.push(format!(
            "its branch is merged: run `{} wt done` to remove the worktree",
            brand::BIN
        ));
    }
    if notes.is_empty() {
        return None;
    }

    // The kind of situation, not its details: more edits to dirty work don't re-remind, a new
    // dev process or a merge does.
    let pids: Vec<String> = running.iter().map(|p| p.pid.to_string()).collect();
    let key = format!(
        "{session}|{}|dirty={}|pids={}|finished={finished}",
        w.path.display(),
        dirty > 0,
        pids.join(",")
    );
    let fresh = state::update("hook-stop", |seen: &mut Vec<String>| {
        if seen.contains(&key) {
            return Ok(false);
        }
        seen.push(key.clone());
        // ponytail: a bounded list, oldest dropped; plenty for reminders that matter per session.
        let over = seen.len().saturating_sub(500);
        seen.drain(..over);
        Ok(true)
    })
    .ok()?;
    fresh.then(|| {
        format!(
            "Before you stop, about this worktree ({}): {}.",
            w.path.display(),
            notes.join("; ")
        )
    })
}

/// The branch was pushed and has since been merged into the base branch or deleted upstream.
/// An unpushed branch with no commits of its own is trivially "merged", so it doesn't count.
fn finished(root: &Path, branch: &str) -> bool {
    let Ok(out) = git(
        &[
            "for-each-ref",
            "--format=%(upstream)|%(upstream:track)",
            &format!("refs/heads/{branch}"),
        ],
        root,
    ) else {
        return false;
    };
    let (upstream, track) = out.split_once('|').unwrap_or(("", ""));
    if upstream.is_empty() {
        return false;
    }
    track.contains("gone")
        || crate::git::base_branch(root).is_ok_and(|base| {
            base != branch && crate::git::is_merged(root, branch, &base).unwrap_or(false)
        })
}
