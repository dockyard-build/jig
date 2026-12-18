use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};

use crate::config::{self, Config};
use crate::output::{Ctx, emit};
use crate::util::run_cmd_err;

pub fn run(ctx: &Ctx, path: &Path) -> Result<()> {
    if !path.exists() {
        bail!("{} does not exist", path.display());
    }
    // Global config only: a project jig.toml must not pick the program we run.
    let editor = config::editor(&Config::load_cwd()?, "code");
    // ponytail: whitespace split, so an editor path containing spaces needs a wrapper script.
    let mut words = editor.split_whitespace();
    let Some(bin) = words.next() else {
        bail!("editor is empty")
    };
    run_cmd_err(Command::new(bin).args(words).arg(path))?;
    emit(
        ctx,
        &serde_json::json!({ "opened": path.canonicalize()? }),
        String::new,
    )
}
