mod commands;

use clap::{CommandFactory, Parser, Subcommand};
use std::process::Command;
use clap_complete::{generate, Shell};
use std::io;

#[derive(Parser)]
#[command(name = "thunk")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(about = "Run your dev life from the terminal", long_about = None)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Generate shell completions
    Completions {
        #[arg(value_enum)]
        shell: Shell,
    },

    /// Make a directory and suggest cd
    Mkcd {
        dir: String,
    },

    /// Clone repo and install dependencies
    Start {
        repo: String,
    },

    /// Set up a new project from a stack template
    Setup {
        #[arg(help = "Stack type (e.g. nextjs, rust-api, cli)")]
        stack: String,
        #[arg(help = "Directory to create")]
        dir: String,
    },

    /// Open the current folder in VS Code
    Open {},

    /// Clean project (node_modules, .DS_Store, etc)
    Clean {},

    /// Deploy project (e.g. via Vercel CLI)
    Deploy {},

    /// Configure global/default settings
    Config {
        #[arg(help = "Key")]
        key: String,
        #[arg(help = "Value")]
        value: String,
    },
    TestPerf {
        #[arg(help = "URL to test")]
        url: String,

        #[arg(short, long, default_value = "10s", help = "Duration (e.g. 5s, 30s)")]
        time: String,

        #[arg(short, long, default_value_t = 4, help = "Number of threads")]
        threads: u32,

        #[arg(short, long, default_value_t = 100, help = "Number of connections")]
        connections: u32,

        #[arg(long, help = "Output file path (optional)")]
        output: Option<String>,

        #[arg(long, help = "Show a live graph in a new terminal")]
        graph: bool,

        #[arg(long, default_value = "2s")]
        interval: String,

        #[arg(long, default_value_t = 10)]
        samples: usize,
    },
    GraphPerf {
        #[arg(help = "URL to test")]
        url: String,

        #[arg(long, default_value = "2s")]
        interval: String,

        #[arg(long, default_value_t = 10)]
        samples: usize,
    },
    PagePerf {
        #[arg(help = "URL to analyze")]
        url: String,
        
    },
}

fn main() {
    let cli = Cli::parse();

    match &cli.command {
        Commands::Completions { shell } => {
            let mut cmd = Cli::command();
            let bin_name = cmd.get_name().to_string();
            generate(*shell, &mut cmd, bin_name, &mut io::stdout());
        }

        Commands::Mkcd { dir } => commands::mkcd::run(dir),
        Commands::Start { repo } => commands::start::run(repo),
        Commands::Setup { stack, dir } => commands::setup::run(stack, dir),
        Commands::Open {} => commands::open::run(),
        Commands::Clean {} => commands::clean::run(),
        Commands::Deploy {} => commands::deploy::run(),
        Commands::Config { key, value } => commands::config::run(key, value),
        Commands::TestPerf {
            url,
            time,
            threads,
            connections,
            output,
            graph,
            interval,
            samples,
        } => commands::test_perf::run(url, time, *threads, *connections, output, *graph, interval, *samples),
        Commands::GraphPerf { url, interval, samples} => commands::graph_perf::run(url, interval, *samples),
        Commands::PagePerf { url } => {
            commands::page_perf::run(url);
        }
    }
}