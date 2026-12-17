use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;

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

pub fn run(_ctx: &Ctx, stack: Stack, dir: &Path, force: bool) -> Result<()> {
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
