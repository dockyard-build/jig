//! The daily "a newer version exists" hint.
//!
//! A detached child process refreshes the latest release tag in state (daily, retried hourly
//! after failures); at exit the notice is printed from state and nothing waits on the network. Silent under
//! `--json`, `CI=true`, `JIG_NO_UPDATE_CHECK`, global config `update.check = false`, or when
//! stderr isn't a terminal.
//!
//! Debug builds only (integration tests use them): `JIG_UPDATE_URL` replaces the API URL and
//! `JIG_FORCE_UPDATE_CHECK` skips the terminal test. Release builds ignore both.

use std::io::{IsTerminal, Read};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::brand;
use crate::output::Ctx;
use crate::state;

const DAY: u64 = 24 * 60 * 60;
const HOUR: u64 = 60 * 60;
/// Hidden subcommand the detached refresh runs as.
pub const REFRESH_CMD: &str = "__update-refresh";
const STATE: &str = "update-check";
const MAX_BODY: u64 = 256 * 1024;

#[derive(Default, Serialize, Deserialize)]
struct Stamp {
    /// Last successful refresh.
    checked_unix: u64,
    /// Last attempt (successful or not); refreshes retry at most hourly.
    attempted_unix: u64,
    /// Latest release tag seen, validated and normalised (no `v`).
    latest: Option<String>,
}

fn env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(format!("{}{name}", brand::ENV_PREFIX))
}

/// (major, minor, patch, is_pre_release) from `v1.2.3` or `1.2.3-rc.1`; ASCII only, no `+build`.
fn parse(v: &str) -> Option<(u64, u64, u64, bool)> {
    let v = v.strip_prefix('v').unwrap_or(v);
    let (core, pre) = match v.split_once('-') {
        Some((c, p)) => {
            let ok = (1..=40).contains(&p.len())
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
            if !ok {
                return None;
            }
            (c, true)
        }
        None => (v, false),
    };
    let mut it = core.split('.').map(|p| {
        (!p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
            .then(|| p.parse::<u64>().ok())
            .flatten()
    });
    let t = (it.next()??, it.next()??, it.next()??, pre);
    it.next().is_none().then_some(t)
}

/// The tag without its `v` when it is a plain release or pre-release version, else None.
fn normalise(tag: &str) -> Option<String> {
    parse(tag)?;
    Some(tag.strip_prefix('v').unwrap_or(tag).to_string())
}

/// Is `latest` a newer release than `current`? Unparseable means no.
// Limit: a pre-release only sorts below its own release; two pre-releases of the same
// version compare equal (no identifier ordering). Upgrade to the `semver` crate if that matters.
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

fn fetch() -> Option<String> {
    let url = match env("UPDATE_URL") {
        Some(u) if cfg!(debug_assertions) => u.to_string_lossy().into_owned(),
        _ => brand::RELEASES_API.into(),
    };
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(2))
        .user_agent(format!("{}/{}", brand::BIN, env!("CARGO_PKG_VERSION")))
        .build()
        .ok()?;
    let mut body = String::new();
    client
        .get(url)
        .send()
        .ok()?
        .take(MAX_BODY)
        .read_to_string(&mut body)
        .ok()?;
    let v: serde_json::Value = serde_json::from_str(&body).ok()?;
    normalise(v["tag_name"].as_str()?)
}

/// What the hidden `__update-refresh` child runs: fetch, and on success record the check.
pub fn refresh() {
    if let Some(latest) = fetch() {
        let _ = update_stamp(|s| {
            s.checked_unix = now();
            s.latest = Some(latest.clone());
        });
    }
}

/// Read-modify-write the stamp; an unreadable state file is replaced rather than wedging the
/// check forever.
fn update_stamp<R>(f: impl Fn(&mut Stamp) -> R) -> Option<R> {
    let run = || state::update(STATE, |s: &mut Stamp| Ok(f(s)));
    run().ok().or_else(|| {
        let _ = std::fs::remove_file(
            crate::paths::state_dir()
                .ok()?
                .join(format!("{STATE}.json")),
        );
        run().ok()
    })
}

/// Global config `update.check` (default true). Read from the global file only, so a project
/// can't turn it on or off.
fn configured_on() -> bool {
    crate::paths::config_file()
        .and_then(|f| crate::config::Config::from_parts(f, None, Default::default()))
        .ok()
        .and_then(|c| c.get_global("update.check"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Should this run take part in update checks at all?
pub fn applies(ctx: &Ctx) -> bool {
    let forced = cfg!(debug_assertions) && env("FORCE_UPDATE_CHECK").is_some();
    !(ctx.json
        || env("NO_UPDATE_CHECK").is_some()
        || !configured_on()
        || std::env::var("CI").is_ok_and(|v| v == "true")
        || !(forced || std::io::stderr().is_terminal()))
}

/// At exit: print the notice from state (never the network), then, when a refresh is due
/// (checked over a day ago and attempted over an hour ago), stamp the attempt and start a
/// detached child to do it. Nothing here waits.
pub fn finish() {
    let stamp: Stamp = state::read(STATE).unwrap_or_default();
    if let Some(l) = stamp.latest.as_deref().and_then(normalise)
        && is_newer(&l, env!("CARGO_PKG_VERSION"))
    {
        eprintln!(
            "{b} {l} is available (you have {}). Upgrade: {b} upgrade --self",
            env!("CARGO_PKG_VERSION"),
            b = brand::BIN
        );
    }
    let due = update_stamp(|s| {
        let t = now();
        let due = (s.checked_unix > t || t - s.checked_unix >= DAY)
            && (s.attempted_unix > t || t - s.attempted_unix >= HOUR);
        if due {
            s.attempted_unix = t;
        }
        due
    });
    if due == Some(true) {
        spawn_refresh();
    }
}

fn spawn_refresh() {
    use std::process::{Command, Stdio};
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut cmd = Command::new(exe);
    cmd.arg(REFRESH_CMD)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
    // Never waited on: it outlives us and is reparented.
    let _ = cmd.spawn();
}

#[cfg(test)]
mod tests {
    use super::{is_newer, normalise};

    #[test]
    fn semver_comparison() {
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "1.0.0-rc.1"));
        assert!(!is_newer("1.0.0-rc.1", "1.0.0"));
        assert!(!is_newer("v1.0.0", "1.0.0"));
        assert!(!is_newer("nightly", "1.0.0"));
        assert!(!is_newer("1.0", "0.1.0"));
        assert!(!is_newer("v2.0.0+build", "1.9.9"));
    }

    #[test]
    fn tags_are_validated() {
        assert_eq!(normalise("v1.2.3").as_deref(), Some("1.2.3"));
        assert_eq!(normalise("1.2.3-rc.1").as_deref(), Some("1.2.3-rc.1"));
        for bad in [
            "v1.2.3\x1b[31m",
            "1.2.3-\x1b[0m",
            "+1.2.3",
            "1.2.3-",
            "１.2.3",
            "1.2.3-é",
        ] {
            assert_eq!(normalise(bad), None, "{bad:?}");
        }
        assert_eq!(normalise(&format!("1.2.3-{}", "a".repeat(41))), None);
    }
}
