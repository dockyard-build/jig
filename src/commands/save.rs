use std::io::{BufRead, Write};

use anyhow::{Result, bail};
use clap::Args;
use serde_json::json;

use crate::git::{self, ChangeKind};
use crate::output::{Ctx, JigError, emit};
use crate::ui::Paint;
use crate::util::git as run_git;

const TYPES: [&str; 8] = [
    "feat", "fix", "chore", "docs", "refactor", "test", "ci", "perf",
];

#[derive(Args)]
pub struct Opts {
    /// Commit message (omit to build a conventional one interactively)
    pub message: Option<String>,
    /// Also stage untracked files
    #[arg(long)]
    pub all: bool,
    /// List what would be staged and commit nothing
    #[arg(long)]
    pub dry_run: bool,
}

pub fn run(ctx: &Ctx, o: Opts) -> Result<()> {
    let root = git::repo_root(&std::env::current_dir()?)?;
    let all_changes = git::changes(&root)?;
    if all_changes.iter().any(|c| c.kind == ChangeKind::Conflicted) {
        return Err(JigError::new(
            "unresolved_conflicts",
            "some files have unresolved merge conflicts",
        )
        .with_hint("resolve them, `git add` the files, then retry")
        .into());
    }
    let files: Vec<String> = all_changes
        .into_iter()
        .filter(|c| c.staged || o.all || c.kind != ChangeKind::Untracked)
        .map(|c| c.path)
        .collect();

    if o.dry_run {
        return emit(ctx, &json!({"dry_run": true, "files": files}), || {
            let p = Paint::out();
            let mut s = format!(
                "{}\n",
                p.title("save", &format!("would stage {}", count(files.len())))
            );
            for f in &files {
                s += &format!("  {f}\n");
            }
            if !files.is_empty() {
                s += &format!(
                    "\n  {}\n",
                    p.next(&format!("{} save \"<message>\"", crate::brand::BIN))
                );
            }
            s
        });
    }
    if files.is_empty() {
        eprintln!("{}", Paint::err().dim("nothing to commit"));
        return emit(ctx, &json!({"committed": false}), String::new);
    }

    let message = match o.message {
        Some(m) if !m.trim().is_empty() => m,
        _ if ctx.interactive => prompt_message(&mut std::io::stdin().lock())?,
        _ => {
            return Err(JigError::new("usage", "a commit message is required")
                .with_hint(format!("{} save \"<message>\"", crate::brand::BIN))
                .into());
        }
    };

    run_git(&["add", if o.all { "-A" } else { "-u" }], &root)?;
    run_git(&["commit", "-q", "-m", &message], &root)?;
    let sha = run_git(&["rev-parse", "--short", "HEAD"], &root)?;
    let n = run_git(&["show", "--name-only", "--format=", "HEAD"], &root)?
        .lines()
        .count();
    emit(
        ctx,
        &json!({"committed": true, "sha": sha, "message": message, "files": n}),
        || {
            let p = Paint::out();
            format!(
                "{} {}  {}\n",
                p.mark_ok(),
                p.bold(&message),
                p.dim(&format!("{sha} · {}", count(n)))
            )
        },
    )
}

fn count(n: usize) -> String {
    format!("{n} file{}", if n == 1 { "" } else { "s" })
}

pub fn format_message(kind: &str, scope: &str, summary: &str) -> String {
    if scope.is_empty() {
        format!("{kind}: {summary}")
    } else {
        format!("{kind}({scope}): {summary}")
    }
}

fn ask(input: &mut impl BufRead, prompt: &str) -> Result<String> {
    eprint!("{prompt}");
    std::io::stderr().flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        bail!("no input");
    }
    Ok(line.trim().to_string())
}

fn prompt_message(input: &mut impl BufRead) -> Result<String> {
    let kind = loop {
        let k = ask(input, &format!("Type ({}): ", TYPES.join("/")))?;
        if TYPES.contains(&k.as_str()) {
            break k;
        }
        eprintln!(
            "{}",
            Paint::err().dim(&format!("pick one of: {}", TYPES.join(", ")))
        );
    };
    let scope = ask(input, "Scope (optional): ")?;
    let summary = loop {
        let s = ask(input, "Summary: ")?;
        if !s.is_empty() {
            break s;
        }
    };
    Ok(format_message(&kind, &scope, &summary))
}

#[cfg(test)]
mod tests {
    #[test]
    fn builds_conventional_messages() {
        assert_eq!(super::format_message("fix", "", "x"), "fix: x");
        assert_eq!(super::format_message("feat", "cli", "y"), "feat(cli): y");
        let mut input = std::io::Cursor::new("nope\nfeat\napi\n\nadd it\n");
        assert_eq!(
            super::prompt_message(&mut input).unwrap(),
            "feat(api): add it"
        );
    }
}
