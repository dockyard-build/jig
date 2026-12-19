use std::path::PathBuf;
use std::process::Command;

use anyhow::{Result, bail};
use serde_json::json;

use super::shell;
use crate::detect;
use crate::output::{Ctx, emit};
use crate::ui::Paint;
use crate::util::run_cmd_err;
use crate::worktree::detected_install;

pub fn run(ctx: &Ctx, repo: &str, dir: Option<PathBuf>, no_install: bool) -> Result<()> {
    let target = match dir {
        Some(d) => d,
        None => PathBuf::from(repo_dir_name(repo)?),
    };
    if target.exists() {
        bail!("`{}` already exists here", target.display());
    }

    let p = Paint::err();
    eprintln!(
        "{}",
        p.dim(&format!("Cloning {repo} into {}...", target.display()))
    );
    run_cmd_err(
        crate::util::git_cmd()
            .arg("clone")
            .arg("--")
            .arg(repo)
            .arg(&target),
    )?;
    if !no_install {
        if let Err(e) = detect::detect(&target) {
            eprintln!("{} skipping dependency install: {e:#}", p.mark_warn());
        } else if let Some(argv) = detected_install(&target) {
            eprintln!("{}", p.dim(&format!("Running `{}`...", argv.join(" "))));
            run_cmd_err(Command::new(&argv[0]).args(&argv[1..]).current_dir(&target))?;
        } else {
            eprintln!(
                "{}",
                p.dim("No dependencies detected, skipping dependency install")
            );
        }
    }
    let abs = target.canonicalize()?;
    emit(ctx, &json!({ "dir": abs }), String::new)?;
    eprintln!(
        "{} {}  {}",
        p.mark_ok(),
        p.bold("Cloned"),
        p.dim(&abs.display().to_string())
    );
    shell::cd_into(&target)
}

/// Directory name git clone would use: last path segment, minus a trailing `/` and `.git`.
pub(super) fn repo_dir_name(repo: &str) -> Result<String> {
    // Local paths on Windows use `\` too.
    let seps: &[char] = if cfg!(windows) {
        &['/', ':', '\\']
    } else {
        &['/', ':']
    };
    let trimmed = repo
        .trim()
        .trim_end_matches(|c| c != ':' && seps.contains(&c));
    let trimmed = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let name = trimmed.rsplit(seps).next().unwrap_or_default();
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
        #[cfg(windows)]
        assert_eq!(repo_dir_name(r"C:\tmp\src.git\").unwrap(), "src");
    }
}
