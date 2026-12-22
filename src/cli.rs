use std::ffi::OsString;
use std::path::PathBuf;
use std::process::ExitCode;

use crate::output::Ctx;
use crate::plugins;
use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::{Shell, generate};

use crate::commands::{
    agent, branch, clean, clone, config, deploy, doctor, env, gh, guard, home, hook, install, mcp,
    open, perf, plugin, ports, profile, provider, reclaim, save, shell, start, status, sync, sys,
    tasks, trust, upgrade, wt,
};

/// `--help` in the same look as the home screen: accent headings, plain commands, dim placeholders.
fn help_styles() -> clap::builder::Styles {
    use clap::builder::styling::{Ansi256Color, Color, Style};
    let accent = Style::new().fg_color(Some(Color::Ansi256(Ansi256Color(43))));
    clap::builder::Styles::styled()
        .header(accent)
        .usage(accent)
        .literal(Style::new().bold())
        .placeholder(Style::new().dimmed())
        .valid(accent)
        .invalid(
            Style::new().fg_color(Some(Color::Ansi(clap::builder::styling::AnsiColor::Yellow))),
        )
        .error(
            Style::new()
                .fg_color(Some(Color::Ansi(clap::builder::styling::AnsiColor::Red)))
                .bold(),
        )
}

#[derive(Parser)]
#[command(name = crate::brand::BIN, version, about = "Run your dev life from the terminal", styles = help_styles())]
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

    /// With no command: show where you are (project, branch, agents, ports) and this help
    #[command(subcommand)]
    pub command: Option<Commands>,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Print shell completions for jig
    Completions {
        /// Shell to generate completions for
        #[arg(value_enum)]
        shell: Shell,
    },

    /// Print a shell function that lets `mkcd`, `clone` and `start` cd into the new directory.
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
    Clone {
        /// Repository URL (https://... or git@host:owner/repo.git)
        repo: String,
        /// Directory to clone into (default: the repo's name)
        dir: Option<PathBuf>,
        /// Skip installing dependencies
        #[arg(long)]
        no_install: bool,
    },

    /// Create a project from a template, profile or stack and cd into it
    #[command(visible_alias = "start")]
    Create(start::Opts),

    /// Deprecated: use `create`
    #[command(hide = true)]
    Setup(start::Opts),

    /// Open a path in your editor (config `editor`, $VISUAL, $EDITOR, else `code`)
    Open {
        /// Path to open
        #[arg(default_value = ".")]
        path: PathBuf,
    },

    /// Remove untracked build artifacts and caches from the project root (git repos only)
    Clean {
        /// Only list what would be removed
        #[arg(long)]
        dry_run: bool,
    },

    /// Deploy the current project with a provider (vercel, netlify, fly or your own)
    Deploy(deploy::Opts),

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

    /// Add, list, update and remove shared profiles for `jig create`
    Profile {
        #[command(subcommand)]
        action: profile::Action,
    },

    /// List, scaffold and call providers (pluggable backends for deploy, agents and more)
    Provider {
        #[command(subcommand)]
        action: provider::Action,
    },

    /// Review and approve the commands this project's jig.toml defines
    Trust(trust::Opts),

    /// Load test a URL or analyze a page in headless Chrome
    Perf {
        #[command(subcommand)]
        action: perf::Action,
    },

    /// Deprecated: use `perf load`
    #[command(hide = true)]
    TestPerf(perf::load::Options),

    /// Deprecated: use `perf page`
    #[command(hide = true)]
    PagePerf(perf::page::Options),

    /// Check that the tools this project needs are installed at the right versions
    Doctor(doctor::Opts),

    /// Install a tool (node, rust, go, python, pnpm, yarn, git, gh, tmux) with mise, brew, rustup or corepack
    Install(install::Opts),

    /// Show disk, memory, CPU, top processes and stale dev clutter; `sys clean` frees it
    Sys(sys::Opts),

    /// Report agent worktrees and build output that could be removed; --apply removes the safe ones
    Reclaim(reclaim::Opts),

    /// Watch disk, memory and dev processes and keep them within budgets (resident, as a service)
    Guard {
        #[command(subcommand)]
        action: guard::Action,
    },

    /// Run the project's dev command with this worktree's ports (`run`, else `dev`/`start`, cargo, go, make)
    Run(tasks::Opts),

    /// Run every check (typecheck, lint, tests), continue past failures, and summarise
    Check(tasks::CheckOpts),

    /// Build the project
    Build(tasks::Opts),

    /// Run the project's tests
    Test(tasks::Opts),

    /// Compare .env with .env.example, and pull secrets into it from a provider
    Env(env::Opts),

    /// Show the branch, how far it is from upstream, and changes grouped by area
    Status,

    /// Commit tracked changes (`--all` adds untracked files too)
    Save(save::Opts),

    /// Rebase the current branch onto the latest base branch
    Sync(sync::Opts),

    /// Fast-forward the current branch from its upstream
    Pull,

    /// Create and clean up branches
    Branch {
        #[command(subcommand)]
        action: branch::Action,
    },

    /// Create, list and remove git worktrees
    Wt {
        #[command(subcommand)]
        action: wt::Action,
    },

    /// Internal: what agent hooks call, with the agent's JSON on stdin
    #[command(hide = true)]
    Hook(hook::Opts),

    /// Run coding agents in parallel, each in its own worktree with its own ports
    Agent {
        #[command(subcommand)]
        action: agent::Action,
    },

    /// Show what is listening, free a port, or show a worktree's port block
    Ports(ports::Opts),

    /// Push the branch and open a pull request (needs `gh`)
    Pr(gh::PrOpts),

    /// List open pull requests with their check status (needs `gh`)
    Prs,

    /// Show CI checks for the branch, a PR number or a branch name; exits 1 on failure (needs `gh`)
    Ci {
        /// PR number or branch (default: the current branch)
        target: Option<String>,
    },

    /// Upgrade jig with whatever installed it (brew or cargo)
    Upgrade(upgrade::Opts),

    /// Internal: refresh the cached latest release tag
    #[command(name = crate::update::REFRESH_CMD, hide = true)]
    UpdateRefresh,

    /// Serve jig's commands to MCP clients over stdio
    ///
    /// Tools: status, wt_ls, agent_ls, ports, doctor, sys (read-only). With
    /// `mcp.allow_writes = true` in the global config, also save, wt_new and agent_new; they
    /// never trust a repo or confirm on your behalf.
    ///
    /// Register it with an MCP client as a stdio server:
    ///
    ///   {"command": "jig", "args": ["mcp"]}
    #[command(verbatim_doc_comment)]
    Mcp,

    /// A plugin: `jig <name> [args]` runs the `jig-<name>` executable
    #[command(external_subcommand)]
    External(Vec<OsString>),
}

impl Cli {
    /// Global flags as a context; the legacy per-command `--json` is an alias for the global one.
    pub fn ctx(&self) -> Ctx {
        let local_json = match &self.command {
            Some(Commands::Perf { action }) => action.local_json(),
            Some(Commands::TestPerf(o)) => o.json,
            Some(Commands::PagePerf(o)) => o.json,
            _ => false,
        };
        Ctx::from_globals(self.json || local_json, self.yes, self.verbose)
    }
}

pub fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let ctx = cli.ctx();
    let Some(command) = cli.command else {
        return home::run(&ctx).map(|()| ExitCode::SUCCESS);
    };
    match command {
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
        Commands::Wt { action } => wt::run(&ctx, action),
        Commands::Hook(o) => hook::run(&ctx, o),
        Commands::Doctor(o) => doctor::run(&ctx, o),
        Commands::Ci { target } => gh::ci(&ctx, target),
        Commands::Env(o) => env::run(&ctx, o),
        Commands::Run(o) => tasks::run_dev(&ctx, o),
        Commands::Check(o) => tasks::run_check(&ctx, o),
        Commands::Build(o) => tasks::run_build_test(&ctx, tasks::Task::Build, o),
        Commands::Test(o) => tasks::run_build_test(&ctx, tasks::Task::Test, o),
        command => run_builtin(&ctx, command).map(|()| ExitCode::SUCCESS),
    }
}

fn run_builtin(ctx: &Ctx, command: Commands) -> anyhow::Result<()> {
    match command {
        Commands::External(_)
        | Commands::Provider { .. }
        | Commands::Doctor(_)
        | Commands::Env(_)
        | Commands::Run(_)
        | Commands::Check(_)
        | Commands::Build(_)
        | Commands::Test(_)
        | Commands::Ci { .. }
        | Commands::Hook(_) => {
            unreachable!("handled in run")
        }
        Commands::Plugin { action } => plugin::run(ctx, action),
        Commands::Profile { action } => profile::run(ctx, action),
        Commands::Install(o) => install::run(ctx, o),
        Commands::Sys(o) => sys::run(ctx, o),
        Commands::Reclaim(o) => reclaim::run(ctx, o),
        Commands::Guard { action } => guard::run(ctx, action),
        Commands::Status => status::run(ctx),
        Commands::Save(o) => save::run(ctx, o),
        Commands::Sync(o) => sync::sync(ctx, o),
        Commands::Pull => sync::pull(ctx),
        Commands::Branch { action } => branch::run(ctx, action),
        Commands::Wt { .. } => unreachable!("dispatched in run"),
        Commands::Agent { action } => agent::run(ctx, action),
        Commands::Ports(o) => ports::run(ctx, o),
        Commands::Pr(o) => gh::pr(ctx, o),
        Commands::Prs => gh::prs(ctx),
        Commands::Mcp => mcp::run(ctx),
        Commands::Upgrade(o) => upgrade::run(ctx, o),
        Commands::UpdateRefresh => {
            crate::update::refresh();
            Ok(())
        }
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            generate(shell, &mut cmd, crate::brand::BIN, &mut std::io::stdout());
            Ok(())
        }
        Commands::Init { shell } => shell::init(ctx, shell),
        Commands::Mkcd { dir } => shell::mkcd(ctx, &dir),
        Commands::Clone {
            repo,
            dir,
            no_install,
        } => clone::run(ctx, &repo, dir, no_install),
        Commands::Create(opts) => start::run(ctx, opts),
        Commands::Setup(opts) => {
            deprecated("setup", "create");
            start::run(ctx, opts)
        }
        Commands::Open { path } => open::run(ctx, &path),
        Commands::Clean { dry_run } => clean::run(ctx, dry_run),
        Commands::Deploy(opts) => deploy::run(ctx, opts),
        Commands::Config { action } => config::run(ctx, action),
        Commands::Trust(opts) => trust::run(ctx, opts),
        Commands::Perf { action } => perf::run(ctx, action),
        Commands::TestPerf(o) => {
            deprecated("test-perf", "perf load");
            perf::load::run(ctx, o)
        }
        Commands::PagePerf(o) => {
            deprecated("page-perf", "perf page");
            perf::page::run(ctx, o)
        }
    }
}

/// One-line notice on stderr for the old command names.
fn deprecated(old: &str, new: &str) {
    eprintln!(
        "{b}: `{old}` is deprecated, use `{b} {new}`",
        b = crate::brand::BIN
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn cli_is_valid() {
        use clap::CommandFactory;
        super::Cli::command().debug_assert();
    }
}
