//! Built-in deploy providers: thin wrappers over the vercel, netlify and fly CLIs.
//! `deploy_prod` is what `jig deploy --prod` runs when a provider defines it, `deploy_env` what
//! `--env <name>` runs. `status` captures stdout; `state` turns it into a deployment state.

use super::super::Provider;
use super::super::template::Template;
use crate::providers::Kind;
use serde_json::Value;

/// `@ENV@` in a template stands for the env prefix (`JIG_` unless renamed in brand.rs).
fn tpl(name: &str, ops: &str) -> Box<dyn Provider> {
    let table: toml::Table = ops
        .replace("@ENV@", crate::brand::ENV_PREFIX)
        .parse()
        .expect("built-in template is valid TOML");
    Box::new(Template::new(Kind::Deploy, name, table))
}

pub fn all() -> Vec<Box<dyn Provider>> {
    vec![
        tpl(
            "vercel",
            r#"
deploy = ["vercel", "deploy", "{{args}}"]
deploy_prod = ["vercel", "deploy", "{{args}}", "--prod"]
deploy_env = ["vercel", "deploy", "{{args}}", "--target", "{{env}}"]
status = { sh = 'vercel inspect "${@ENV@VAR_TARGET:?a target is required}" 2>&1', capture = true }
logs = ["vercel", "logs", "{{target}}"]
rollback = ["vercel", "rollback", "{{target}}"]
"#,
        ),
        tpl(
            "netlify",
            r#"
deploy = ["netlify", "deploy", "{{args}}"]
deploy_prod = ["netlify", "deploy", "{{args}}", "--prod"]
deploy_env = ["netlify", "deploy", "{{args}}", "--alias", "{{env}}"]
status = { argv = ["netlify", "status", "--json"], capture = true }
logs = ["netlify", "logs"]
"#,
        ),
        tpl(
            "fly",
            r#"
deploy = ["fly", "deploy", "{{args}}"]
status = { argv = ["fly", "status", "--json"], capture = true }
logs = ["fly", "logs"]
"#,
        ),
    ]
}

/// Map a built-in's captured `status` output to `ready`, `building`, `error` or `unknown`.
/// Anything unrecognised is `unknown`, never an error.
pub fn state(provider: &str, stdout: &str) -> &'static str {
    let json = || serde_json::from_str::<Value>(stdout).ok();
    match provider {
        // `vercel inspect` prints a line like `status  ● Ready`.
        "vercel" => match stdout
            .split_once('●')
            .and_then(|(_, r)| r.split_whitespace().next())
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("ready") => "ready",
            Some("building" | "queued" | "initializing") => "building",
            Some("error" | "canceled") => "error",
            _ => "unknown",
        },
        "fly" => {
            let states: Vec<String> = json()
                .and_then(|v| {
                    v.get("Machines")?
                        .as_array()?
                        .iter()
                        .map(|m| m.get("state")?.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            if states.is_empty() {
                "unknown"
            } else if states.iter().all(|s| s == "started") {
                "ready"
            } else if states.iter().any(|s| s == "failed") {
                "error"
            } else if states
                .iter()
                .any(|s| matches!(s.as_str(), "created" | "starting"))
            {
                "building"
            } else {
                "unknown"
            }
        }
        "netlify" => match json().as_ref().and_then(|v| v.get("siteData")) {
            Some(Value::Object(o)) if !o.is_empty() => "ready",
            _ => "unknown",
        },
        _ => "unknown",
    }
}
