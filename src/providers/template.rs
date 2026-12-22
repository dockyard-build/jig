//! Simple providers: a TOML table mapping each op to a command template.
//!
//! - `op = ["prog", "--flag", "{{var}}", "{{args}}"]`: an argv list; each element is one
//!   argument after substitution, and a whole-element `{{args}}` expands to `params.args`.
//! - `op = "prog --flag {{var}}"`: shorthand, split like a shell would (shlex) *before*
//!   substitution, so values can never add arguments.
//! - `op = { sh = "…" }`: run by `sh -c`; values arrive as `$JIG_VAR_<NAME>` and `params.args`
//!   as `"$@"`, never interpolated into the script (`{{…}}` in it is left alone).
//! - `op = { argv = ["prog", …] }`: the array form as a table, so it can carry `capture`.
//! - `capture = true` (with `sh` or `argv`): stdout is captured (at most 16 MiB) and returned as
//!   `{"exit_code", "stdout"}` instead of reaching the terminal.
//! - `{{name?}}` as a whole array element is dropped when no `name` param was given.

use std::collections::BTreeMap;
use std::io::{ErrorKind, Read};
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};

use super::{Kind, Provider, Request, unsupported};
use crate::brand;
use crate::output::JigError;

pub struct Template {
    kind: Kind,
    name: String,
    ops: toml::Table,
}

impl Template {
    pub fn new(kind: Kind, name: &str, ops: toml::Table) -> Template {
        Template {
            kind,
            name: name.into(),
            ops,
        }
    }
}

const ARGS: &str = "args";

/// The most stdout jig will capture from one op.
const MAX_CAPTURE: u64 = 16 * 1024 * 1024;

fn var_error(msg: String) -> anyhow::Error {
    JigError::new("template_var", msg).into()
}

/// Template variables: scalar `params`, plus `project_root` and `worktree` from the context.
fn vars(req: &Request) -> Result<BTreeMap<String, Value>> {
    let mut v = BTreeMap::new();
    v.insert(
        "project_root".into(),
        json!(req.context.project_root.to_string_lossy()),
    );
    if let Some(w) = &req.context.worktree {
        v.insert("worktree".into(), json!(w.to_string_lossy()));
    }
    match &req.params {
        Value::Null => {}
        Value::Object(m) => v.extend(m.iter().map(|(k, x)| (k.clone(), x.clone()))),
        _ => bail!("params must be a JSON object"),
    }
    v.remove(ARGS);
    Ok(v)
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// `params.args` as strings (empty when absent).
fn args(req: &Request) -> Result<Vec<String>> {
    match req.params.get(ARGS) {
        None | Some(Value::Null) => Ok(vec![]),
        Some(Value::Array(a)) => a
            .iter()
            .map(|x| scalar(x).ok_or_else(|| anyhow!("params.args must hold strings or numbers")))
            .collect(),
        Some(_) => bail!("params.args must be an array"),
    }
}

/// A placeholder name: `[A-Za-z_][A-Za-z0-9_]*`. Anything else in `{{…}}` is literal text.
fn ident(s: &str) -> Option<&str> {
    let s = s.trim();
    let mut c = s.chars();
    let ok = c
        .next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|x| x.is_ascii_alphanumeric() || x == '_');
    ok.then_some(s)
}

/// The placeholder name if `s` is exactly one `{{name}}`.
fn whole(s: &str) -> Option<&str> {
    ident(s.strip_prefix("{{")?.strip_suffix("}}")?)
}

/// The name if `s` is exactly one optional placeholder, `{{name?}}`.
fn whole_optional(s: &str) -> Option<&str> {
    ident(s.strip_prefix("{{")?.strip_suffix("?}}")?)
}

/// Replace every `{{name}}` in `s`; a placeholder with no value is an error naming it.
/// Other `{{…}}` (e.g. Go templates like `{{.Names}}`) pass through untouched.
pub(crate) fn substitute(s: &str, vars: &BTreeMap<String, Value>) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find("}}")
            && let Some(n) = after[..end].strip_suffix('?').and_then(ident)
        {
            return Err(var_error(format!(
                "`{{{{{n}?}}}}` is optional only as a whole argument on its own, not part of `{s}`"
            )));
        }
        let found = after
            .find("}}")
            .and_then(|end| ident(&after[..end]).map(|n| (n, end)));
        let Some((name, end)) = found else {
            out.push_str("{{");
            rest = after;
            continue;
        };
        if name == ARGS {
            return Err(var_error(format!(
                "`{{{{args}}}}` must be a whole argument on its own, not part of `{s}`"
            )));
        }
        let v = vars.get(name).ok_or_else(|| {
            var_error(format!(
                "template uses `{{{{{name}}}}}` but no `{name}` param was given"
            ))
        })?;
        let v = scalar(v).ok_or_else(|| {
            var_error(format!(
                "param `{name}` must be a string, number or bool to use in a template"
            ))
        })?;
        out.push_str(&v);
        rest = &after[end + 2..];
    }
    out.push_str(rest);
    Ok(out)
}

fn expand(parts: &[String], req: &Request) -> Result<Vec<String>> {
    let vars = vars(req)?;
    let mut argv = vec![];
    for p in parts {
        if whole(p) == Some(ARGS) {
            argv.extend(args(req)?);
        } else if let Some(name) = whole_optional(p) {
            if name == ARGS {
                return Err(var_error(
                    "`{{args}}` cannot be optional (`{{args?}}`)".into(),
                ));
            }
            match vars.get(name) {
                None | Some(Value::Null) => {}
                Some(v) => argv.push(scalar(v).ok_or_else(|| {
                    var_error(format!(
                        "param `{name}` must be a string, number or bool to use in a template"
                    ))
                })?),
            }
        } else {
            argv.push(substitute(p, &vars)?);
        }
    }
    Ok(argv)
}

fn env_name(var: &str) -> String {
    let up: String = var
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("{}VAR_{up}", brand::ENV_PREFIX)
}

/// Kill a captured child and everything in its process group, then reap it.
fn kill_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    // SAFETY: plain kill(2) on the group we created for this child.
    unsafe {
        libc::kill(-(child.id() as i32), libc::SIGKILL);
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Check a shared provider's op table before it is installed: known ops for `kind`, each a
/// string, an array of strings, `{ sh = … }` or `{ argv = … }`, and no control characters
/// anywhere (it is shown to you for approval).
pub fn check_ops(kind: Kind, ops: &toml::Table) -> Result<(), String> {
    if ops.is_empty() {
        return Err("it defines no ops".into());
    }
    for (op, v) in ops {
        if !kind.ops().contains(&op.as_str()) {
            return Err(format!(
                "`{op}` is not a {kind} op ({})",
                kind.ops().join(", ")
            ));
        }
        let ok = match v {
            toml::Value::String(_) => true,
            toml::Value::Array(a) => !a.is_empty() && a.iter().all(|x| x.is_str()),
            toml::Value::Table(t) => body(t).is_some(),
            _ => false,
        };
        if !ok {
            return Err(format!(
                "op `{op}` must be a string, an array of strings, {{ sh = \"…\" }} or {{ argv = […] }}"
            ));
        }
        if strings(v).any(|s| s.chars().any(crate::scaffold::unsafe_char)) {
            return Err(format!("op `{op}` holds control characters"));
        }
    }
    Ok(())
}

fn strings(v: &toml::Value) -> Box<dyn Iterator<Item = &str> + '_> {
    match v {
        toml::Value::String(s) => Box::new(std::iter::once(s.as_str())),
        toml::Value::Array(a) => Box::new(a.iter().flat_map(strings)),
        toml::Value::Table(t) => Box::new(t.values().flat_map(strings)),
        _ => Box::new(std::iter::empty()),
    }
}

/// What a table-form op runs.
enum Body<'a> {
    Sh(&'a str),
    Argv(Vec<String>),
}

/// A table op is `{ sh = "…" }` or `{ argv = […] }`, each with an optional `capture = true|false`.
fn body(t: &toml::Table) -> Option<Body<'_>> {
    if t.keys()
        .any(|k| !matches!(k.as_str(), "sh" | "argv" | "capture"))
    {
        return None;
    }
    if t.get("capture").is_some_and(|c| !c.is_bool()) {
        return None;
    }
    match (t.get("sh"), t.get("argv")) {
        (Some(s), None) => s.as_str().map(Body::Sh),
        (None, Some(a)) => a
            .as_array()?
            .iter()
            .map(|v| v.as_str().map(String::from))
            .collect::<Option<_>>()
            .map(Body::Argv),
        _ => None,
    }
}

impl Template {
    /// Whether `op`'s definition mentions param `var` (as `{{var}}`, `{{var?}}` or `$JIG_VAR_<VAR>`).
    pub fn references(&self, op: &str, var: &str) -> bool {
        let text = self.ops.get(op).map(|v| v.to_string()).unwrap_or_default();
        let text = text.replace(' ', "");
        text.contains(&format!("{{{{{var}}}}}"))
            || text.contains(&format!("{{{{{var}?}}}}"))
            || text.contains(&env_name(var))
    }

    fn captures(&self, op: &str) -> bool {
        self.ops
            .get(op)
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("capture"))
            .and_then(|c| c.as_bool())
            .unwrap_or(false)
    }

    /// The command `op` would run, after substitution (`sh -c …` for `{ sh = … }` ops).
    pub fn plan(&self, req: &Request) -> Result<Vec<String>> {
        let spec = self
            .ops
            .get(&req.op)
            .ok_or_else(|| unsupported(self.kind, &self.name, &req.op))?;
        let bad = || {
            anyhow!(
                "{} must be a string, an array of strings, {{ sh = \"…\" }} or {{ argv = […] }} (each with an optional `capture = true`)",
                self.what(&req.op)
            )
        };
        match spec {
            toml::Value::String(s) => {
                let parts = shlex::split(s).with_context(|| {
                    format!("{}: unbalanced quotes in `{s}`", self.what(&req.op))
                })?;
                expand(&parts, req)
            }
            toml::Value::Array(a) => {
                let parts: Vec<String> = a
                    .iter()
                    .map(|v| v.as_str().map(String::from))
                    .collect::<Option<_>>()
                    .ok_or_else(bad)?;
                expand(&parts, req)
            }
            toml::Value::Table(t) => match body(t) {
                Some(Body::Sh(script)) => {
                    let mut argv = vec!["sh".into(), "-c".into(), script.into(), "sh".into()];
                    argv.extend(args(req)?);
                    Ok(argv)
                }
                Some(Body::Argv(parts)) => expand(&parts, req),
                None => Err(bad()),
            },
            _ => Err(bad()),
        }
    }

    /// The environment `op` would run with: `JIG_VAR_*` for `{ sh = … }` ops, else nothing.
    pub fn env(&self, req: &Request) -> Result<Vec<(String, String)>> {
        let sh = self
            .ops
            .get(&req.op)
            .and_then(|v| v.as_table())
            .is_some_and(|t| t.contains_key("sh"));
        if !sh {
            return Ok(vec![]);
        }
        Ok(vars(req)?
            .iter()
            .filter_map(|(k, v)| Some((env_name(k), scalar(v)?)))
            .collect())
    }

    fn what(&self, op: &str) -> String {
        format!("{} provider `{}` op `{op}`", self.kind, self.name)
    }

    fn run(&self, mut cmd: Command, req: &Request) -> Result<Value> {
        cmd.current_dir(&req.context.project_root);
        if req.context.json {
            // Keep stdout for jig's one JSON document.
            cmd.stdout(Stdio::from(std::io::stderr()));
        }
        let prog = cmd.get_program().to_string_lossy().into_owned();
        let capture = self.captures(&req.op);
        if capture {
            cmd.stdout(Stdio::piped());
            // Own process group, so a timeout can kill grandchildren too. Only captured
            // (non-interactive) ops: streamed ops keep sharing the terminal's Ctrl-C.
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        }
        let spawn_err = |e: std::io::Error| match e.kind() {
            ErrorKind::NotFound => JigError::new(
                "program_not_found",
                format!(
                    "`{prog}` not found (used by {}), install it and make sure it is on your PATH",
                    self.what(&req.op)
                ),
            )
            .into(),
            _ => anyhow::Error::new(e).context(format!("failed to run `{prog}`")),
        };
        if !capture {
            let status = cmd.status().map_err(spawn_err)?;
            return Ok(json!({ "exit_code": status.code() }));
        }
        let mut child = cmd.spawn().map_err(spawn_err)?;
        // Read on a thread so a hung child can't outlive the deadline.
        let mut pipe = child.stdout.take().expect("piped").take(MAX_CAPTURE + 1);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut out = Vec::new();
            let r = pipe.read_to_end(&mut out).map(|_| out);
            let _ = tx.send(r);
        });
        let got = match req.context.deadline {
            None => rx.recv().ok(),
            Some(d) => rx
                .recv_timeout(d.saturating_duration_since(Instant::now()))
                .ok(),
        };
        let out = match got {
            Some(Ok(out)) if out.len() as u64 <= MAX_CAPTURE => out,
            other => {
                kill_group(&mut child);
                return match other {
                    Some(Err(e)) => Err(e.into()),
                    Some(Ok(_)) => Err(anyhow!(
                        "{} wrote more than {} MiB to stdout",
                        self.what(&req.op),
                        MAX_CAPTURE / 1024 / 1024
                    )),
                    None => Err(JigError::new(
                        "provider_timeout",
                        format!("{} did not finish in time", self.what(&req.op)),
                    )
                    .into()),
                };
            }
        };
        let status = loop {
            if let Some(st) = child.try_wait()? {
                break st;
            }
            if req.context.deadline.is_some_and(|d| Instant::now() >= d) {
                kill_group(&mut child);
                return Err(JigError::new(
                    "provider_timeout",
                    format!("{} did not finish in time", self.what(&req.op)),
                )
                .into());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        Ok(json!({
            "exit_code": status.code(),
            "stdout": String::from_utf8_lossy(&out),
        }))
    }

    fn run_argv(&self, argv: Vec<String>, req: &Request) -> Result<Value> {
        let Some((prog, rest)) = argv.split_first() else {
            bail!("{} is an empty command", self.what(&req.op));
        };
        if req.context.dry_run {
            eprintln!(
                "would run: {}",
                shlex::try_join(argv.iter().map(String::as_str)).unwrap_or_default()
            );
            return Ok(json!({ "dry_run": true, "argv": argv }));
        }
        let mut cmd = Command::new(prog);
        cmd.args(rest);
        self.run(cmd, req)
    }

    fn run_sh(&self, script: &str, req: &Request) -> Result<Value> {
        if req.context.dry_run {
            eprintln!(
                "would run: sh -c {}",
                shlex::try_quote(script).unwrap_or_default()
            );
            return Ok(json!({ "dry_run": true, "sh": script }));
        }
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(script).arg("sh").args(args(req)?);
        cmd.envs(self.env(req)?);
        self.run(cmd, req)
    }
}

impl Provider for Template {
    fn kind(&self) -> Kind {
        self.kind
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn ops(&self) -> Vec<String> {
        self.ops.keys().cloned().collect()
    }

    fn as_template(&self) -> Option<&Template> {
        Some(self)
    }

    fn call(&self, req: &Request) -> Result<Value> {
        if let Some(script) = self
            .ops
            .get(&req.op)
            .and_then(|v| v.as_table())
            .and_then(|t| t.get("sh"))
            .and_then(|v| v.as_str())
        {
            self.plan(req)?; // validates the shape
            return self.run_sh(script, req);
        }
        self.run_argv(self.plan(req)?, req)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn substitutes_and_names_missing_vars() {
        let vars: BTreeMap<String, Value> =
            [("a".into(), json!("x y")), ("n".into(), json!(3))].into();
        assert_eq!(substitute("--a={{a}}/{{ n }}", &vars).unwrap(), "--a=x y/3");
        let e = substitute("{{nope}}", &vars).unwrap_err().to_string();
        assert!(e.contains("`nope`"), "{e}");
        assert_eq!(substitute("{{a", &vars).unwrap(), "{{a");
        assert_eq!(
            substitute("{{.Names}} {{a}}", &vars).unwrap(),
            "{{.Names}} x y"
        );
        assert_eq!(substitute("{{ json . }}", &vars).unwrap(), "{{ json . }}");
        assert!(substitute("x{{args}}", &vars).is_err());
        assert_eq!(whole("{{ args }}"), Some("args"));
        assert_eq!(whole("{{a}}{{b}}"), None);
        assert_eq!(env_name("api-key"), "JIG_VAR_API_KEY");
        let e = substitute("--t={{env?}}", &vars).unwrap_err().to_string();
        assert!(e.contains("whole argument"), "{e}");
    }

    fn req(params: Value) -> Request {
        use crate::providers::Context;
        Request::new(
            Kind::Deploy,
            "deploy",
            params,
            Context {
                project_root: ".".into(),
                worktree: None,
                json: false,
                dry_run: true,
                jig_version: "0".into(),
                deadline: None,
            },
        )
    }

    fn tpl(spec: &str) -> Template {
        Template::new(
            Kind::Deploy,
            "t",
            format!("deploy = {spec}").parse().unwrap(),
        )
    }

    #[test]
    fn optional_elements_drop_when_unset() {
        let t = tpl(r#"["x", "{{env?}}", "y"]"#);
        assert_eq!(t.plan(&req(json!({}))).unwrap(), ["x", "y"]);
        assert_eq!(t.plan(&req(json!({"env": "p"}))).unwrap(), ["x", "p", "y"]);
        assert!(tpl(r#"["x", "{{args?}}"]"#).plan(&req(json!({}))).is_err());
        assert!(tpl(r#"["x", "a{{env?}}"]"#).plan(&req(json!({}))).is_err());
    }

    #[test]
    fn table_ops_validate_shape_and_capture() {
        let ok = tpl(r#"{ argv = ["x", "{{a}}"], capture = true }"#);
        assert!(ok.captures("deploy"));
        assert_eq!(ok.plan(&req(json!({"a": 1}))).unwrap(), ["x", "1"]);
        for bad in [
            r#"{ argv = ["x"], sh = "y" }"#,
            r#"{ argv = ["x"], capture = "yes" }"#,
            r#"{ argv = [1] }"#,
            r#"{ capture = true }"#,
            r#"{ argv = ["x"], extra = 1 }"#,
        ] {
            assert!(tpl(bad).plan(&req(json!({}))).is_err(), "{bad}");
        }
    }
}
