use std::path::PathBuf;
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Args, ValueEnum};

use super::shell;
use crate::output::Ctx;
use crate::util::run_cmd;

#[derive(Clone, Copy, ValueEnum)]
pub enum Stack {
    /// Next.js app via `pnpm create next-app`
    Nextjs,
    /// Rust binary crate via `cargo init`
    Rust,
    /// Rust library crate via `cargo init --lib`
    RustLib,
}

#[derive(Args)]
pub struct Opts {
    /// Stack to scaffold (nextjs, rust, rust-lib)
    #[arg(value_parser = parse_stack)]
    pub stack: Stack,
    /// Directory to create the project in
    pub dir: PathBuf,
    /// Scaffold even if the directory is not empty
    #[arg(long)]
    pub force: bool,
}

/// `start <url>` is a common slip for `clone <url>`; say so instead of listing stacks.
fn parse_stack(s: &str) -> Result<Stack, String> {
    if s.contains("://") || s.starts_with("git@") || s.ends_with(".git") {
        return Err(format!(
            "`{s}` looks like a git URL, did you mean `{} clone {s}`?",
            crate::brand::BIN
        ));
    }
    Stack::from_str(s, true).map_err(|_| {
        let names: Vec<_> = Stack::value_variants()
            .iter()
            .filter_map(|v| v.to_possible_value())
            .map(|v| v.get_name().to_string())
            .collect();
        format!(
            "unknown stack `{s}` (expected one of: {})",
            names.join(", ")
        )
    })
}

pub fn run(_ctx: &Ctx, o: Opts) -> Result<()> {
    let (stack, dir, force) = (o.stack, o.dir.as_path(), o.force);
    if dir.exists() {
        let mut entries =
            std::fs::read_dir(dir).with_context(|| format!("reading {}", dir.display()))?;
        if entries.next().is_some() && !force {
            bail!(
                "{} is not empty (use --force to scaffold anyway)",
                dir.display()
            );
        }
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    eprintln!(
        "Setting up a {} project in {}",
        stack.to_possible_value().unwrap().get_name(),
        dir.display()
    );

    let mut cmd = match stack {
        Stack::Nextjs => {
            let mut c = Command::new("pnpm");
            c.args(["create", "next-app@latest", "."]);
            c
        }
        Stack::Rust | Stack::RustLib => {
            let mut c = Command::new("cargo");
            c.args([
                "init",
                if matches!(stack, Stack::Rust) {
                    "--bin"
                } else {
                    "--lib"
                },
            ]);
            c
        }
    };
    run_cmd(cmd.current_dir(dir))?;
    shell::cd_into(dir)
}
