//! Rich providers: a `jig-provider-<kind>-<name>` executable speaking the JSON protocol.
//!
//! jig writes one request line to stdin. The provider writes NDJSON to stdout: zero or more
//! `{"event": …}` lines, then one response line `{"ok": true, "result": …}` or
//! `{"ok": false, "error": {"message", "code", "hint"}}`. stderr is passed through.

use std::cell::RefCell;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use serde_json::Value;

use super::{Kind, Provider, Request};
use crate::output::JigError;
use crate::util::stdout_within;

/// The most stdout jig will read from one call.
const MAX_STDOUT: u64 = 16 * 1024 * 1024;

pub struct Exec {
    kind: Kind,
    name: String,
    path: PathBuf,
    events: RefCell<Vec<Value>>,
}

#[derive(Deserialize)]
struct Response {
    ok: bool,
    #[serde(default)]
    result: Value,
    error: Option<ErrorBody>,
}

#[derive(Deserialize)]
struct ErrorBody {
    message: String,
    code: Option<String>,
    hint: Option<String>,
}

#[derive(Deserialize)]
struct Described {
    #[serde(default)]
    ops: Vec<String>,
}

impl Exec {
    pub fn new(kind: Kind, name: &str, path: PathBuf) -> Exec {
        Exec {
            kind,
            name: name.into(),
            path,
            events: RefCell::new(vec![]),
        }
    }

    fn exe(&self) -> String {
        self.path
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.path.display().to_string())
    }

    /// Forward one event: to stderr for humans, into `events` under --json.
    fn event(&self, v: Value, line: &str, json: bool) {
        if json {
            self.events.borrow_mut().push(v);
        } else {
            match v.get("message").and_then(Value::as_str) {
                Some(m) => eprintln!("{m}"),
                None => eprintln!("{line}"),
            }
        }
    }

    /// Read stdout to the end, forwarding each event the moment it arrives; returns the one
    /// non-event line (the response candidate), which must be the last.
    fn read(&self, child: &mut Child, json: bool) -> Result<Option<String>> {
        let out = child.stdout.take().expect("piped");
        let mut reader = BufReader::new(out.take(MAX_STDOUT + 1));
        let (mut last, mut total, mut n) = (None::<(usize, String)>, 0u64, 0usize);
        let not_last = |at: usize| {
            anyhow!(
                "{}: stdout line {at} is not an event (`{{\"event\": …}}`) but more output followed; only the last line may be the response, logs belong on stderr",
                self.exe()
            )
        };
        let mut buf = Vec::new();
        loop {
            buf.clear();
            let read = reader.read_until(b'\n', &mut buf)?;
            if read == 0 {
                return Ok(last.map(|(_, l)| l));
            }
            total += read as u64;
            if total > MAX_STDOUT {
                bail!(
                    "{} wrote more than {} MiB to stdout",
                    self.exe(),
                    MAX_STDOUT / 1024 / 1024
                );
            }
            n += 1;
            let line = String::from_utf8(buf.clone())
                .map_err(|_| anyhow!("{}: stdout line {n} is not UTF-8", self.exe()))?;
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some((at, _)) = last {
                return Err(not_last(at));
            }
            match serde_json::from_str::<Value>(line) {
                Ok(v) if v.get("event").is_some() && v.get("ok").is_none() => {
                    self.event(v, line, json)
                }
                _ => last = Some((n, line.to_string())),
            }
        }
    }
}

impl Provider for Exec {
    fn kind(&self) -> Kind {
        self.kind
    }

    fn name(&self) -> &str {
        &self.name
    }

    /// From `--jig-describe`; empty if the provider doesn't answer within 2s.
    fn ops(&self) -> Vec<String> {
        stdout_within(
            Command::new(&self.path).arg(crate::brand::DESCRIBE_FLAG),
            Duration::from_secs(2),
        )
        .and_then(|s| serde_json::from_str::<Described>(&s).ok())
        .map(|d| d.ops)
        .unwrap_or_default()
    }

    fn call(&self, req: &Request) -> Result<Value> {
        self.events.borrow_mut().clear();
        let body = serde_json::to_string(req)? + "\n";
        let mut child = Command::new(&self.path)
            .current_dir(&req.context.project_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .with_context(|| format!("failed to run {}", self.path.display()))?;
        let mut stdin = child.stdin.take().expect("piped");
        // A thread, so a provider that writes before reading can't deadlock us.
        let writer = std::thread::spawn(move || {
            let _ = stdin.write_all(body.as_bytes());
        });
        let last = match self.read(&mut child, req.context.json) {
            Ok(l) => l,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        let status = child.wait()?;
        let _ = writer.join();
        let resp = last
            .as_deref()
            .and_then(|l| serde_json::from_str::<Response>(l).ok());
        match resp {
            Some(Response {
                ok: false, error, ..
            }) => {
                let e = error.unwrap_or(ErrorBody {
                    message: "failed without an error message".into(),
                    code: None,
                    hint: None,
                });
                Err(JigError {
                    message: format!("{}: {}", self.exe(), e.message),
                    code: e.code.unwrap_or_else(|| "provider_error".into()).into(),
                    hint: e.hint,
                }
                .into())
            }
            Some(Response { result, .. }) if status.success() => Ok(result),
            Some(_) => bail!("{} reported success but exited with {status}", self.exe()),
            None => {
                let why = match last {
                    None => "no output".to_string(),
                    // A secrets provider's stdout may hold values: never echo it.
                    Some(_) if self.kind == Kind::Secrets => {
                        "last line is not a response".to_string()
                    }
                    Some(l) => format!("last line is not a response: `{}`", truncate(&l)),
                };
                Err(JigError::new(
                    "provider_protocol",
                    format!(
                        "{} exited with {status} and no valid response ({why})",
                        self.exe()
                    ),
                )
                .into())
            }
        }
    }

    fn take_events(&self) -> Vec<Value> {
        std::mem::take(&mut self.events.borrow_mut())
    }
}

fn truncate(s: &str) -> String {
    match s.char_indices().nth(200) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}
