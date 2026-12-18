use std::process::ExitCode;

use clap::{CommandFactory, FromArgMatches};
use jig::cli::{self, Cli, Commands};
use jig::output::report_error;

/// clap's own exit, except that under --json a usage error is the usual error document.
fn usage_error(e: clap::Error) -> ! {
    use clap::error::ErrorKind;
    let json = std::env::args()
        .take_while(|a| a != "--")
        .any(|a| a == "--json");
    if !json || matches!(e.kind(), ErrorKind::DisplayHelp | ErrorKind::DisplayVersion) {
        e.exit();
    }
    let message = if e.kind() == ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand {
        "a subcommand or argument is missing".to_string()
    } else {
        let text = e.render().to_string();
        let first = text.lines().next().unwrap_or_default();
        first.trim_start_matches("error: ").to_string()
    };
    let err = jig::output::JigError::new("usage", message)
        .with_hint(format!("{} --help", jig::brand::BIN));
    println!("{:#}", jig::output::error_doc(&err.into()));
    std::process::exit(2);
}

fn main() -> ExitCode {
    let mut cmd = Cli::command();
    // Discovering plugins runs them, so only pay for it when help is asked for.
    if std::env::args().any(|a| matches!(a.as_str(), "-h" | "--help" | "help"))
        && let Some(section) = jig::plugins::help_section()
    {
        cmd = cmd.after_help(section);
    }
    let matches = cmd.try_get_matches().unwrap_or_else(|e| usage_error(e));
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| usage_error(e));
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
    // No notice from the stdio server, `upgrade` itself, or the refresh child.
    let notify = !matches!(
        cli.command,
        Some(Commands::Mcp | Commands::Upgrade(_) | Commands::UpdateRefresh | Commands::Hook(_))
    ) && jig::update::applies(&ctx);
    let code = match cli::run(cli) {
        Ok(code) => code,
        Err(e) => report_error(&ctx, &e),
    };
    if notify {
        jig::update::finish();
    }
    code
}
