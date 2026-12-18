//! How an agent is doing: the provider's `status` op when it has one, else jig's heuristics.

use std::time::{Duration, SystemTime};

use serde::Serialize;
use serde_json::json;

use super::Record;
use super::launch::Mode;
use super::runtime;
use crate::providers::{Kind, Origin, Provider, Request};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Working,
    Waiting,
    Done,
    Failed,
}

impl State {
    pub fn label(self) -> &'static str {
        match self {
            State::Working => "working",
            State::Waiting => "waiting",
            State::Done => "done",
            State::Failed => "failed",
        }
    }

    fn parse(s: &str) -> Option<State> {
        [State::Working, State::Waiting, State::Done, State::Failed]
            .into_iter()
            .find(|x| x.label() == s)
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub state: State,
    pub detail: Option<String>,
}

pub fn running(rec: &Record) -> bool {
    match &rec.session {
        Some(s) => runtime::session_alive(s),
        None => runtime::ours(rec.pid, rec.pid_id.as_deref()),
    }
}

/// jig's own view: exited → done/failed by exit code; supervised and quiet for `idle` → waiting.
pub fn heuristic(rec: &Record, idle: Duration) -> Status {
    let (state, detail) = if !running(rec) {
        match runtime::exit_code(&rec.exit_file()) {
            Some(0) => (State::Done, None),
            Some(c) => (State::Failed, Some(format!("exited with {c}"))),
            None => (State::Failed, Some("stopped without an exit code".into())),
        }
    } else {
        let quiet = std::fs::metadata(&rec.log)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| SystemTime::now().duration_since(t).ok())
            .is_some_and(|d| d >= idle);
        if rec.mode == Mode::Supervised && quiet {
            (State::Waiting, Some("no output for a while".into()))
        } else {
            (State::Working, None)
        }
    };
    Status { state, detail }
}

/// Ask an executable provider that implements `status`; anything unusable falls back.
pub fn status(
    rec: &Record,
    provider: Option<(&dyn Provider, &Origin)>,
    req: impl Fn(serde_json::Value) -> Request,
    idle: Duration,
) -> Status {
    if let Some((p, Origin::Executable(_))) = provider
        && p.ops().iter().any(|o| o == "status")
    {
        let params = json!({
            "pid": rec.pid.filter(|_| running(rec)),
            "log_path": rec.log,
        });
        let r = req(params);
        debug_assert_eq!(r.kind, Kind::Agent);
        if let Ok(v) = p.call(&r)
            && let Some(state) = v["state"].as_str().and_then(State::parse)
        {
            let _ = p.take_events();
            return Status {
                state,
                detail: v["detail"].as_str().map(String::from),
            };
        }
    }
    heuristic(rec, idle)
}
