//! `jig upgrade --self`: update jig with whatever installed it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Result;
use clap::Args;
use serde_json::json;

use crate::brand;
use crate::output::{Ctx, JigError, emit};
use crate::ui::Paint;
use crate::util::stdout_within;

#[derive(Args)]
pub struct Opts {
    /// Upgrade jig itself
    #[arg(long = "self", required = true)]
    pub this: bool,
    /// Print the command and stop
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Debug, PartialEq)]
enum Method {
    Brew,
    Cargo,
    Manual,
}

fn canon(p: &Path) -> PathBuf {
    p.canonicalize().unwrap_or_else(|_| p.to_path_buf())
}

fn cargo_bin() -> Option<PathBuf> {
    std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".cargo")))
        .map(|h| canon(&h.join("bin")))
}

/// `brew --prefix`, only when brew exists (and answers quickly).
fn brew_prefix() -> Option<PathBuf> {
    let out = stdout_within(
        Command::new("brew").arg("--prefix"),
        std::time::Duration::from_secs(5),
    )?;
    let p = out.trim();
    (!p.is_empty()).then(|| canon(Path::new(p)))
}

fn detect(
    exe: &Path,
    cargo_bin: Option<&Path>,
    brew_prefix: impl FnOnce() -> Option<PathBuf>,
) -> Method {
    if cargo_bin.is_some_and(|b| exe.starts_with(b)) {
        return Method::Cargo;
    }
    match brew_prefix() {
        Some(p) if exe.starts_with(&p) => Method::Brew,
        _ => Method::Manual,
    }
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
    let exe = canon(&std::env::current_exe()?);
    let argv: Vec<&str> = match detect(&exe, cargo_bin().as_deref(), brew_prefix) {
        Method::Brew => vec!["brew", "upgrade", brand::BREW_FORMULA],
        Method::Cargo => vec![
            "cargo",
            "install",
            "--locked",
            "--git",
            brand::REPO_URL,
            brand::CRATE_NAME,
        ],
        Method::Manual => {
            let url = format!("{}/releases", brand::REPO_URL);
            return emit(ctx, &json!({ "method": "manual", "url": url }), || {
                let p = Paint::out();
                format!(
                    "{} {} wasn't installed with brew or cargo\n  {}\n",
                    p.mark_warn(),
                    brand::BIN,
                    p.row("download a release", 0, &url)
                )
            });
        }
    };
    let line = argv.join(" ");
    let doc = json!({ "command": line, "argv": argv });
    if o.dry_run {
        return emit(ctx, &doc, || format!("{line}\n"));
    }
    eprintln!("{}", Paint::err().dim(&line));
    // The child's output goes to stderr so stdout stays one JSON document under --json.
    let status = Command::new(argv[0])
        .args(&argv[1..])
        .stdout(Stdio::from(std::io::stderr()))
        .status()
        .map_err(|e| JigError::new("upgrade_failed", format!("running `{line}`: {e}")))?;
    if !status.success() {
        return Err(JigError::new("upgrade_failed", format!("`{line}` failed ({status})")).into());
    }
    emit(ctx, &doc, || {
        let p = Paint::out();
        format!(
            "{} {}  {}\n",
            p.mark_ok(),
            p.bold("Upgraded"),
            p.dim(&format!("with `{line}`"))
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_install_method() {
        let cargo = PathBuf::from("/h/.cargo/bin");
        let brew = || Some(PathBuf::from("/opt/homebrew"));
        let d = |exe: &str| detect(Path::new(exe), Some(&cargo), brew);
        assert_eq!(d("/h/.cargo/bin/jig"), Method::Cargo);
        assert_eq!(d("/opt/homebrew/Cellar/jig/1/bin/jig"), Method::Brew);
        assert_eq!(d("/usr/local/bin/jig"), Method::Manual);
    }
}
