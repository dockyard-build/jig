//! Commands backed by the GitHub CLI: pr, prs, ci.

use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::Args;
use serde_json::{Value, json};

use crate::git;
use crate::output::{Ctx, JigError, emit};
use crate::ui::{self, Paint};
use crate::util::{git as run_git, printable};

#[derive(Args)]
pub struct PrOpts {
    /// Open the PR as a draft
    #[arg(long)]
    pub draft: bool,
    /// Branch to open the PR against (default: the base branch)
    #[arg(long)]
    pub base: Option<String>,
    /// Show what would happen without pushing or creating anything
    #[arg(long)]
    pub dry_run: bool,
}

pub fn pr(ctx: &Ctx, o: PrOpts) -> Result<()> {
    let root = git::repo_root(&std::env::current_dir()?)?;
    git::require_gh()?;
    let base = match o.base {
        Some(b) => b,
        None => git::base_branch(&root)?,
    };
    let Some(branch) = git::current_branch(&root)? else {
        return Err(JigError::new(
            "detached_head",
            "HEAD is detached, switch to a branch first",
        )
        .into());
    };
    if branch == base {
        return Err(JigError::new(
            "on_base_branch",
            format!("you are on `{base}`, there is nothing to open a PR from"),
        )
        .with_hint(format!("{} branch new <name>", crate::brand::BIN))
        .into());
    }
    if o.dry_run {
        return emit(
            ctx,
            &json!({"dry_run": true, "branch": branch, "base": base, "draft": o.draft}),
            || {
                let p = Paint::out();
                format!(
                    "{}\n  push {branch}, open a PR against {base}{}\n\n  {}\n",
                    p.title("pr", "dry run"),
                    if o.draft { " as a draft" } else { "" },
                    p.next(&format!("{} pr", crate::brand::BIN))
                )
            },
        );
    }
    let (url, created) = push_and_open(&root, &branch, &base, o.draft)?;
    emit(ctx, &json!({"url": url, "created": created}), || {
        format!("{url}\n")
    })
}

/// Push `branch` from `root` (a checkout or worktree) and open a PR against `base`, or return
/// the one already open. Returns (url, created).
pub fn push_and_open(
    root: &std::path::Path,
    branch: &str,
    base: &str,
    draft: bool,
) -> Result<(String, bool)> {
    eprintln!("{}", Paint::err().dim(&format!("pushing {branch}")));
    run_git(&["push", "-u", "origin", branch], root)?;
    if let Some(url) = git::open_pr(root, branch) {
        return Ok((url, false));
    }
    let mut args = vec!["pr", "create", "--fill", "--base", base];
    if draft {
        args.push("--draft");
    }
    let out = git::gh(root, &args)?;
    Ok((out.lines().last().unwrap_or("").trim().to_string(), true))
}

fn failed(state: &str) -> bool {
    matches!(
        state.to_uppercase().as_str(),
        "FAILURE"
            | "FAIL"
            | "ERROR"
            | "TIMED_OUT"
            | "STARTUP_FAILURE"
            | "ACTION_REQUIRED"
            | "CANCELLED"
            | "CANCELED"
    )
}

/// "passing", "failing", "pending" or "-" for a PR's `statusCheckRollup`.
fn rollup(checks: &Value) -> &'static str {
    let states: Vec<String> = checks
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| {
            ["conclusion", "state", "status"]
                .iter()
                .filter_map(|k| c[k].as_str())
                .find(|s| !s.is_empty())
                .unwrap_or("")
                .to_string()
        })
        .collect();
    if states.is_empty() {
        "-"
    } else if states.iter().any(|s| failed(s)) {
        "failing"
    } else if states.iter().any(|s| {
        !matches!(
            s.to_uppercase().as_str(),
            "SUCCESS" | "COMPLETED" | "SKIPPED" | "NEUTRAL"
        )
    }) {
        "pending"
    } else {
        "passing"
    }
}

pub fn prs(ctx: &Ctx) -> Result<()> {
    let root = git::repo_root(&std::env::current_dir()?)?;
    let out = git::gh(
        &root,
        &[
            "pr",
            "list",
            "--json",
            "number,title,headRefName,url,isDraft,statusCheckRollup",
        ],
    )?;
    let list: Value = serde_json::from_str(&out)?;
    emit(ctx, &json!({"prs": list}), || {
        let u = Paint::out();
        let prs = list.as_array().map_or(&[][..], Vec::as_slice);
        if prs.is_empty() {
            return format!("{}\n", u.title("prs", "none open"));
        }
        let rows: Vec<Vec<String>> = prs
            .iter()
            .map(|p| {
                let draft = if p["isDraft"] == true { " (draft)" } else { "" };
                let checks = rollup(&p["statusCheckRollup"]);
                let shown = match checks {
                    "passing" => format!("{} {checks}", u.mark_ok()),
                    "failing" => format!("{} {checks}", u.mark_bad()),
                    "pending" => format!("{} {checks}", u.mark_warn()),
                    _ => format!("  {checks}"),
                };
                vec![
                    format!("#{}", p["number"]),
                    shown,
                    format!("{}{draft}", printable(p["title"].as_str().unwrap_or(""))),
                    printable(p["headRefName"].as_str().unwrap_or("")).into_owned(),
                ]
            })
            .collect();
        let t = ui::table(u, &["pr", "checks", "title", "branch"], &rows);
        format!(
            "{}\n{}\n",
            u.title("prs", &format!("{} open", prs.len())),
            ui::indent(&t)
        )
    })
}

/// Checks for a PR, falling back to the branch's latest workflow runs when there is no PR.
fn fetch_checks(root: &std::path::Path, target: Option<&str>) -> Result<Vec<Value>> {
    let mut args = vec!["pr", "checks"];
    args.extend(target);
    args.extend(["--json", "name,state,link"]);
    let out = git::gh_raw(root, &args)?;
    if let Ok(Value::Array(v)) = serde_json::from_slice(&out.stdout) {
        return Ok(v);
    }
    let branch = match target {
        Some(t) if t.chars().all(|c| c.is_ascii_digit()) => bail!(
            "no checks for PR #{t}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Some(t) => t.to_string(),
        None => match git::current_branch(root)? {
            Some(b) => b,
            None => bail!("HEAD is detached, pass a branch or PR number"),
        },
    };
    let runs = git::gh(
        root,
        &[
            "run",
            "list",
            "--branch",
            &branch,
            "--limit",
            "5",
            "--json",
            "workflowName,status,conclusion,url",
        ],
    )?;
    let runs: Vec<Value> = serde_json::from_str(&runs)?;
    let mut seen = std::collections::HashSet::new();
    Ok(runs
        .into_iter()
        .filter(|r| seen.insert(r["workflowName"].as_str().unwrap_or("").to_string()))
        .map(|r| {
            let done = r["conclusion"].as_str().filter(|s| !s.is_empty());
            json!({
                "name": r["workflowName"],
                "state": done.unwrap_or_else(|| r["status"].as_str().unwrap_or("")),
                "link": r["url"],
            })
        })
        .collect())
}

pub fn ci(ctx: &Ctx, target: Option<String>) -> Result<ExitCode> {
    let root = git::repo_root(&std::env::current_dir()?)?;
    git::require_gh()?;
    let target = match target {
        Some(t) if t.contains("://") => match t.split("/pull/").nth(1) {
            Some(rest) if rest.starts_with(|c: char| c.is_ascii_digit()) => {
                Some(rest.chars().take_while(char::is_ascii_digit).collect())
            }
            _ => {
                return Err(JigError::new("usage", format!("`{t}` is not a PR URL"))
                    .with_hint("pass a PR number, a PR URL or a branch name")
                    .into());
            }
        },
        t => t,
    };
    let checks = fetch_checks(&root, target.as_deref())?;
    let ok = !checks
        .iter()
        .any(|c| failed(c["state"].as_str().unwrap_or("")));
    emit(ctx, &json!({"checks": checks, "ok": ok}), || {
        let u = Paint::out();
        if checks.is_empty() {
            return format!("{}\n", u.title("ci", "no checks found"));
        }
        let rows: Vec<Vec<String>> = checks
            .iter()
            .map(|c| {
                let state = c["state"].as_str().unwrap_or("");
                let mark = if failed(state) {
                    u.mark_bad()
                } else if matches!(
                    state.to_uppercase().as_str(),
                    "SUCCESS" | "COMPLETED" | "SKIPPED" | "NEUTRAL" | "PASS"
                ) {
                    u.mark_ok()
                } else {
                    u.mark_warn()
                };
                vec![
                    mark,
                    printable(c["name"].as_str().unwrap_or("")).into_owned(),
                    printable(state).into_owned(),
                    u.dim(&printable(c["link"].as_str().unwrap_or(""))),
                ]
            })
            .collect();
        let t = ui::table(u, &["", "check", "state", "link"], &rows);
        let detail = if ok { "passing" } else { "failing" };
        format!("{}\n{}\n", u.title("ci", detail), ui::indent(&t))
    })?;
    Ok(ExitCode::from(if ok { 0 } else { 1 }))
}
