//! The output contract: data on stdout, everything else on stderr, one JSON document under --json.

use std::borrow::Cow;
use std::cell::RefCell;
use std::fmt;
use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;

use anyhow::Result;
use serde::Serialize;

#[derive(Debug, Clone)]
pub struct Ctx {
    pub json: bool,
    pub yes: bool,
    pub verbose: u8,
    pub color: bool,
    pub interactive: bool,
}

impl Ctx {
    pub fn from_globals(json: bool, yes: bool, verbose: u8) -> Ctx {
        Ctx {
            json,
            yes,
            verbose,
            color: std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none(),
            interactive: std::io::stdin().is_terminal() && !json,
        }
    }
}

thread_local! {
    /// Set while [`capture`] runs: `emit` stores its value here instead of printing.
    static SINK: RefCell<Option<Option<serde_json::Value>>> = const { RefCell::new(None) };
}

/// Run `f` with this thread's `emit` calls captured instead of printed (for in-process callers
/// such as `jig mcp`); returns `f`'s result and the last value emitted.
pub fn capture<R>(f: impl FnOnce() -> R) -> (R, Option<serde_json::Value>) {
    /// Clears the sink even if `f` panics, so later `emit`s on this thread print again.
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            SINK.with(|s| s.borrow_mut().take());
        }
    }
    SINK.with(|s| *s.borrow_mut() = Some(None));
    let _clear = Clear;
    let r = f();
    (r, SINK.with(|s| s.borrow_mut().take().flatten()))
}

/// Print `value` as pretty JSON when `ctx.json`, else the human rendering, on stdout.
pub fn emit<T: Serialize>(ctx: &Ctx, value: &T, human: impl FnOnce() -> String) -> Result<()> {
    let captured = SINK.with(|s| -> Result<bool> {
        Ok(match s.borrow_mut().as_mut() {
            Some(slot) => {
                *slot = Some(serde_json::to_value(value)?);
                true
            }
            None => false,
        })
    })?;
    if captured {
        return Ok(());
    }
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(value)?);
    } else {
        print!("{}", human());
    }
    Ok(())
}

/// Ask `<prompt>? [y/N]` on stderr. `--yes` answers yes; without a terminal (or under --json)
/// it fails with `confirmation_required` and never touches stdin.
pub fn confirm(ctx: &Ctx, prompt: &str) -> Result<bool> {
    if ctx.yes {
        return Ok(true);
    }
    if !ctx.interactive {
        return Err(JigError::new(
            "confirmation_required",
            format!("confirmation needed: {prompt}?"),
        )
        .with_hint("pass --yes (or --dry-run to preview)")
        .into());
    }
    eprint!("{prompt}? {} ", crate::ui::Paint::err().dim("[y/N]"));
    std::io::stderr().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(line.trim().to_lowercase().as_str(), "y" | "yes"))
}

/// The error for a declined prompt (exit 1).
pub fn cancelled() -> anyhow::Error {
    JigError::new("cancelled", "cancelled").into()
}

/// An error with a stable machine-readable code and an optional hint for the user.
#[derive(Debug, Clone)]
pub struct JigError {
    pub message: String,
    pub code: Cow<'static, str>,
    pub hint: Option<String>,
}

impl JigError {
    pub fn new(code: impl Into<Cow<'static, str>>, message: impl Into<String>) -> JigError {
        JigError {
            message: message.into(),
            code: code.into(),
            hint: None,
        }
    }

    pub fn with_hint(mut self, hint: impl Into<String>) -> JigError {
        self.hint = Some(hint.into());
        self
    }
}

impl fmt::Display for JigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for JigError {}

/// Attach a hint to any error (keeping its code if it already is a `JigError`).
pub fn hint(err: anyhow::Error, hint: impl Into<String>) -> anyhow::Error {
    let mut e = to_jig_error(&err);
    e.hint = Some(hint.into());
    e.into()
}

fn to_jig_error(err: &anyhow::Error) -> JigError {
    match err.downcast_ref::<JigError>() {
        Some(e) => e.clone(),
        None => JigError::new("error", format!("{err:#}")),
    }
}

/// The `{"error": {message, code, hint}}` document printed under --json.
pub fn error_doc(err: &anyhow::Error) -> serde_json::Value {
    let e = to_jig_error(err);
    serde_json::json!({ "error": { "message": e.message, "code": e.code, "hint": e.hint } })
}

/// Report a failure: a JSON error document on stdout under --json, else `error:`/`hint:` on stderr.
pub fn report_error(ctx: &Ctx, err: &anyhow::Error) -> ExitCode {
    let e = to_jig_error(err);
    if ctx.json {
        println!("{:#}", error_doc(err));
    } else {
        let p = crate::ui::Paint::err();
        eprintln!("{} {}", p.bad("error"), e.message);
        if let Some(h) = &e.hint {
            eprintln!("{} {h}", p.dim("hint:"));
        }
    }
    // A bad invocation exits 2, like clap's own usage errors.
    ExitCode::from(if e.code == "usage" { 2 } else { 1 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_clears_its_sink_on_panic() {
        let _ = std::panic::catch_unwind(|| capture(|| panic!("boom")));
        assert!(SINK.with(|s| s.borrow().is_none()));
        let ctx = Ctx::from_globals(true, false, 0);
        let ((), v) = capture(|| emit(&ctx, &1, String::new).unwrap());
        assert_eq!(v, Some(serde_json::json!(1)));
    }
}
