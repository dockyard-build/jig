//! `jig guard`: the resident watcher, its login service, pause and log.

use std::fmt::Write as _;
use std::time::Duration;

use anyhow::Result;
use clap::Subcommand;
use serde_json::{Value, json};

use crate::config::Config;
use crate::guard::{self, Action as Did, ServiceChange};
use crate::output::{Ctx, emit};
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
                    eprintln!("{e}; exiting");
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
                let mut out = String::new();
                let _ = writeln!(
                    out,
                    "guard: {}{}",
                    if s.running { "running" } else { "not running" },
                    s.pid.map(|p| format!(" (pid {p})")).unwrap_or_default()
                );
                let _ = writeln!(
                    out,
                    "service: {}",
                    match (&s.service, s.installed) {
                        (Some(p), true) => format!("installed at {}", p.display()),
                        _ => "not installed".into(),
                    }
                );
                if let Some(p) = &s.paused_until {
                    let _ = writeln!(out, "paused until {p}");
                }
                let b = &s.budgets;
                let _ = writeln!(
                    out,
                    "mode: {:?}; disk warn {} GB, critical {} GB, target {} GB; cpu {}% for {} min; idle {} h",
                    b.mode,
                    b.disk_warn_gb,
                    b.disk_critical_gb,
                    b.disk_target_gb,
                    b.cpu_percent,
                    b.cpu_minutes,
                    b.idle_hours
                );
                if let Some(t) = &s.last_tick {
                    let free = s
                        .free_bytes
                        .map(|f| human_bytes(f as f64))
                        .unwrap_or_default();
                    let _ = writeln!(out, "last tick {t}: {free} free");
                }
                if let Some(t) = &s.last_scan {
                    let _ = writeln!(out, "last scan {t}");
                }
                for a in &s.last_actions {
                    let _ = writeln!(out, "  {}", log_line(a));
                }
                out
            })
        }
        Action::Log { lines } => {
            let v = guard::log_tail(lines)?;
            emit(ctx, &v, || {
                if v.is_empty() {
                    return "the guard has done nothing yet\n".into();
                }
                v.iter().map(|a| log_line(a) + "\n").collect()
            })
        }
        Action::Pause { duration } => {
            let until = guard::pause(duration)?;
            let secs = until
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs());
            let t = rfc3339(secs as i64);
            emit(ctx, &json!({ "paused_until": t }), || {
                format!("guard paused until {t}\n")
            })
        }
        Action::Resume => {
            let was = guard::resume()?;
            emit(ctx, &json!({ "resumed": was }), || {
                if was {
                    "guard resumed\n"
                } else {
                    "guard was not paused\n"
                }
                .into()
            })
        }
    }
}

fn service_text(c: &ServiceChange, done: &str, would: &str) -> String {
    let mut out = format!(
        "{} {}\n",
        if c.dry_run { would } else { done },
        c.path.display()
    );
    for cmd in &c.commands {
        let _ = writeln!(out, "  {}{cmd}", if c.dry_run { "would run: " } else { "" });
    }
    out
}

fn render_actions(actions: &[Did]) -> String {
    if actions.is_empty() {
        return "nothing to do\n".into();
    }
    actions
        .iter()
        .map(|a| log_line(&serde_json::to_value(a).unwrap_or_default()) + "\n")
        .collect()
}

/// One log entry as a line of text.
fn log_line(a: &Value) -> String {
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
    let line = if time.is_empty() {
        what
    } else {
        format!("{time} {what}")
    };
    printable(&line).into_owned()
}
