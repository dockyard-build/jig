//! Per-worktree port blocks and discovery of what is listening. Agents call these directly.

use std::collections::BTreeSet;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::output::JigError;
use crate::paths::Project;
use crate::state;

const STORE: &str = "ports";
const DEFAULT_BASE: u32 = 4000;
const DEFAULT_SIZE: u32 = 10;
/// How many `JIG_PORT_<n>` names `env` exports.
const MAX_ENV_PORTS: u32 = 10;

/// One allocation in the `ports` state file. Indexes are unique machine-wide, across projects.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    trust_key: String,
    /// Worktree name; "." is the main checkout.
    worktree: String,
    index: u32,
}

/// Ports `base..base+size`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Block {
    pub index: u32,
    pub base: u32,
    pub size: u32,
}

impl Block {
    pub fn contains(&self, port: u32) -> bool {
        (self.base..self.base + self.size).contains(&port)
    }

    /// "4010-4019".
    pub fn range(&self) -> String {
        format!("{}-{}", self.base, self.base + self.size - 1)
    }
}

fn setting(cfg: &Config, key: &str, default: u32) -> Result<u32> {
    match cfg.get_str(key) {
        None => Ok(default),
        Some(s) => s.parse::<u32>().ok().filter(|n| *n >= 1).ok_or_else(|| {
            JigError::new(
                "invalid_config",
                format!("{key} must be a positive integer"),
            )
            .into()
        }),
    }
}

fn settings(project: &Project) -> Result<(u32, u32)> {
    let cfg = Config::load(project)?;
    Ok((
        setting(&cfg, "ports.base", DEFAULT_BASE)?,
        setting(&cfg, "ports.block_size", DEFAULT_SIZE)?,
    ))
}

fn make(base: u32, size: u32, index: u32) -> Result<Block> {
    let start = index.checked_mul(size).and_then(|o| base.checked_add(o));
    let b = Block {
        index,
        base: start.unwrap_or(u32::MAX),
        size,
    };
    if start
        .and_then(|s| s.checked_add(size))
        .is_none_or(|end| end > 65_536)
    {
        return Err(JigError::new("ports_exhausted", "no free port blocks left")
            .with_hint("lower ports.base or ports.block_size")
            .into());
    }
    Ok(b)
}

/// Best-effort: no known listener is in the block and every port can be bound on loopback,
/// the wildcard address and (where available) IPv6. `busy` is the set of listening ports.
fn is_free(b: &Block, busy: &BTreeSet<u32>) -> bool {
    (b.base..b.base + b.size).all(|p| {
        let Ok(port) = u16::try_from(p) else {
            return false;
        };
        !busy.contains(&p)
            && TcpListener::bind(("127.0.0.1", port)).is_ok()
            && TcpListener::bind(("0.0.0.0", port)).is_ok()
            // No IPv6 on this host is fine; only "in use" counts.
            && TcpListener::bind(("::", port))
                .err()
                .is_none_or(|e| e.kind() != std::io::ErrorKind::AddrInUse)
    })
}

/// The block for `worktree`: the existing one, else the lowest free index whose ports are all unused.
pub fn block_for(project: &Project, worktree: &str) -> Result<Block> {
    let (base, size) = settings(project)?;
    let key = project.trust_key();
    state::update(STORE, |v: &mut Vec<Entry>| {
        if let Some(e) = v
            .iter()
            .find(|e| e.trust_key == key && e.worktree == worktree)
        {
            return make(base, size, e.index);
        }
        let used: BTreeSet<u32> = v.iter().map(|e| e.index).collect();
        // Limit: lsof runs under the state lock, once per allocation.
        let busy: BTreeSet<u32> = listeners()
            .unwrap_or_default()
            .into_iter()
            .map(|l| l.port)
            .collect();
        for index in (0..).filter(|i| !used.contains(i)) {
            let b = make(base, size, index)?;
            if is_free(&b, &busy) {
                v.push(Entry {
                    trust_key: key.clone(),
                    worktree: worktree.to_string(),
                    index,
                });
                return Ok(b);
            }
        }
        unreachable!("make fails before the index space runs out")
    })
}

/// Blocks allocated to this project's worktrees (nothing is allocated).
pub fn blocks(project: &Project) -> Result<Vec<(String, Block)>> {
    let (base, size) = settings(project)?;
    let key = project.trust_key();
    let all: Vec<Entry> = state::read(STORE)?;
    all.into_iter()
        .filter(|e| e.trust_key == key)
        .map(|e| Ok((e.worktree, make(base, size, e.index)?)))
        .collect()
}

pub fn release(project: &Project, worktree: &str) -> Result<()> {
    release_key(&project.trust_key(), worktree)
}

/// `release` for a registry entry known only by its trust key (`sys clean`).
pub fn release_key(key: &str, worktree: &str) -> Result<()> {
    state::update(STORE, |v: &mut Vec<Entry>| {
        v.retain(|e| !(e.trust_key == key && e.worktree == worktree));
        Ok(())
    })
}

/// `PORT` (the first port) and `JIG_PORT_0`.. for processes running in the worktree.
pub fn env(b: &Block) -> Vec<(String, String)> {
    let mut out = vec![("PORT".to_string(), b.base.to_string())];
    out.extend((0..b.size.min(MAX_ENV_PORTS)).map(|i| {
        (
            format!("{}PORT_{i}", crate::brand::ENV_PREFIX),
            (b.base + i).to_string(),
        )
    }));
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Listener {
    pub port: u32,
    pub pid: u32,
    pub process: String,
    pub cwd: Option<PathBuf>,
}

/// The worktree a listener belongs to: its cwd is inside the worktree (deepest wins), else its
/// port is in the worktree's block. `worktrees` is (name, path).
pub fn owner<'a>(
    l: &Listener,
    worktrees: &'a [(String, PathBuf)],
    blocks: &'a [(String, Block)],
) -> Option<&'a str> {
    l.cwd
        .as_ref()
        .and_then(|c| {
            worktrees
                .iter()
                .filter(|(_, p)| c.starts_with(p))
                .max_by_key(|(_, p)| p.components().count())
        })
        .map(|(n, _)| n.as_str())
        .or_else(|| {
            blocks
                .iter()
                .find(|(_, b)| b.contains(l.port))
                .map(|(n, _)| n.as_str())
        })
}

/// "127.0.0.1:5432", "*:3000", "[::1]:8080" -> port.
fn port_of(addr: &str) -> Option<u32> {
    addr.rsplit_once(':')?.1.parse().ok()
}

/// `lsof -F pcn` output -> (pid, command, port), one per listening socket.
fn parse_lsof(out: &str) -> Vec<(u32, String, u32)> {
    let (mut pid, mut cmd) = (None, String::new());
    let mut res = Vec::new();
    for line in out.lines() {
        let (tag, rest) = line.split_at(line.chars().next().map_or(0, char::len_utf8));
        match tag {
            "p" => (pid, cmd) = (rest.parse().ok(), String::new()),
            "c" => cmd = rest.to_string(),
            "n" if !rest.contains("->") => {
                if let (Some(p), Some(port)) = (pid, port_of(rest)) {
                    res.push((p, cmd.clone(), port));
                }
            }
            _ => {}
        }
    }
    res
}

/// `lsof -a -p .. -d cwd -Fn` output -> (pid, cwd).
fn parse_lsof_cwd(out: &str) -> Vec<(u32, PathBuf)> {
    let mut pid = None;
    let mut res = Vec::new();
    for line in out.lines() {
        if let Some(p) = line.strip_prefix('p') {
            pid = p.parse().ok();
        } else if let (Some(n), Some(p)) = (line.strip_prefix('n'), pid) {
            res.push((p, PathBuf::from(n)));
        }
    }
    res
}

/// `ss -ltnpH` output -> (pid, command, port).
fn parse_ss(out: &str) -> Vec<(u32, String, u32)> {
    out.lines()
        .filter_map(|line| {
            let port = port_of(line.split_whitespace().nth(3)?)?;
            let users = line.split_once("users:((")?.1;
            let name = users.strip_prefix('"')?.split('"').next()?;
            let pid = users.split_once("pid=")?.1;
            let pid = pid
                .split(|c: char| !c.is_ascii_digit())
                .next()?
                .parse()
                .ok()?;
            Some((pid, name.to_string(), port))
        })
        .collect()
}

fn run_stdout(prog: &str, args: &[&str]) -> std::io::Result<String> {
    // Exit status is ignored on purpose: lsof exits 1 when nothing matches.
    let o = Command::new(prog).args(args).output()?;
    Ok(String::from_utf8_lossy(&o.stdout).into_owned())
}

/// Everything listening on TCP. Missing lsof/ss means an empty list plus a warning.
pub fn listeners() -> Result<Vec<Listener>> {
    if cfg!(windows) {
        return Err(JigError::new(
            "unsupported_platform",
            "listing listening ports isn't supported on Windows yet",
        )
        .into());
    }
    let (mut found, from_ss) =
        match run_stdout("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-F", "pcn"]) {
            Ok(out) => (parse_lsof(&out), false),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                match run_stdout("ss", &["-ltnpH"]) {
                    Ok(out) => (parse_ss(&out), true),
                    Err(_) => {
                        eprintln!("warning: neither lsof nor ss is installed, can't list ports");
                        return Ok(vec![]);
                    }
                }
            }
            Err(e) => return Err(e.into()),
        };
    found.sort();
    found.dedup_by(|a, b| a.0 == b.0 && a.2 == b.2);
    let pids: BTreeSet<u32> = found.iter().map(|f| f.0).collect();
    let cwds = if from_ss {
        pids.iter()
            .filter_map(|p| Some((*p, std::fs::read_link(format!("/proc/{p}/cwd")).ok()?)))
            .collect()
    } else if pids.is_empty() {
        vec![]
    } else {
        let list = pids
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        run_stdout("lsof", &["-a", "-p", &list, "-d", "cwd", "-Fn"])
            .map(|o| parse_lsof_cwd(&o))
            .unwrap_or_default()
    };
    Ok(found
        .into_iter()
        .map(|(pid, process, port)| Listener {
            port,
            pid,
            process,
            cwd: cwds.iter().find(|(p, _)| *p == pid).map(|(_, c)| c.clone()),
        })
        .collect())
}

/// Never kill init or ourselves.
pub fn check_killable(pid: u32) -> Result<()> {
    if pid <= 1 || pid == std::process::id() {
        return Err(JigError::new("refused", format!("won't kill pid {pid}")).into());
    }
    Ok(())
}

fn alive(pid: u32) -> bool {
    let up = Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    // A zombie still answers `kill -0` but is gone for our purposes.
    up && !run_stdout("ps", &["-o", "stat=", "-p", &pid.to_string()])
        .is_ok_and(|s| s.trim_start().starts_with('Z'))
}

/// What a failed `kill` meant: the process was already gone, or we couldn't signal it.
enum Sent {
    Ok,
    Gone,
    Failed(String),
}

fn classify_kill(ok: bool, stderr: &str) -> Sent {
    let msg = stderr.trim();
    if ok {
        Sent::Ok
    } else if msg.to_lowercase().contains("no such process") {
        Sent::Gone
    } else {
        Sent::Failed(msg.to_string())
    }
}

fn send(sig: &str, pid: u32) -> Result<Sent> {
    let o = Command::new("kill")
        .args([sig, &pid.to_string()])
        .env("LC_ALL", "C")
        .output()?;
    Ok(classify_kill(
        o.status.success(),
        &String::from_utf8_lossy(&o.stderr),
    ))
}

fn kill_failed(pid: u32, why: &str) -> anyhow::Error {
    JigError::new("kill_failed", format!("couldn't stop pid {pid}: {why}")).into()
}

/// Does this process (same pid and name) still listen on the port? Guards against pid reuse.
/// Not knowing is an error: it must never read as "already gone".
fn holds(l: &Listener) -> Result<bool> {
    let all =
        listeners().map_err(|e| kill_failed(l.pid, &format!("can't list listeners: {e:#}")))?;
    Ok(all
        .iter()
        .any(|x| x.pid == l.pid && x.port == l.port && x.process == l.process))
}

/// How `kill` freed the port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Freed {
    /// The process exited (or was already gone).
    Stopped,
    /// The process still runs but no longer holds the port.
    Released,
}

/// SIGTERM the listener's pid (only that process), wait up to 3s, then SIGKILL. The pid is only
/// signalled while it still holds the port under the same name; fails if it's still alive after.
pub fn kill(l: &Listener) -> Result<Freed> {
    let pid = l.pid;
    check_killable(pid)?;
    if !holds(l)? {
        return Ok(Freed::Stopped); // already gone, or the pid now belongs to something else
    }
    match send("-TERM", pid)? {
        Sent::Gone => return Ok(Freed::Stopped),
        Sent::Failed(m) => return Err(kill_failed(pid, &m)),
        Sent::Ok => {}
    }
    for _ in 0..30 {
        if !alive(pid) {
            return Ok(Freed::Stopped);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if !holds(l)? {
        return Ok(if alive(pid) {
            Freed::Released
        } else {
            Freed::Stopped
        });
    }
    match send("-KILL", pid)? {
        Sent::Gone => return Ok(Freed::Stopped),
        Sent::Failed(m) => return Err(kill_failed(pid, &m)),
        Sent::Ok => {}
    }
    for _ in 0..10 {
        if !alive(pid) {
            return Ok(Freed::Stopped);
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    if holds(l)? {
        Err(kill_failed(pid, "still holding the port after SIGKILL"))
    } else {
        Ok(Freed::Released)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsof_field_output() {
        let out = "p100\ncnode\nn*:3000\nn127.0.0.1:3001\np200\ncpostgres\nn[::1]:5432\nn127.0.0.1:5432->127.0.0.1:9999\np100\ncnode\nn*:3000\n";
        let mut got = parse_lsof(out);
        got.sort();
        assert_eq!(
            got,
            vec![
                (100, "node".into(), 3000),
                (100, "node".into(), 3000),
                (100, "node".into(), 3001),
                (200, "postgres".into(), 5432),
            ]
        );
        assert_eq!(
            parse_lsof_cwd("p100\nn/work/a\np200\nn/work/b\n"),
            vec![(100, "/work/a".into()), (200, "/work/b".into())]
        );
    }

    #[test]
    fn parses_ss_output() {
        let out = "LISTEN 0 511 0.0.0.0:3000 0.0.0.0:* users:((\"node\",pid=4242,fd=19))\nLISTEN 0 4096 [::1]:5432 [::]:* users:((\"postgres\",pid=7,fd=5),(\"postgres\",pid=8,fd=5))\nLISTEN 0 128 127.0.0.1:631 0.0.0.0:*\n";
        assert_eq!(
            parse_ss(out),
            vec![(4242, "node".into(), 3000), (7, "postgres".into(), 5432)]
        );
    }

    #[test]
    fn env_names_and_range() {
        let b = Block {
            index: 1,
            base: 4010,
            size: 12,
        };
        let e = env(&b);
        assert_eq!(e[0], ("PORT".into(), "4010".into()));
        assert_eq!(e.len(), 11);
        assert_eq!(
            e[10],
            (format!("{}PORT_9", crate::brand::ENV_PREFIX), "4019".into())
        );
        assert_eq!(
            Block {
                index: 1,
                base: 4010,
                size: 10
            }
            .range(),
            "4010-4019"
        );
    }

    #[test]
    fn owner_prefers_cwd_then_block() {
        let wts = vec![
            (".".to_string(), PathBuf::from("/r")),
            ("w".to_string(), PathBuf::from("/r/w")),
        ];
        let blocks = vec![(
            "b".to_string(),
            Block {
                index: 0,
                base: 4000,
                size: 10,
            },
        )];
        let l = |port, cwd: Option<&str>| Listener {
            port,
            pid: 5,
            process: "x".into(),
            cwd: cwd.map(PathBuf::from),
        };
        assert_eq!(owner(&l(1, Some("/r/w/sub")), &wts, &blocks), Some("w"));
        assert_eq!(
            owner(&l(4005, Some("/elsewhere")), &wts, &blocks),
            Some("b")
        );
        assert_eq!(owner(&l(9, None), &wts, &blocks), None);
    }

    #[test]
    fn classifies_kill_results() {
        assert!(matches!(classify_kill(true, ""), Sent::Ok));
        assert!(matches!(
            classify_kill(false, "kill: 5: No such process"),
            Sent::Gone
        ));
        assert!(matches!(
            classify_kill(false, "kill: 1: Operation not permitted"),
            Sent::Failed(m) if m.contains("not permitted")
        ));
    }

    #[test]
    fn refuses_init_and_self() {
        assert!(check_killable(1).is_err());
        assert!(check_killable(std::process::id()).is_err());
        assert!(check_killable(std::process::id() + 1).is_ok());
    }
}
