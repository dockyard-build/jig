use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches};
use jig::cli::{self, Cli, Commands};
use jig::output::report_error;

fn main() -> ExitCode {
    let mut cmd = Cli::command();
    // Discovering plugins runs them, so only pay for it when help is asked for.
    if std::env::args().any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
        && let Some(section) = jig::plugins::help_section()
    {
        cmd = cmd.after_help(section);
    }
    let cli = Cli::from_arg_matches(&cmd.get_matches()).unwrap_or_else(|e| e.exit());
    let ctx = cli.ctx();
    let level = match ctx.verbose {
        0 => "warn",
        1 => "info",
        _ => "debug",
    };
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| level.into()),
        )
        .with_writer(std::io::stderr)
        .with_ansi(ctx.color)
        .init();
    // The stdio server owns stdout and stderr protocol traffic; never add a notice there.
    let pending = if matches!(cli.command, Some(Commands::Mcp)) {
        None
    } else {
        jig::update::start(&ctx)
    };
    let code = match cli::run(cli) {
        Ok(code) => code,
        Err(e) => report_error(&ctx, &e),
    };
    jig::update::finish(pending);
    code
}
