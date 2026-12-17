//! Shell integration: a child process can't change its parent shell's directory, so
//! `thunk init <shell>` prints a wrapper function. The wrapper points $THUNK_CD_FILE at a
//! temp file; commands that want to cd write the target path there and the wrapper cds.

use std::path::Path;

use anyhow::{Context, Result};
use clap::ValueEnum;

use crate::output::Ctx;

#[derive(Clone, Copy, ValueEnum)]
pub enum InitShell {
    Zsh,
    Bash,
    Fish,
}

const POSIX: &str = r#"thunk() {
  local __thunk_tmp __thunk_rc
  __thunk_tmp="$(mktemp "${TMPDIR:-/tmp}/thunk.XXXXXX")" || return
  THUNK_CD_FILE="$__thunk_tmp" command thunk "$@"
  __thunk_rc=$?
  if [ -s "$__thunk_tmp" ]; then
    cd -- "$(cat -- "$__thunk_tmp")" || __thunk_rc=$?
  fi
  rm -f -- "$__thunk_tmp"
  return $__thunk_rc
}
"#;

const FISH: &str = r#"function thunk
    set -l dir /tmp
    set -q TMPDIR; and set dir $TMPDIR
    set -l tmp (mktemp "$dir/thunk.XXXXXX"); or return
    THUNK_CD_FILE=$tmp command thunk $argv
    set -l rc $status
    if test -s $tmp
        cd (cat $tmp); or set rc $status
    end
    rm -f $tmp
    return $rc
end
"#;

pub fn init(_ctx: &Ctx, shell: InitShell) -> Result<()> {
    print!(
        "{}",
        match shell {
            InitShell::Zsh | InitShell::Bash => POSIX,
            InitShell::Fish => FISH,
        }
    );
    Ok(())
}

/// Ask the wrapper to cd into `dir`, or tell the user how to get there.
pub fn cd_into(dir: &Path) -> Result<()> {
    let abs = dir
        .canonicalize()
        .with_context(|| format!("resolving {}", dir.display()))?;
    match std::env::var_os("THUNK_CD_FILE") {
        Some(file) => std::fs::write(&file, abs.as_os_str().as_encoded_bytes())
            .context("writing $THUNK_CD_FILE")?,
        None => eprintln!(
            "Run `cd {}` (or add `eval \"$(thunk init zsh)\"` to your shell rc to cd automatically)",
            shell_quote(&dir.display().to_string())
        ),
    }
    Ok(())
}

pub fn mkcd(_ctx: &Ctx, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    cd_into(dir)
}

/// Single-quote for POSIX shells: 'it'\''s'.
fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn quotes() {
        assert_eq!(super::shell_quote("my dir"), "'my dir'");
        assert_eq!(super::shell_quote("it's"), r"'it'\''s'");
    }
}
