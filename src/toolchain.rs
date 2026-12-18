//! Choosing and running a toolchain provider to install a tool. Tool names and the brew
//! formula map are fixed here; versions from project files are validated before any provider
//! sees them.

use anyhow::Result;
use serde_json::{Value, json};

use crate::brand;
use crate::config::Config;
use crate::output::{Ctx, JigError, hint};
use crate::paths::Project;
use crate::plugins::is_executable;
use crate::providers::{self, Context, Kind, Provider, Request};

/// Tools jig will install. Project files never add to this list.
pub const TOOLS: &[&str] = &[
    "node", "rust", "go", "python", "pnpm", "yarn", "git", "gh", "tmux",
];

const BREW: &[(&str, &str)] = &[
    ("node", "node"),
    ("go", "go"),
    ("python", "python"),
    ("pnpm", "pnpm"),
    ("gh", "gh"),
    ("tmux", "tmux"),
    ("git", "git"),
];

fn formula(tool: &str) -> Option<&'static str> {
    BREW.iter().find(|(t, _)| *t == tool).map(|(_, f)| *f)
}

/// `[0-9A-Za-z.\-_^~>=<*]+`, not starting with `-` (it could read as an option).
pub fn check_version(v: &str) -> Result<()> {
    let ok = !v.is_empty()
        && !v.starts_with('-')
        && v.chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-_^~>=<*".contains(c));
    if ok {
        Ok(())
    } else {
        Err(JigError::new(
            "bad_version",
            format!("`{v}` is not a version {} will pass on", brand::BIN),
        )
        .with_hint("versions use letters, digits and . - _ ^ ~ > = < *")
        .into())
    }
}

/// ">=18" -> "18", "^20.1" -> "20.1", "20.*" -> "20".
fn minimum(v: &str) -> &str {
    v.trim_start_matches(['>', '=', '<', '^', '~', 'v'])
        .trim_end_matches(['*', '.'])
}

fn on_path(bin: &str) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    std::env::split_paths(&path).any(|d| is_executable(&d.join(bin)))
}

/// Can built-in provider `name` install `tool`? Other providers are taken at their word.
fn supports(name: &str, tool: &str) -> bool {
    match name {
        "mise" => true,
        "brew" => formula(tool).is_some(),
        "rustup" => tool == "rust",
        "corepack" => matches!(tool, "pnpm" | "yarn"),
        _ => true,
    }
}

/// The provider to install `tool` with: config `toolchain.provider`, else the first usable on PATH.
pub fn pick(cfg: &Config, tool: &str) -> Result<String> {
    if let Some(p) = cfg.get_str("toolchain.provider") {
        if supports(&p, tool) {
            return Ok(p);
        }
        return Err(hint(
            JigError::new(
                "no_toolchain_provider",
                format!("toolchain provider `{p}` can't install {tool}"),
            )
            .into(),
            "change toolchain.provider or unset it",
        ));
    }
    let later: &[&str] = match tool {
        "rust" => &["rustup"],
        "pnpm" | "yarn" => &["corepack", "brew"],
        _ => &["brew"],
    };
    let found = ["mise"]
        .iter()
        .chain(later)
        .find(|p| on_path(p) && supports(p, tool));
    found.map(|p| p.to_string()).ok_or_else(|| {
        hint(
            JigError::new(
                "no_toolchain_provider",
                format!("no toolchain provider found to install {tool}"),
            )
            .into(),
            "install mise (https://mise.jdx.dev), or set toolchain.provider",
        )
    })
}

/// A command for display; providers that aren't templates have none to show.
pub fn show(argv: Option<&[String]>) -> String {
    argv.map_or("(provider decides)".into(), |a| {
        shlex::try_join(a.iter().map(String::as_str)).unwrap_or_default()
    })
}

pub struct Step {
    pub op: &'static str,
    pub argv: Option<Vec<String>>,
}

pub struct Install {
    pub provider: Box<dyn Provider>,
    pub name: String,
    req: Request,
    pub steps: Vec<Step>,
}

/// Prepare installing `tool` (at `version`, as a project file or the user wrote it).
pub fn prepare(
    ctx: &Ctx,
    cfg: &Config,
    project: &Project,
    tool: &str,
    version: Option<&str>,
) -> Result<Install> {
    if !TOOLS.contains(&tool) {
        return Err(hint(
            JigError::new(
                "unknown_tool",
                format!("don't know how to install `{tool}`"),
            )
            .into(),
            format!("tools: {}", TOOLS.join(", ")),
        ));
    }
    if let Some(v) = version {
        check_version(v)?;
    }
    let name = pick(cfg, tool)?;
    let (provider, _) = providers::resolve(cfg, project, ctx, Kind::Toolchain, &name)?;
    let version = match (name.as_str(), version) {
        ("brew", Some(_)) => {
            eprintln!("brew can't pin versions: installing the latest {tool}");
            "latest".to_string()
        }
        ("rustup", v) => v.unwrap_or("stable").to_string(),
        (_, Some(v)) => minimum(v).to_string(),
        (_, None) => "latest".to_string(),
    };
    let params =
        json!({ "tool": tool, "version": version, "formula": formula(tool).unwrap_or(tool) });
    let req = |op: &str| {
        Request::new(
            Kind::Toolchain,
            op,
            params.clone(),
            Context::new(ctx, project, false),
        )
    };
    let have = provider.ops();
    let steps = ["enable", "install", "use"]
        .into_iter()
        .filter(|op| have.iter().any(|o| o == op))
        .map(|op| Step {
            op,
            argv: provider.as_template().and_then(|t| t.plan(&req(op)).ok()),
        })
        .collect();
    Ok(Install {
        provider,
        name,
        req: req(""),
        steps,
    })
}

impl Install {
    /// Run every step; an error names the step that failed.
    pub fn run(&self) -> Result<()> {
        for s in &self.steps {
            let mut req = self.req.clone();
            req.op = s.op.into();
            let res: Value = self.provider.call(&req)?;
            if let Some(code) = res.get("exit_code").filter(|c| *c != &json!(0)) {
                return Err(JigError::new(
                    "provider_failed",
                    format!("{} {} failed (exit {code})", self.name, s.op),
                )
                .with_hint(format!(
                    "see the output above; `{} doctor` re-checks",
                    brand::BIN
                ))
                .into());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_validated_and_cleaned() {
        for ok in ["20", ">=18", "^20.1", "1.85.0", "stable", "20.*"] {
            assert!(check_version(ok).is_ok(), "{ok}");
        }
        for bad in ["20; rm -rf /", "$(x)", "", "-rf", "a b", "`x`", "a|b"] {
            assert!(check_version(bad).is_err(), "{bad}");
        }
        assert_eq!(minimum(">=18"), "18");
        assert_eq!(minimum("^20.1"), "20.1");
        assert_eq!(minimum("20.*"), "20");
        assert_eq!(minimum("v20"), "20");
    }
}
