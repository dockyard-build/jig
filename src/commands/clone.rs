use std::path::PathBuf;
use std::process::Command;

use anyhow::{Result, bail};

use super::shell;
use crate::detect::{self, StackKind};
use crate::output::Ctx;
use crate::util::run_cmd;

pub fn run(_ctx: &Ctx, repo: &str, dir: Option<PathBuf>, no_install: bool) -> Result<()> {
    let target = match dir {
        Some(d) => d,
        None => PathBuf::from(repo_dir_name(repo)?),
    };
    if target.exists() {
        bail!("`{}` already exists here", target.display());
    }

    eprintln!("Cloning {repo} into {}...", target.display());
    run_cmd(
        Command::new("git")
            .arg("clone")
            .arg("--")
            .arg(repo)
            .arg(&target),
    )?;
    shell::cd_into(&target)?;

    if no_install {
        return Ok(());
    }
    let stack = match detect::detect(&target) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("warning: skipping dependency install: {e:#}");
            return Ok(());
        }
    };
    match (stack.kind, stack.package_manager) {
        (StackKind::Node, Some(pm)) => {
            eprintln!("Installing dependencies with {pm}...");
            run_cmd(Command::new(pm).arg("install").current_dir(&target))
        }
        _ => {
            eprintln!("No package.json, skipping dependency install");
            Ok(())
        }
    }
}

/// Directory name git clone would use: last path segment, minus a trailing `/` and `.git`.
pub(super) fn repo_dir_name(repo: &str) -> Result<String> {
    let trimmed = repo.trim().trim_end_matches('/');
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let name = trimmed.rsplit(['/', ':']).next().unwrap_or_default();
    if name.is_empty() || name == "." || name == ".." {
        bail!("can't work out a directory name from `{repo}`");
    }
    Ok(name.to_string())
}

#[cfg(test)]
mod tests {
    use super::repo_dir_name;

    #[test]
    fn parses_repo_names() {
        for (input, want) in [
            ("https://github.com/octocat/Hello-World", "Hello-World"),
            ("https://github.com/octocat/Hello-World.git", "Hello-World"),
            ("https://github.com/octocat/Hello-World/", "Hello-World"),
            ("https://github.com/octocat/Hello-World.git/", "Hello-World"),
            ("git@github.com:owner/repo.git", "repo"),
            ("git@host:repo.git", "repo"),
            ("https://github.com/me/my.github.io", "my.github.io"),
            ("https://github.com/me/dotgit.gitx", "dotgit.gitx"),
        ] {
            assert_eq!(repo_dir_name(input).unwrap(), want, "{input}");
        }
        assert!(repo_dir_name("git@host:").is_err());
        assert!(repo_dir_name("").is_err());
    }
}
