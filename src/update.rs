//! The daily "a newer version exists" hint, fetched on a background thread.
//!
//! Silent under `--json`, `CI=true`, `JIG_NO_UPDATE_CHECK`, or when stderr isn't a terminal.
//! `JIG_FORCE_UPDATE_CHECK` is test-only: it skips the terminal test and makes exit wait for the
//! check (normally exit waits at most 100 ms and drops a slow answer).

use std::io::IsTerminal;
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::brand;
use crate::output::Ctx;
use crate::state;

const DAY: u64 = 24 * 60 * 60;
const STATE: &str = "update-check";

#[derive(Default, Serialize, Deserialize)]
struct Stamp {
    checked_unix: u64,
}

fn env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("{}{name}", brand::ENV_PREFIX))
}

/// (major, minor, patch, is_pre_release) from `v1.2.3`, `1.2.3-rc.1`, `1.2.3+build`.
fn parse(v: &str) -> Option<(u64, u64, u64, bool)> {
    let v = v.trim().trim_start_matches('v');
    let v = v.split('+').next()?;
    let (core, pre) = match v.split_once('-') {
        Some((c, _)) => (c, true),
        None => (v, false),
    };
    let mut it = core.split('.').map(|p| p.parse::<u64>().ok());
    let t = (it.next()??, it.next()??, it.next()??, pre);
    it.next().is_none().then_some(t)
}

/// Is `latest` a newer release than `current`? Unparseable means no. A pre-release is older than
/// the same release.
pub fn is_newer(latest: &str, current: &str) -> bool {
    match (parse(latest), parse(current)) {
        (Some((a, b, c, lp)), Some((x, y, z, cp))) => (a, b, c, !lp) > (x, y, z, !cp),
        _ => false,
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Throttle (recorded before the request, so failures wait a day too), then ask the API.
fn check() -> Option<String> {
    let due = state::update(STATE, |s: &mut Stamp| {
        let due = now().saturating_sub(s.checked_unix) >= DAY;
        if due {
            s.checked_unix = now();
        }
        Ok(due)
    })
    .ok()?;
    if !due {
        return None;
    }
    let url = env("UPDATE_URL")
        .map(|u| u.to_string_lossy().into_owned())
        .unwrap_or_else(|| brand::RELEASES_API.into());
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .user_agent(format!("{}/{}", brand::BIN, env!("CARGO_PKG_VERSION")))
        .build()
        .ok()?;
    let body: serde_json::Value =
        serde_json::from_str(&client.get(url).send().ok()?.text().ok()?).ok()?;
    let tag = body["tag_name"].as_str()?;
    is_newer(tag, env!("CARGO_PKG_VERSION")).then(|| {
        format!(
            "{} {} is available (you have {}). Upgrade: {} upgrade --self",
            brand::BIN,
            tag.trim_start_matches('v'),
            env!("CARGO_PKG_VERSION"),
            brand::BIN
        )
    })
}

pub struct Pending(Receiver<String>, Duration);

/// Start the check in the background if it applies to this run.
pub fn start(ctx: &Ctx) -> Option<Pending> {
    let forced = env("FORCE_UPDATE_CHECK").is_some();
    if ctx.json
        || env("NO_UPDATE_CHECK").is_some()
        || std::env::var("CI").is_ok_and(|v| v == "true")
        || !(forced || std::io::stderr().is_terminal())
    {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        if let Some(line) = check() {
            let _ = tx.send(line);
        }
    });
    let wait = if forced {
        Duration::from_secs(3)
    } else {
        Duration::from_millis(100)
    };
    Some(Pending(rx, wait))
}

/// Print the notice if the check has an answer within the wait budget.
pub fn finish(p: Option<Pending>) {
    if let Some(Pending(rx, wait)) = p
        && let Ok(line) = rx.recv_timeout(wait)
    {
        eprintln!("{line}");
    }
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn semver_comparison() {
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer("v1.0.0", "1.0.0"));
        assert!(!is_newer("nightly", "1.0.0"));
        assert!(!is_newer("1.0", "0.1.0"));
        assert!(is_newer("v2.0.0+build", "1.9.9"));
    }
}
