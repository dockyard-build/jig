//! Built-in toolchain providers: mise, brew, rustup and corepack, for installing the tools a
//! project needs. `tool`, `version` and `formula` are the template variables.

use super::super::Provider;
use super::super::template::Template;
use crate::providers::Kind;

fn tpl(name: &str, ops: &str) -> Box<dyn Provider> {
    let table: toml::Table = ops.parse().expect("built-in template is valid TOML");
    Box::new(Template::new(Kind::Toolchain, name, table))
}

pub fn all() -> Vec<Box<dyn Provider>> {
    vec![
        tpl(
            "mise",
            r#"
install = ["mise", "install", "{{tool}}@{{version}}"]
use = ["mise", "use", "--global", "{{tool}}@{{version}}"]
current = ["mise", "current", "{{tool}}"]
"#,
        ),
        tpl("brew", r#"install = ["brew", "install", "{{formula}}"]"#),
        tpl(
            "rustup",
            r#"install = ["rustup", "toolchain", "install", "{{version}}"]"#,
        ),
        tpl(
            "corepack",
            r#"
enable = ["corepack", "enable"]
install = ["corepack", "prepare", "{{tool}}@{{version}}", "--activate"]
"#,
        ),
    ]
}
