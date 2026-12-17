mod commands;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};

use commands::{clean, config, deploy, open, page_perf, setup, shell, start, test_perf};

#[derive(Parser)]
#[command(name = "thunk", version, about = "Run your dev life from the terminal")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Print shell completions for thunk
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },

    /// Print a shell function that lets `mkcd`, `start` and `setup` cd into the new directory.
    ///
    /// Add `eval "$(thunk init zsh)"` to ~/.zshrc (or bash: ~/.bashrc,
    /// fish: `thunk init fish | source` in config.fish).
    Init {
        /// Shell to print the wrapper for
        #[arg(value_enum)]
        shell: shell::InitShell,
    },

    /// Create a directory (and parents) and cd into it (needs `thunk init`)
    Mkcd {
        /// Directory to create
        dir: PathBuf,
    },

    /// Clone a git repo, install its dependencies and cd into it (needs `thunk init`)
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
        /// Don't ask for confirmation
        #[arg(short, long)]
        yes: bool,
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

    /// Read and write settings (global: <config dir>/thunk/config.toml, or $THUNK_CONFIG)
    Config {
        #[command(subcommand)]
        action: config::Action,
    },

    /// Load test a URL with a built-in HTTP load generator
    TestPerf {
        /// URL to test (https:// is assumed if no scheme is given)
        url: String,
        /// How long to run, e.g. 10s, 1m
        #[arg(short, long, default_value = "10s", value_parser = commands::parse_duration)]
        duration: Duration,
        /// Number of concurrent connections
        #[arg(short, long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..))]
        connections: u32,
        /// Per-request timeout, e.g. 5s
        #[arg(long, default_value = "10s", value_parser = commands::parse_duration)]
        timeout: Duration,
        /// Show a live chart of RPS and latency (press q to stop early)
        #[arg(long)]
        live: bool,
        /// Print the summary as JSON
        #[arg(long)]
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
        /// Print only JSON on stdout
        #[arg(long)]
        json: bool,
        /// Write a report to this file (JSON if it ends in .json, else text)
        #[arg(long)]
        save: Option<PathBuf>,
    },
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> anyhow::Result<()> {
    match cli.command {
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            generate(shell, &mut cmd, "thunk", &mut std::io::stdout());
            Ok(())
        }
        Commands::Init { shell } => shell::init(shell),
        Commands::Mkcd { dir } => shell::mkcd(&dir),
        Commands::Start { repo, no_install } => start::run(&repo, no_install),
        Commands::Setup { stack, dir, force } => setup::run(stack, &dir, force),
        Commands::Open { path } => open::run(&path),
        Commands::Clean { dry_run, yes } => clean::run(dry_run, yes),
        Commands::Deploy {
            provider,
            prod,
            args,
        } => deploy::run(provider, prod, &args),
        Commands::Config { action } => config::run(action),
        Commands::TestPerf {
            url,
            duration,
            connections,
            timeout,
            live,
            json,
            output,
        } => test_perf::run(test_perf::Options {
            url,
            duration,
            connections,
            timeout,
            live,
            json,
            output,
        }),
        Commands::PagePerf {
            url,
            chrome,
            json,
            save,
        } => page_perf::run(&url, chrome, json, save),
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
