//! Built-in deploy providers: thin wrappers over the vercel, netlify and fly CLIs.
//! `deploy_prod` is what `jig deploy --prod` runs when a provider defines it.

use super::super::Provider;
use super::super::template::Template;
use crate::providers::Kind;

fn tpl(name: &str, ops: &str) -> Box<dyn Provider> {
    let table: toml::Table = ops.parse().expect("built-in template is valid TOML");
    Box::new(Template::new(Kind::Deploy, name, table))
}

pub fn all() -> Vec<Box<dyn Provider>> {
    vec![
        tpl(
            "vercel",
            r#"
deploy = ["vercel", "deploy", "{{args}}"]
deploy_prod = ["vercel", "deploy", "{{args}}", "--prod"]
status = ["vercel", "ls"]
logs = ["vercel", "logs", "{{target}}"]
rollback = ["vercel", "rollback", "{{target}}"]
"#,
        ),
        tpl(
            "netlify",
            r#"
deploy = ["netlify", "deploy", "{{args}}"]
deploy_prod = ["netlify", "deploy", "{{args}}", "--prod"]
status = ["netlify", "status"]
logs = ["netlify", "logs"]
"#,
        ),
        tpl(
            "fly",
            r#"
deploy = ["fly", "deploy", "{{args}}"]
status = ["fly", "status"]
logs = ["fly", "logs"]
"#,
        ),
    ]
}
