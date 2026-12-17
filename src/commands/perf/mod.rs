//! `jig perf load|page`: load testing and page analysis.

use clap::Subcommand;

use crate::output::Ctx;

pub mod load;
pub mod page;

#[derive(Subcommand)]
pub enum Action {
    /// Load test a URL with a built-in HTTP load generator
    Load(load::Options),
    /// Load a page in headless Chrome and report Web Vitals and page weight
    Page(page::Options),
}

impl Action {
    /// The per-command `--json` flag the old `test-perf`/`page-perf` had.
    pub fn local_json(&self) -> bool {
        match self {
            Action::Load(o) => o.json,
            Action::Page(o) => o.json,
        }
    }
}

pub fn run(ctx: &Ctx, action: Action) -> anyhow::Result<()> {
    match action {
        Action::Load(o) => load::run(ctx, o),
        Action::Page(o) => page::run(ctx, o),
    }
}
