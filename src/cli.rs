use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use crate::output::Ctx;
use crate::plugins;
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};

use crate::commands::{
    clean, config, deploy, open, page_perf, plugin, provider, setup, shell, start, test_perf, trust,
};

#[derive(Parser)]
#[command(name = crate::brand::BIN, version, about = "Run your dev life from the terminal")]
pub struct Cli {
    /// Print machine-readable JSON on stdout (errors included)
    #[arg(long, global = true)]
    pub json: bool,
    /// Accept defaults and skip confirmation prompts
    #[arg(short, long, global = true)]
    pub yes: bool,
    /// More logging on stderr (-v, -vv)
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Print shell completions for jig
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },

    /// Print a shell function that lets `mkcd`, `start` and `setup` cd into the new directory.
    ///
    /// Add `eval "$(jig init zsh)"` to ~/.zshrc (or bash: ~/.bashrc,
    /// fish: `jig init fish | source` in config.fish).
    Init {
        /// Shell to print the wrapper for
        #[arg(value_enum)]
        shell: shell::InitShell,
    },

    /// Create a directory (and parents) and cd into it (needs `jig init`)
    Mkcd {
        /// Directory to create
        dir: PathBuf,
    },

    /// Clone a git repo, install its dependencies and cd into it (needs `jig init`)
    Start {
        /// Repository URL (https://... or git@host:owner/repo.git)
        repo: String,
        /// Skip installing dependencies
        #[arg(long)]
        no_install: bool,
    },

    /// Scaffold a new project from a stack template
    Setup {
        /// Stack to scaffold
        #[arg(value_enum)]
        stack: setup::Stack,
        /// Directory to create the project in
        dir: PathBuf,
        /// Scaffold even if the directory is not empty
        #[arg(long)]
        force: bool,
    },

    /// Open a path in your editor (config `editor`, $VISUAL, $EDITOR, else `code`)
    Open {
        /// Path to open
        #[arg(default_value = ".")]
        path: PathBuf,
    },

    /// Remove build artifacts and caches from the current project
    Clean {
        /// Only list what would be removed
        #[arg(long)]
        dry_run: bool,
    },

    /// Deploy the current project with the configured provider (vercel or netlify)
    Deploy {
        /// Provider to use; overrides config `deploy.provider` (default: vercel)
        #[arg(long)]
        provider: Option<String>,
        /// Deploy to production
        #[arg(long)]
        prod: bool,
        /// Extra arguments passed to the provider CLI (after `--`)
        #[arg(last = true)]
        args: Vec<String>,
    },

    /// Read and write settings (global: <config dir>/jig/config.toml, or $JIG_CONFIG)
    Config {
        #[command(subcommand)]
        action: config::Action,
    },

    /// Install, list, update and remove plugins (`jig-<name>` executables)
    Plugin {
        #[command(subcommand)]
        action: plugin::Action,
    },

    /// List, scaffold and call providers (pluggable backends for deploy, agents and more)
    Provider {
        #[command(subcommand)]
        action: provider::Action,
    },

    /// Review and approve the commands this project's jig.toml defines
    Trust(trust::Opts),

    /// Load test a URL with a built-in HTTP load generator
    TestPerf {
        /// URL to test (https:// is assumed if no scheme is given)
        url: String,
        /// How long to run, e.g. 10s, 1m
        #[arg(short, long, default_value = "10s", value_parser = crate::util::parse_duration)]
        duration: Duration,
        /// Number of concurrent connections
        #[arg(short, long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..))]
        connections: u32,
        /// Per-request timeout, e.g. 5s
        #[arg(long, default_value = "10s", value_parser = crate::util::parse_duration)]
        timeout: Duration,
        /// Show a live chart of RPS and latency (press q to stop early)
        #[arg(long)]
        live: bool,
        #[arg(long, hide = true)]
        json: bool,
        /// Write a report to this file (JSON if it ends in .json, else text)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },

    /// Load a page in headless Chrome and report Web Vitals and page weight
    PagePerf {
        /// URL to analyze (https:// is assumed if no scheme is given)
        url: String,
        /// Path to a Chrome/Chromium binary (default: auto-detect)
        #[arg(long)]
        chrome: Option<PathBuf>,
        #[arg(long, hide = true)]
        json: bool,
        /// Write a report to this file (JSON if it ends in .json, else text)
        #[arg(long)]
        save: Option<PathBuf>,
    },

    /// A plugin: `jig <name> [args]` runs the `jig-<name>` executable
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

impl Cli {
    /// Global flags as a context; the legacy per-command `--json` is an alias for the global one.
    pub fn ctx(&self) -> Ctx {
        let local_json = matches!(
            self.command,
            Commands::TestPerf { json: true, .. } | Commands::PagePerf { json: true, .. }
        );
        Ctx::from_globals(self.json || local_json, self.yes, self.verbose)
    }
}

pub fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let ctx = cli.ctx();
    match cli.command {
        Commands::External(args) => {
            let name = args[0].to_string_lossy();
            if !plugins::discover().iter().any(|p| p.name == name)
                && !plugins::exists_but_broken(&name)
            {
                plugins::unknown_command(&name);
            }
            let project = crate::paths::project(&std::env::current_dir()?)?;
            plugins::exec(&ctx, &project, &name, &args[1..])
        }
        Commands::Provider { action } => provider::run(&ctx, action),
        command => run_builtin(&ctx, command).map(|()| ExitCode::SUCCESS),
    }
}

fn run_builtin(ctx: &Ctx, command: Commands) -> anyhow::Result<()> {
    match command {
        Commands::External(_) | Commands::Provider { .. } => unreachable!("handled in run"),
        Commands::Plugin { action } => plugin::run(ctx, action),
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            generate(shell, &mut cmd, crate::brand::BIN, &mut std::io::stdout());
            Ok(())
        }
        Commands::Init { shell } => shell::init(ctx, shell),
        Commands::Mkcd { dir } => shell::mkcd(ctx, &dir),
        Commands::Start { repo, no_install } => start::run(ctx, &repo, no_install),
        Commands::Setup { stack, dir, force } => setup::run(ctx, stack, &dir, force),
        Commands::Open { path } => open::run(ctx, &path),
        Commands::Clean { dry_run } => clean::run(ctx, dry_run),
        Commands::Deploy {
            provider,
            prod,
            args,
        } => deploy::run(ctx, provider, prod, &args),
        Commands::Config { action } => config::run(ctx, action),
        Commands::Trust(opts) => trust::run(ctx, opts),
        Commands::TestPerf {
            url,
            duration,
            connections,
            timeout,
            live,
            json: _,
            output,
        } => test_perf::run(
            ctx,
            test_perf::Options {
                url,
                duration,
                connections,
                timeout,
                live,
                output,
            },
        ),
        Commands::PagePerf {
            url,
            chrome,
            json: _,
            save,
        } => page_perf::run(ctx, &url, chrome, save),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn cli_is_valid() {
        use clap::CommandFactory;
        super::Cli::command().debug_assert();
    }
}
