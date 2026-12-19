//! `jig guard`: the resident watcher, its login service, pause and log.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::Result;
use clap::Subcommand;
use serde_json::{Value, json};

use crate::config::Config;
use crate::guard::{self, Action as Did, ServiceChange};
use crate::output::{Ctx, emit};
use crate::ui::Paint;
use crate::util::{human_bytes, printable};
use crate::worktree::rfc3339;

#[derive(Subcommand)]
pub enum Action {
    /// Watch in the foreground: what the service runs
    Run {
        /// Run one tick, print what it did and exit
        #[arg(long)]
        once: bool,
        /// Remove and stop nothing; log what would be done
        #[arg(long)]
        dry_run: bool,
    },
    /// Install and start the login service (launchd on macOS, systemd --user on Linux)
    Install {
        /// Show what would be written and run, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Stop the login service and remove it
    Uninstall {
        /// Show what would be removed, change nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Show whether the guard runs, its budgets, last tick and last actions
    Status,
    /// Print the guard's log of what it did
    Log {
        /// How many lines
        #[arg(short = 'n', long, default_value_t = 20)]
        lines: usize,
    },
    /// Make the guard do nothing for a while (30m, 2h, 1d)
    Pause {
        #[arg(value_parser = parse_pause)]
        duration: Duration,
    },
    /// End a pause
    Resume,
}

fn parse_pause(s: &str) -> Result<Duration, String> {
    match s.strip_suffix('d').map(str::parse::<u64>) {
        Some(Ok(n)) if n > 0 => Ok(Duration::from_secs(n * 86_400)),
        Some(_) => Err(format!("invalid duration `{s}` (try 30m, 2h, 1d)")),
        None => crate::util::parse_duration(s),
    }
}

pub fn run(ctx: &Ctx, action: Action) -> Result<()> {
    match action {
        Action::Run { once, dry_run } => {
            let actions = match guard::run(once, dry_run) {
                // The service started while another guard runs: exit 0 so launchd doesn't
                // restart it.
                Err(e)
                    if !once
                        && e.downcast_ref::<crate::output::JigError>()
                            .is_some_and(|j| j.code == "guard_running") =>
                {
                    eprintln!("{} {e}; exiting", Paint::err().mark_warn());
                    return Ok(());
                }
                r => r?,
            };
            emit(
                ctx,
                &json!({ "dry_run": dry_run, "actions": actions }),
                || render_actions(&actions),
            )
        }
        Action::Install { dry_run } => {
            let c = guard::install(dry_run)?;
            emit(ctx, &c, || service_text(&c, "installed", "would install"))
        }
        Action::Uninstall { dry_run } => {
            let c = guard::uninstall(dry_run)?;
            let done = if c.removed {
                "removed"
            } else {
                "not installed:"
            };
            emit(ctx, &c, || service_text(&c, done, "would remove"))
        }
        Action::Status => {
            let s = guard::status(&Config::load_cwd()?)?;
            emit(ctx, &s, || {
                let p = Paint::out();
                let mut out = String::new();
                let state = if s.running {
                    format!("{} running", p.mark_ok())
                } else {
                    format!("{} not running", p.mark_warn())
                };
                let pid = s
                    .pid
                    .map(|n| format!("  {}", p.dim(&format!("pid {n}"))))
                    .unwrap_or_default();
                let _ = writeln!(out, "{}", p.title("guard", ""));
                let _ = writeln!(out, "  {}", p.row("status", 7, &format!("{state}{pid}")));
                let service = match (&s.service, s.installed) {
                    (Some(f), true) => format!("installed at {}", f.display()),
                    _ => "not installed".into(),
                };
                let _ = writeln!(out, "  {}", p.row("service", 7, &service));
                if let Some(t) = &s.paused_until {
                    let _ = writeln!(out, "  {}", p.row("paused", 7, &format!("until {t}")));
                }
                if let Some(t) = &s.last_tick {
                    let free = s
                        .free_bytes
                        .map(|f| human_bytes(f as f64))
                        .unwrap_or_default();
                    let _ = writeln!(out, "  {}", p.row("tick", 7, &format!("{t}  {free} free")));
                }
                if let Some(t) = &s.last_scan {
                    let _ = writeln!(out, "  {}", p.row("scan", 7, t));
                }
                let b = &s.budgets;
                let _ = writeln!(out, "\n{}", p.heading("Budgets"));
                for (l, v) in [
                    ("mode", format!("{:?}", b.mode)),
                    (
                        "disk",
                        format!(
                            "warn {} GB, critical {} GB, target {} GB",
                            b.disk_warn_gb, b.disk_critical_gb, b.disk_target_gb
                        ),
                    ),
                    (
                        "cpu",
                        format!("{}% for {} min", b.cpu_percent, b.cpu_minutes),
                    ),
                    ("idle", format!("{} h", b.idle_hours)),
                ] {
                    let _ = writeln!(out, "  {}", p.row(l, 5, &v));
                }
                if !s.last_actions.is_empty() {
                    let _ = writeln!(out, "\n{}", p.heading("Last actions"));
                    for a in &s.last_actions {
                        let _ = writeln!(out, "  {}", log_line(p, a));
                    }
                }
                out
            })
        }
        Action::Log { lines } => {
            let v = guard::log_tail(lines)?;
            emit(ctx, &v, || {
                if v.is_empty() {
                    return format!("{}\n", Paint::out().dim("the guard has done nothing yet"));
                }
                let p = Paint::out();
                v.iter().map(|a| log_line(p, a) + "\n").collect()
            })
        }
        Action::Pause { duration } => {
            let until = guard::pause(duration)?;
            let secs = until
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let t = rfc3339(secs as i64);
            emit(ctx, &json!({ "paused_until": t }), || {
                format!("{} guard paused until {t}\n", Paint::out().mark_ok())
            })
        }
        Action::Resume => {
            let was = guard::resume()?;
            emit(ctx, &json!({ "resumed": was }), || {
                let p = Paint::out();
                if was {
                    format!("{} guard resumed\n", p.mark_ok())
                } else {
                    format!("{} guard was not paused\n", p.mark_warn())
                }
            })
        }
    }
}

fn service_text(c: &ServiceChange, done: &str, would: &str) -> String {
    let p = Paint::out();
    let mut out = if c.dry_run {
        format!("{} {} {}\n", p.dim("-"), would, c.path.display())
    } else {
        format!("{} {} {}\n", p.mark_ok(), done, c.path.display())
    };
    for cmd in &c.commands {
        let _ = writeln!(
            out,
            "  {}{cmd}",
            if c.dry_run {
                p.dim("would run: ")
            } else {
                String::new()
            }
        );
    }
    out
}

fn render_actions(actions: &[Did]) -> String {
    let p = Paint::out();
    if actions.is_empty() {
        return format!("{}\n", p.dim("nothing to do"));
    }
    actions
        .iter()
        .map(|a| log_line(p, &serde_json::to_value(a).unwrap_or_default()) + "\n")
        .collect()
}

/// One log entry as a line of text, the time dim. Text from outside goes through `printable`.
fn log_line(p: Paint, a: &Value) -> String {
    let s = |k: &str| a[k].as_str().unwrap_or_default().to_string();
    let what = match s("action").as_str() {
        "notify" => format!("notified: {}: {}", s("title"), s("body")),
        "scan" => format!(
            "scanned: {} items, {} safe",
            a["items"],
            human_bytes(a["safe_bytes"].as_f64().unwrap_or(0.0))
        ),
        "remove" => format!(
            "{} {} ({} freed)",
            s("result"),
            s("path"),
            human_bytes(a["freed"].as_f64().unwrap_or(0.0).max(0.0))
        ),
        "prune" => format!("pnpm store: {}", s("result")),
        "stop" => format!(
            "{} {} (pid {}, {}) in {}",
            s("result"),
            s("name"),
            a["pid"],
            s("reason"),
            s("cwd")
        ),
        "error" => format!("error: {}", s("message")),
        other => other.to_string(),
    };
    let time = s("time");
    let what = printable(&what);
    if time.is_empty() {
        what.into_owned()
    } else {
        format!("{} {what}", p.dim(&printable(&time)))
    }
}
