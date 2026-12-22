//! Bare `jig`: where you are (project, branch, agents, ports, doctor warnings), then the help.

use std::io::IsTerminal;
use std::sync::mpsc;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::commands::{agent, doctor, ports, status};
use crate::output::{Ctx, capture, emit};
use crate::paths;
use crate::ui::Paint;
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
    // Limit: a slow probe keeps running detached until exit; fine for a short-lived process.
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

/// The mark: a block-letter J, drawn in the accent colour.
const LOGO: [&str; 6] = [
    "  ██████",
    "      ██",
    "      ██",
    "██    ██",
    "██    ██",
    " ██████ ",
];

/// Commands by what you're doing. `every_command_has_a_group` keeps this in step with the CLI.
const GROUPS: [(&str, &[&str]); 6] = [
    (
        "Daily",
        &[
            "status", "save", "sync", "pull", "branch", "wt", "run", "open",
        ],
    ),
    ("Agents", &["agent", "ports", "reclaim", "mcp"]),
    (
        "Ship",
        &["check", "build", "test", "deploy", "pr", "prs", "ci"],
    ),
    (
        "Project",
        &[
            "create", "profile", "clone", "mkcd", "clean", "env", "trust",
        ],
    ),
    ("Machine", &["sys", "guard", "doctor", "install", "perf"]),
    (
        "Setup",
        &[
            "init",
            "config",
            "plugin",
            "provider",
            "completions",
            "upgrade",
        ],
    ),
];

/// `(label, value)` lines beside the logo: where you are and what needs attention.
fn context(d: &Value) -> Vec<(&'static str, String)> {
    let mut rows = vec![];
    if d.is_null() {
        return rows;
    }
    let Some(name) = d["project"]["name"].as_str() else {
        rows.push(("project", "none here, clone or create one".to_string()));
        return rows;
    };
    rows.push(("project", printable(name).into_owned()));
    let b = &d["branch"];
    let mut branch = printable(b["name"].as_str().unwrap_or("(detached HEAD)")).into_owned();
    match (b["ahead"].as_u64(), b["behind"].as_u64()) {
        (Some(0), Some(0)) => branch += "  up to date",
        (Some(a), Some(bh)) => {
            let mut parts = vec![];
            if a > 0 {
                parts.push(format!("{a} ahead"));
            }
            if bh > 0 {
                parts.push(format!("{bh} behind"));
            }
            branch += &format!("  {}", parts.join(", "));
        }
        _ => {}
    }
    rows.push(("branch", branch));
    let agents: Vec<String> = d["agents"].as_array().map_or(vec![], |l| {
        l.iter()
            .map(|a| {
                format!(
                    "{} ({})",
                    printable(a["name"].as_str().unwrap_or("?")),
                    printable(a["status"].as_str().unwrap_or("?"))
                )
            })
            .collect()
    });
    if !agents.is_empty() {
        rows.push(("agents", agents.join(", ")));
    }
    let ports: Vec<String> = d["ports"]
        .as_array()
        .map(|l| l.iter().map(|p| p["port"].to_string()).collect())
        .unwrap_or_default();
    if !ports.is_empty() {
        rows.push(("ports", ports.join(", ")));
    }
    let n = d["warnings"].as_array().map_or(0, Vec::len);
    if n > 0 {
        rows.push((
            "doctor",
            format!("{n} warning{}", if n == 1 { "" } else { "s" }),
        ));
    }
    rows
}

/// The one command most worth running next.
fn next(d: &Value) -> String {
    let bin = crate::brand::BIN;
    if d["warnings"].as_array().is_some_and(|w| !w.is_empty()) {
        format!("{bin} doctor")
    } else if d["project"]["name"].is_null() {
        format!("{bin} clone <repo>  or  {bin} create <stack> <dir>")
    } else if d["branch"]["behind"].as_u64().is_some_and(|n| n > 0) {
        format!("{bin} pull")
    } else if d["agents"].as_array().is_some_and(|a| !a.is_empty()) {
        format!("{bin} agent ls")
    } else {
        format!("{bin} status")
    }
}

fn render(d: &Value, plugins: &[String], color: bool) -> String {
    let p = Paint(color);
    let bin = crate::brand::BIN;
    let mut side = vec![
        format!("{} {}", p.bold(bin), p.dim(env!("CARGO_PKG_VERSION"))),
        p.dim("run your dev life from the terminal"),
        String::new(),
    ];
    for (label, value) in context(d) {
        side.push(format!("{}  {value}", p.dim(&format!("{label:<8}"))));
    }
    let width = LOGO[0].chars().count();
    let mut s = String::from("\n");
    for i in 0..LOGO.len().max(side.len()) {
        let logo = LOGO.get(i).map_or(" ".repeat(width), |l| p.accent(l));
        let text = side.get(i).map_or("", String::as_str);
        s += format!("  {logo}    {text}").trim_end();
        s.push('\n');
    }
    s.push('\n');
    let dot = p.dim(" · ");
    let mut groups: Vec<(&str, String)> = GROUPS
        .iter()
        .map(|(name, cmds)| (*name, cmds.join(&dot)))
        .collect();
    if !plugins.is_empty() {
        groups.push(("Plugins", plugins.join(&dot)));
    }
    for (name, cmds) in groups {
        s += &format!("  {}  {cmds}\n", p.accent(&format!("{name:<8}")));
    }
    if !d.is_null() {
        s += &format!("\n  {}\n", p.next(&next(d)));
    }
    s += &format!(
        "\n  {}\n",
        p.dim(&format!(
            "Run {bin} <command> --help for options, {bin} --help for everything.  Docs: {}",
            crate::brand::REPO_URL
        ))
    );
    s
}

pub fn run(ctx: &Ctx) -> Result<()> {
    if ctx.json {
        return emit(ctx, &data(ctx), String::new);
    }
    let tty = std::io::stdout().is_terminal();
    // Off a terminal the probes cost time nobody sees: show the commands only.
    let d = if tty { data(ctx) } else { Value::Null };
    let plugins: Vec<String> = crate::plugins::discover()
        .into_iter()
        .map(|p| p.name)
        .collect();
    print!("{}", render(&d, &plugins, crate::ui::stdout_color()));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::CommandFactory;

    #[test]
    fn render_summarises_everything() {
        let d = json!({
            "project": {"name": "app", "root": "/x/app"},
            "branch": {"name": "main", "ahead": 1, "behind": 0},
            "agents": [{"name": "fix", "status": "running"}],
            "ports": [{"port": 3000}],
            "warnings": ["tmux: install tmux"],
        });
        let s = render(&d, &["deploy-aws".into()], false);
        for want in [
            "app",
            "main  1 ahead",
            "fix (running)",
            "3000",
            "1 warning",
            "Daily     status · save",
            "Plugins   deploy-aws",
            "Next: jig doctor",
        ] {
            assert!(s.contains(want), "{want} in {s}");
        }
        assert!(!s.contains('\x1b'), "no colour when off");
        let empty = json!({"project": null, "agents": [], "ports": [], "warnings": []});
        let s = render(&empty, &[], false);
        assert!(
            s.contains("none here") && s.contains("Next: jig clone <repo>"),
            "{s}"
        );
        assert!(render(&empty, &[], true).contains("\x1b[38;5;43m"));
    }

    #[test]
    fn every_command_has_a_group() {
        let grouped: Vec<&str> = GROUPS.iter().flat_map(|(_, c)| c.iter().copied()).collect();
        for c in Cli::command().get_subcommands() {
            if c.is_hide_set() || c.get_name() == "help" {
                continue;
            }
            assert!(
                grouped.contains(&c.get_name()),
                "{} has no group",
                c.get_name()
            );
        }
        for g in &grouped {
            assert!(
                Cli::command().find_subcommand(g).is_some(),
                "{g} isn't a command"
            );
        }
    }
}
