//! Built-in agent providers: launch specs for the claude, codex and aider CLIs.
//! `launch_supervised` / `launch_auto` are what `launch` maps to for each mode.

use super::super::Provider;
use super::super::template::Template;
use crate::providers::Kind;

fn tpl(name: &str, ops: &str) -> Box<dyn Provider> {
    let table: toml::Table = ops.parse().expect("built-in template is valid TOML");
    Box::new(Template::new(Kind::Agent, name, table))
}

pub fn all() -> Vec<Box<dyn Provider>> {
    vec![
        tpl(
            "claude",
            r#"
launch_supervised = ["claude", "{{prompt}}"]
launch_auto = ["claude", "-p", "{{prompt}}", "--permission-mode", "acceptEdits"]
"#,
        ),
        tpl(
            "codex",
            r#"
launch_supervised = ["codex", "{{prompt}}"]
launch_auto = ["codex", "exec", "{{prompt}}"]
"#,
        ),
        tpl(
            "aider",
            r#"
launch_supervised = ["aider", "--message", "{{prompt}}"]
launch_auto = ["aider", "--message", "{{prompt}}", "--yes-always"]
"#,
        ),
    ]
}
