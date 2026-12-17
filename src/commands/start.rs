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
    #[arg(value_parser = StackParser)]
    pub stack: Stack,
    /// Directory to create the project in
    pub dir: PathBuf,
    /// Scaffold even if the directory is not empty
    #[arg(long)]
    pub force: bool,
}

/// The stack enum's parser, plus a hint when the argument is really a git URL.
#[derive(Clone)]
struct StackParser;

impl clap::builder::TypedValueParser for StackParser {
    type Value = Stack;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Stack, clap::Error> {
        let inner = clap::builder::EnumValueParser::<Stack>::new();
        inner.parse_ref(cmd, arg, value).map_err(|e| {
            let s = value.to_string_lossy();
            if s.contains("://") || s.starts_with("git@") || s.ends_with(".git") {
                let msg = format!(
                    "`{s}` looks like a git URL, did you mean `{} clone {s}`?",
                    crate::brand::BIN
                );
                cmd.clone().error(clap::error::ErrorKind::InvalidValue, msg)
            } else {
                e
            }
        })
    }

    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        clap::builder::EnumValueParser::<Stack>::new()
            .possible_values()
            .map(|i| Box::new(i.collect::<Vec<_>>().into_iter()) as Box<_>)
    }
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
