use std::path::Path;
use std::process::Command;

use anyhow::{Result, bail};

use super::{config, run_cmd};

pub fn run(path: &Path) -> Result<()> {
    if !path.exists() {
        bail!("{} does not exist", path.display());
    }
    let editor = match config::get("editor")? {
        Some(e) => e,
        None => ["VISUAL", "EDITOR"]
            .iter()
            .filter_map(|v| std::env::var(v).ok())
            .find(|v| !v.trim().is_empty())
            .unwrap_or_else(|| "code".into()),
    };
    // ponytail: whitespace split, so an editor path containing spaces needs a wrapper script.
    let mut words = editor.split_whitespace();
    let Some(bin) = words.next() else {
        bail!("editor is empty")
    };
    run_cmd(Command::new(bin).args(words).arg(path))
}
