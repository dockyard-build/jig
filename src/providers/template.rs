//! Simple providers: a TOML table mapping each op to a command template.
//!
//! - `op = ["prog", "--flag", "{{var}}", "{{args}}"]`: an argv list; each element is one
//!   argument after substitution, and a whole-element `{{args}}` expands to `params.args`.
//! - `op = "prog --flag {{var}}"`: shorthand, split like a shell would (shlex) *before*
//!   substitution, so values can never add arguments.
//! - `op = { sh = "…" }`: run by `sh -c`; values arrive as `$JIG_VAR_<NAME>` and `params.args`
//!   as `"$@"`, never interpolated into the script (`{{…}}` in it is left alone).

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::process::{Command, Stdio};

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

/// Replace every `{{name}}` in `s`; a placeholder with no value is an error naming it.
/// Other `{{…}}` (e.g. Go templates like `{{.Names}}`) pass through untouched.
fn substitute(s: &str, vars: &BTreeMap<String, Value>) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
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

impl Template {
    /// The command `op` would run, after substitution (`sh -c …` for `{ sh = … }` ops).
    pub fn plan(&self, req: &Request) -> Result<Vec<String>> {
        let spec = self
            .ops
            .get(&req.op)
            .ok_or_else(|| unsupported(self.kind, &self.name, &req.op))?;
        let bad = || {
            anyhow!(
                "{} must be a string, an array of strings or {{ sh = \"…\" }}",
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
            toml::Value::Table(t) => match (t.get("sh").and_then(|v| v.as_str()), t.len()) {
                (Some(script), 1) => {
                    let mut argv = vec!["sh".into(), "-c".into(), script.into(), "sh".into()];
                    argv.extend(args(req)?);
                    Ok(argv)
                }
                _ => Err(bad()),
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
        let status = cmd.status().map_err(|e| match e.kind() {
            ErrorKind::NotFound => anyhow!(
                "`{prog}` not found (used by {}), install it and make sure it is on your PATH",
                self.what(&req.op)
            ),
            _ => anyhow::Error::new(e).context(format!("failed to run `{prog}`")),
        })?;
        Ok(json!({ "exit_code": status.code() }))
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
    }
}
