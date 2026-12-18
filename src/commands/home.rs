//! Bare `jig`: where you are (project, branch, agents, ports, doctor warnings), then the help.

use std::io::IsTerminal;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;
use clap::CommandFactory;
use serde_json::{Value, json};

use crate::cli::Cli;
use crate::commands::{agent, doctor, ports, status};
use crate::output::{Ctx, capture, emit};
use crate::paths;
use crate::util::printable;

/// Longest the doctor checks may hold the home screen up.
const DOCTOR_CAP: Duration = Duration::from_millis(1500);

/// Run `f` quietly as if under `--json`, returning what it emitted (None if it failed).
fn quiet(ctx: &Ctx, f: impl FnOnce(&Ctx) -> Result<()>) -> Option<Value> {
    let c = Ctx {
        json: true,
        interactive: false,
        yes: false,
        ..ctx.clone()
    };
    let (r, v) = capture(|| f(&c));
    r.ok().and(v)
}

/// Doctor checks that aren't plain "ok", as "name: fix" lines. Skips (with a note) when slow.
fn warnings() -> Vec<String> {
    let (tx, rx) = mpsc::channel();
    // ponytail: a slow probe keeps running detached until exit; fine for a short-lived process.
    std::thread::spawn(move || {
        let _ = tx.send(doctor::quick_checks());
    });
    match rx.recv_timeout(DOCTOR_CAP) {
        Ok(checks) => checks
            .iter()
            .filter(|c| !c.ok || c.fix.is_some())
            .map(|c| match &c.fix {
                Some(f) => format!("{}: {f}", c.name),
                None => format!("{}: failed", c.name),
            })
            .collect(),
        Err(_) => vec!["doctor checks skipped (too slow)".into()],
    }
}

/// Everything the home screen shows, best effort: outside a repo the project parts are empty.
pub fn data(ctx: &Ctx) -> Value {
    let project = std::env::current_dir()
        .ok()
        .and_then(|d| paths::project(&d).ok())
        .filter(|p| p.git_root.is_some());
    let (mut proj, mut branch, mut agents, mut ports_in_use) =
        (Value::Null, Value::Null, json!([]), json!([]));
    if let Some(p) = &project {
        proj = json!({
            "name": p.root.file_name().map(|n| n.to_string_lossy().into_owned()),
            "root": p.root,
        });
        if let Some(s) = quiet(ctx, status::run) {
            branch = json!({
                "name": s["branch"], "ahead": s["ahead"], "behind": s["behind"],
            });
        }
        if let Some(a) = quiet(ctx, |c| agent::run(c, agent::Action::Ls)) {
            agents = json!(a["agents"].as_array().map_or(vec![], |rows| {
                rows.iter()
                    .map(|r| json!({ "name": r["name"], "status": r["status"] }))
                    .collect()
            }));
        }
        let opts = ports::Opts {
            all: false,
            action: None,
        };
        if let Some(l) = quiet(ctx, |c| ports::run(c, opts)) {
            ports_in_use = l["listeners"].clone();
        }
    }
    json!({
        "project": proj,
        "branch": branch,
        "agents": agents,
        "ports": ports_in_use,
        "warnings": warnings(),
    })
}

fn render(d: &Value) -> String {
    let mut s = String::new();
    match d["project"]["name"].as_str() {
        Some(name) => {
            s += &format!("{name}  {}\n", d["project"]["root"].as_str().unwrap_or(""));
            let b = &d["branch"];
            s += &format!(
                "branch  {}",
                printable(b["name"].as_str().unwrap_or("(detached HEAD)"))
            );
            if let (Some(a), Some(bh)) = (b["ahead"].as_u64(), b["behind"].as_u64()) {
                s += &format!("  ahead {a}, behind {bh}");
            }
            s.push('\n');
        }
        None => s += "not in a git repository\n",
    }
    let agents = d["agents"].as_array().cloned().unwrap_or_default();
    if !agents.is_empty() {
        let list: Vec<String> = agents
            .iter()
            .map(|a| {
                format!(
                    "{} ({})",
                    printable(a["name"].as_str().unwrap_or("?")),
                    printable(a["status"].as_str().unwrap_or("?"))
                )
            })
            .collect();
        s += &format!("agents  {}\n", list.join(", "));
    }
    let ports: Vec<String> = d["ports"]
        .as_array()
        .map(|l| l.iter().map(|p| p["port"].to_string()).collect())
        .unwrap_or_default();
    if !ports.is_empty() {
        s += &format!("ports   {}\n", ports.join(", "));
    }
    let n = d["warnings"].as_array().map_or(0, Vec::len);
    if n > 0 {
        s += &format!(
            "doctor  {n} warning{} (run `{} doctor`)\n",
            if n == 1 { "" } else { "s" },
            crate::brand::BIN
        );
    }
    s
}

pub fn run(ctx: &Ctx) -> Result<()> {
    if ctx.json {
        return emit(ctx, &data(ctx), String::new);
    }
    if std::io::stdout().is_terminal() {
        println!("{}", render(&data(ctx)));
    }
    Cli::command().print_help()?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_summarises_everything() {
        let d = json!({
            "project": {"name": "app", "root": "/x/app"},
            "branch": {"name": "main", "ahead": 1, "behind": 0},
            "agents": [{"name": "fix", "status": "running"}],
            "ports": [{"port": 3000}],
            "warnings": ["tmux: install tmux"],
        });
        let s = render(&d);
        for want in [
            "app  /x/app",
            "main  ahead 1, behind 0",
            "fix (running)",
            "3000",
            "1 warning ",
        ] {
            assert!(s.contains(want), "{want} in {s}");
        }
        assert!(
            render(&json!({"project": null, "agents": [], "ports": [], "warnings": []}))
                .starts_with("not in a git")
        );
    }
}
