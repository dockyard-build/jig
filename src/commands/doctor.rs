//! `jig doctor`: are the tools this project and jig need installed, at the versions asked for?
//!
//! A check with `ok: true` and a `fix` is a warning (nice to have, not required).

use std::process::{Command, ExitCode};
use std::time::Duration;

use anyhow::Result;
use clap::Args;
use serde::Serialize;

use crate::config::Config;
use crate::detect::{self, StackKind};
use crate::output::{Ctx, cancelled, confirm, emit};
use crate::paths;
use crate::toolchain;
use crate::trust::{self, TrustStatus};
use crate::ui::Paint;
use crate::util::stdout_within;

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub found: Option<String>,
    pub wanted: Option<String>,
    pub fix: Option<String>,
}

impl Check {
    fn new(name: &str, ok: bool) -> Check {
        Check {
            name: name.into(),
            ok,
            found: None,
            wanted: None,
            fix: None,
        }
    }
    fn is_warning(&self) -> bool {
        self.ok && self.fix.is_some()
    }
}

/// First dotted version in `out` ("v20.11.1", "go1.22.1", "git version 2.43.0", "tmux 3.4").
fn parse_version(out: &str) -> Option<String> {
    out.split_whitespace().find_map(|w| {
        let w = w.trim_start_matches(|c: char| !c.is_ascii_digit());
        let v: String = w
            .chars()
            .take_while(|c| c.is_ascii_digit() || *c == '.')
            .collect();
        (v.chars().next()?.is_ascii_digit() && v.contains('.')).then_some(v)
    })
}

/// The version of `bin`, or None when it isn't installed. `Some("")` means installed but unparseable.
fn probe(bin: &str) -> Option<String> {
    let arg = match bin {
        "go" | "fly" => "version",
        "tmux" => "-V",
        _ => "--version",
    };
    let out = stdout_within(Command::new(bin).arg(arg), Duration::from_secs(5))?;
    Some(parse_version(&out).unwrap_or_default())
}

fn nums(v: &str) -> Option<Vec<u64>> {
    let v = v.trim().trim_start_matches('v');
    if v.is_empty() {
        return None;
    }
    v.split('.').map(|p| p.parse().ok()).collect()
}

/// Does `found` satisfy `wanted`? None when `wanted` isn't something we can compare.
/// Plain versions prefix-match ("20" ~ 20.11.1), `>=` is a minimum, `^`/`~` match the major.
fn version_ok(wanted: &str, found: &str) -> Option<bool> {
    let wanted = wanted.split(',').next()?.trim();
    let f = nums(found)?;
    if let Some(min) = wanted.strip_prefix(">=") {
        let mut w = nums(min.trim())?;
        let mut f = f;
        let n = w.len().max(f.len());
        w.resize(n, 0);
        f.resize(n, 0);
        return Some(f >= w);
    }
    if let Some(rest) = wanted.strip_prefix(['^', '~']) {
        return Some(nums(rest.trim())?.first()? == f.first()?);
    }
    let w = nums(wanted)?;
    Some(f.starts_with(&w))
}

fn tool_check(name: &str, bin: &str, wanted: Option<&str>, install: &str) -> Check {
    let mut c = Check::new(name, true);
    c.wanted = wanted.map(String::from);
    match probe(bin) {
        None => {
            c.ok = false;
            c.fix = Some(install.to_string());
        }
        Some(found) => {
            if let (Some(w), false) = (wanted, found.is_empty())
                && version_ok(w, &found) == Some(false)
            {
                c.ok = false;
                c.fix = Some(format!("install {name} {w}"));
            }
            c.found = Some(found);
        }
    }
    c
}

/// A tool that is nice to have: missing is a warning, not a failure.
fn optional(name: &str, hint: &str) -> Check {
    let mut c = Check::new(name, true);
    match probe(name) {
        Some(v) => c.found = Some(v),
        None => c.fix = Some(hint.to_string()),
    }
    c
}

/// Binary behind a tool name from `tool_versions`, for the tools we know how to probe.
fn binary(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "node" => "node",
        "rust" => "rustc",
        "go" => "go",
        "python" => "python3",
        "pnpm" => "pnpm",
        "yarn" => "yarn",
        "npm" => "npm",
        "bun" => "bun",
        _ => return None,
    })
}

pub fn checks() -> Vec<Check> {
    let mut out = vec![
        tool_check("git", "git", None, "install git: https://git-scm.com"),
        optional("gh", "install the GitHub CLI: https://cli.github.com"),
        optional("tmux", "install tmux (brew install tmux)"),
    ];

    let project = std::env::current_dir()
        .map_err(anyhow::Error::from)
        .and_then(|d| paths::project(&d));
    let project = match project {
        Ok(p) => p,
        Err(e) => {
            let mut c = Check::new("project", false);
            c.found = Some(format!("{e:#}"));
            out.push(c);
            return out;
        }
    };

    match detect::detect(&project.root) {
        Err(e) => {
            let mut c = Check::new("stack", false);
            c.found = Some(format!("{e:#}"));
            c.fix = Some("fix the project file named above".into());
            out.push(c);
        }
        Ok(stack) => {
            let mut tools: Vec<&str> = stack.tool_versions.keys().map(String::as_str).collect();
            // Stack basics even when no version is pinned.
            let implied = match stack.kind {
                StackKind::Node => stack
                    .package_manager
                    .as_deref()
                    .into_iter()
                    .chain(["node"])
                    .collect(),
                StackKind::Rust => vec!["rust"],
                StackKind::Go => vec!["go"],
                StackKind::Python => vec!["python"],
                StackKind::Unknown => vec![],
            };
            for t in implied {
                if !tools.contains(&t) {
                    tools.push(t);
                }
            }
            for t in tools {
                if let Some(bin) = binary(t) {
                    let wanted = stack.tool_versions.get(t).map(String::as_str);
                    out.push(tool_check(t, bin, wanted, &format!("install {t}")));
                }
            }
        }
    }

    let (cfg_check, cfg) = config_check(&project);
    if let Some(cfg) = cfg
        && let Some(p) = cfg.get_str("deploy.provider")
        && matches!(p.as_str(), "vercel" | "netlify" | "fly")
    {
        out.push(tool_check(
            &format!("deploy:{p}"),
            &p,
            None,
            &format!("install the {p} CLI"),
        ));
    }
    out.insert(3, cfg_check);
    out.push(trust_check(&project));
    out
}

fn config_check(project: &paths::Project) -> (Check, Option<Config>) {
    let mut c = Check::new("config", true);
    match Config::load(project) {
        Ok(cfg) => (c, Some(cfg)),
        Err(e) => {
            c.ok = false;
            c.found = Some(format!("{e:#}"));
            c.fix = Some("fix the syntax error in the file named above".into());
            (c, None)
        }
    }
}

fn trust_check(project: &paths::Project) -> Check {
    let mut t = Check::new("trust", true);
    match trust::status(project) {
        Ok(TrustStatus::NotNeeded) => t.found = Some("no commands".into()),
        Ok(TrustStatus::Trusted) => t.found = Some("trusted".into()),
        Ok(TrustStatus::Untrusted { .. }) => {
            t.found = Some("untrusted".into());
            t.fix = Some(format!("review with `{} trust --show`", crate::brand::BIN));
        }
        Ok(TrustStatus::Changed { .. }) => {
            t.found = Some("changed since approval".into());
            t.fix = Some(format!("review with `{} trust --show`", crate::brand::BIN));
        }
        Err(e) => {
            t.ok = false;
            t.found = Some(format!("{e:#}"));
        }
    }
    t
}

/// The cheap subset for the home screen: git and tmux present, config parses, trust status.
/// No project-tool version probes.
pub fn quick_checks() -> Vec<Check> {
    let mut out = vec![
        tool_check("git", "git", None, "install git: https://git-scm.com"),
        optional("tmux", "install tmux (brew install tmux)"),
    ];
    if let Ok(project) = std::env::current_dir()
        .map_err(anyhow::Error::from)
        .and_then(|d| paths::project(&d))
    {
        out.push(config_check(&project).0);
        out.push(trust_check(&project));
    }
    out
}

#[derive(Args)]
pub struct Opts {
    /// Install what's missing or too old with a toolchain provider
    #[arg(long)]
    fix: bool,
    /// With --fix, print the plan and stop
    #[arg(long, requires = "fix")]
    dry_run: bool,
}

fn render(checks: &[Check]) -> String {
    let p = Paint::out();
    let (bad, warn) = (
        checks.iter().filter(|c| !c.ok).count(),
        checks.iter().filter(|c| c.is_warning()).count(),
    );
    let detail = match (bad, warn) {
        (0, 0) => "all good".to_string(),
        (0, w) => format!("{w} warning{}", plural(w)),
        (b, 0) => format!("{b} failing"),
        (b, w) => format!("{b} failing, {w} warning{}", plural(w)),
    };
    let mut s = format!("{}\n", p.title("doctor", &detail));
    let width = checks
        .iter()
        .map(|c| c.name.chars().count())
        .max()
        .unwrap_or(0);
    for c in checks {
        let mark = if !c.ok {
            p.mark_bad()
        } else if c.is_warning() {
            p.mark_warn()
        } else {
            p.mark_ok()
        };
        let mut note = vec![];
        if let Some(f) = c.found.as_deref().filter(|f| !f.is_empty()) {
            note.push(f.to_string());
        }
        if let Some(w) = &c.wanted {
            note.push(format!("(wanted {w})"));
        }
        let mut line = format!("  {mark} {:<width$}", c.name);
        if !note.is_empty() {
            line += &format!("  {}", note.join(" "));
        }
        if let Some(fix) = &c.fix {
            line += &format!("  {}", p.dim(&format!("-> {fix}")));
        }
        s += line.trim_end();
        s.push('\n');
    }
    if bad + warn > 0 {
        s += &format!(
            "\n  {}\n",
            p.next(&format!("{} doctor --fix", crate::brand::BIN))
        );
    }
    s
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn exit(ok: bool) -> ExitCode {
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<ExitCode> {
    if o.fix {
        return fix(ctx, o.dry_run);
    }
    let checks = checks();
    let ok = checks.iter().all(|c| c.ok);
    emit(
        ctx,
        &serde_json::json!({ "checks": checks, "ok": ok }),
        || render(&checks),
    )?;
    Ok(exit(ok))
}

/// A failing check `--fix` can't repair, and why.
#[derive(Serialize)]
struct Unfixable {
    name: String,
    reason: String,
}

fn plan_text(p: Paint, plan: &[(Check, toolchain::Install)], unfixable: &[Unfixable]) -> String {
    let mut s = format!("{}\n", p.title("doctor --fix", "plan"));
    for (c, i) in plan {
        let cmds: Vec<String> = i
            .steps
            .iter()
            .map(|st| toolchain::show(st.argv.as_deref()))
            .collect();
        let wanted = c.wanted.as_deref().unwrap_or("any version");
        s += &format!(
            "  {} {} ({wanted}) with {}: {}\n",
            p.mark_warn(),
            c.name,
            i.name,
            cmds.join(" && ")
        );
    }
    s + &unfixable_text(p, unfixable)
}

fn unfixable_text(p: Paint, unfixable: &[Unfixable]) -> String {
    unfixable
        .iter()
        .map(|u| {
            format!(
                "  {} {}: not fixable automatically, {}\n",
                p.mark_bad(),
                u.name,
                u.reason
            )
        })
        .collect()
}

fn fix(ctx: &Ctx, dry_run: bool) -> Result<ExitCode> {
    let project = paths::project(&std::env::current_dir()?)?;
    let cfg = Config::load(&project);
    let mut plan = vec![];
    let mut unfixable = vec![];
    for c in checks().into_iter().filter(|c| !c.ok) {
        if !toolchain::TOOLS.contains(&c.name.as_str()) {
            let reason = c.fix.clone().or(c.found.clone()).unwrap_or_default();
            unfixable.push(Unfixable {
                name: c.name,
                reason,
            });
            continue;
        }
        // A range like ">=3.9,<4": the first part is what the check compares, so it is the one used.
        let wanted = c.wanted.as_deref().and_then(|w| w.split(',').next());
        let Ok(cfg) = &cfg else {
            unfixable.push(Unfixable {
                name: c.name,
                reason: "fix the config first (see the config check)".into(),
            });
            continue;
        };
        match toolchain::prepare(ctx, cfg, &project, &c.name, wanted) {
            Ok(i) => plan.push((c, i)),
            Err(e) => unfixable.push(Unfixable {
                name: c.name,
                reason: format!("{e:#}"),
            }),
        }
    }
    let steps = |i: &toolchain::Install| -> Vec<serde_json::Value> {
        i.steps
            .iter()
            .map(|s| serde_json::json!({ "op": s.op, "argv": s.argv }))
            .collect()
    };
    let plan_json: Vec<_> = plan
        .iter()
        .map(|(c, i)| {
            let argv = i
                .steps
                .iter()
                .find(|s| s.op == "install")
                .and_then(|s| s.argv.clone());
            serde_json::json!({
                "tool": c.name, "wanted": c.wanted, "provider": i.name,
                "argv": argv, "steps": steps(i),
            })
        })
        .collect();
    if dry_run {
        emit(
            ctx,
            &serde_json::json!({ "plan": plan_json, "not_fixable": unfixable }),
            || {
                let p = Paint::out();
                let mut s = plan_text(p, &plan, &unfixable);
                if !plan.is_empty() {
                    s += &format!(
                        "\n  {}\n",
                        p.next(&format!("{} doctor --fix", crate::brand::BIN))
                    );
                }
                s
            },
        )?;
        return Ok(ExitCode::SUCCESS);
    }
    if !plan.is_empty() {
        if ctx.interactive && !ctx.yes {
            eprint!("{}", plan_text(Paint::err(), &plan, &unfixable));
        }
        if !confirm(ctx, "Run these")? {
            return Err(cancelled());
        }
    }
    let mut results = vec![];
    for (c, i) in &plan {
        eprintln!(
            "{}",
            Paint::err().dim(&format!("Installing {} with {}...", c.name, i.name))
        );
        results.push(match i.run() {
            Ok(()) => serde_json::json!({ "tool": c.name, "ok": true }),
            Err(e) => {
                serde_json::json!({ "tool": c.name, "ok": false, "error": format!("{e:#}") })
            }
        });
    }
    let checks = checks();
    let ok = checks.iter().all(|c| c.ok);
    emit(
        ctx,
        &serde_json::json!({
            "plan": plan_json, "results": results, "not_fixable": unfixable,
            "checks": checks, "ok": ok,
        }),
        || {
            let p = Paint::out();
            let mut s = String::new();
            for r in &results {
                let tool = r["tool"].as_str().unwrap_or("");
                match r["error"].as_str() {
                    None => s += &format!("{} installed {tool}\n", p.mark_ok()),
                    Some(e) => s += &format!("{} failed {tool}: {e}\n", p.mark_bad()),
                }
            }
            if !s.is_empty() {
                s.push('\n');
            }
            s + &unfixable_text(p, &unfixable) + &render(&checks)
        },
    )?;
    Ok(exit(ok))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_match() {
        for (w, f, want) in [
            ("20", "20.11.1", Some(true)),
            ("20.11", "20.11.1", Some(true)),
            ("20.1", "20.11.1", Some(false)),
            ("18", "20.11.1", Some(false)),
            ("v20", "20.1.0", Some(true)),
            (">=18", "20.11.1", Some(true)),
            (">=3.10", "3.9.2", Some(false)),
            (">=3.9,<4", "3.9.2", Some(true)),
            ("^20", "20.1.0", Some(true)),
            ("~20.1", "21.0.0", Some(false)),
            ("stable", "1.85.0", None),
            ("lts/*", "20.1.0", None),
        ] {
            assert_eq!(version_ok(w, f), want, "{w} vs {f}");
        }
    }

    #[test]
    fn parses_tool_output() {
        for (out, want) in [
            ("v20.11.1\n", "20.11.1"),
            ("go version go1.22.1 darwin/arm64", "1.22.1"),
            ("git version 2.43.0", "2.43.0"),
            ("tmux 3.4", "3.4"),
            ("rustc 1.85.0 (4d91de4e4 2025-02-17)", "1.85.0"),
        ] {
            assert_eq!(parse_version(out).as_deref(), Some(want), "{out}");
        }
    }
}
