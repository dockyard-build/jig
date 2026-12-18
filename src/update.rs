//! The daily "a newer version exists" hint.
//!
//! A background thread refreshes the latest release tag in state at most once a day; at exit the
//! notice is printed from state, so it never depends on the network being fast. Silent under
//! `--json`, `CI=true`, `JIG_NO_UPDATE_CHECK`, or when stderr isn't a terminal.
//!
//! Debug builds only (integration tests use them): `JIG_UPDATE_URL` replaces the API URL and
//! `JIG_FORCE_UPDATE_CHECK` skips the terminal test. Release builds ignore both.

use std::io::{IsTerminal, Read};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::brand;
use crate::output::Ctx;
use crate::state;

const DAY: u64 = 24 * 60 * 60;
const STATE: &str = "update-check";
const MAX_BODY: u64 = 256 * 1024;
const EXIT_WAIT: Duration = Duration::from_millis(100);

#[derive(Default, Serialize, Deserialize)]
struct Stamp {
    checked_unix: u64,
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
// ponytail: a pre-release only sorts below its own release; two pre-releases of the same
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

/// Refresh the stored latest tag if the last completed check is over a day old (or dated in the
/// future). The stamp is written after the request, success or not, so a run cut off at exit
/// simply retries next time.
// ponytail: on a blackholed network every run retries and exit waits 100 ms; add a backoff stamp if it matters.
fn refresh() {
    let due = state::read::<Stamp>(STATE)
        .map(|s| s.checked_unix > now() || now() - s.checked_unix >= DAY)
        .unwrap_or(false);
    if !due {
        return;
    }
    let latest = fetch();
    let _ = state::update(STATE, |s: &mut Stamp| {
        s.checked_unix = now();
        if latest.is_some() {
            s.latest = latest;
        }
        Ok(())
    });
}

pub struct Pending(Receiver<()>);

/// Start the refresh in the background if it applies to this run.
pub fn start(ctx: &Ctx) -> Option<Pending> {
    let forced = cfg!(debug_assertions) && env("FORCE_UPDATE_CHECK").is_some();
    if ctx.json
        || env("NO_UPDATE_CHECK").is_some()
        || std::env::var("CI").is_ok_and(|v| v == "true")
        || !(forced || std::io::stderr().is_terminal())
    {
        return None;
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        refresh();
        let _ = tx.send(());
    });
    Some(Pending(rx))
}

/// Print the stored notice. Waits at most 100 ms for the refresh, never longer.
pub fn finish(p: Option<Pending>) {
    let Some(Pending(rx)) = p else { return };
    let _ = rx.recv_timeout(EXIT_WAIT);
    let latest = state::read::<Stamp>(STATE)
        .ok()
        .and_then(|s| s.latest)
        .and_then(|t| normalise(&t));
    if let Some(l) = latest
        && is_newer(&l, env!("CARGO_PKG_VERSION"))
    {
        eprintln!(
            "{b} {l} is available (you have {}). Upgrade: {b} upgrade --self",
            env!("CARGO_PKG_VERSION"),
            b = brand::BIN
        );
    }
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
