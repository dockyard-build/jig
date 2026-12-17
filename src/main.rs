use std::process::ExitCode;

use clap::Parser;
use thunk::cli::{self, Cli};
use thunk::output::report_error;

fn main() -> ExitCode {
    let cli = Cli::parse();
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
    match cli::run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => report_error(&ctx, &e),
    }
}
