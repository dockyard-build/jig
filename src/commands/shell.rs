//! Shell integration: a child process can't change its parent shell's directory, so
//! `jig init <shell>` prints a wrapper function. The wrapper points `$JIG_CD_FILE` at a
//! temp file; commands that want to cd write the target path there and the wrapper cds.

use std::path::Path;

use anyhow::{Context, Result};
use clap::ValueEnum;

use crate::brand;
use crate::output::{Ctx, emit};
use crate::ui::Paint;

fn cd_env() -> String {
    format!("{}CD_FILE", brand::ENV_PREFIX)
}

#[derive(Clone, Copy, ValueEnum)]
pub enum InitShell {
    Zsh,
    Bash,
    Fish,
}

const POSIX: &str = r#"@BIN@() {
  local __@BIN@_tmp __@BIN@_rc
  __@BIN@_tmp="$(mktemp "${TMPDIR:-/tmp}/@BIN@.XXXXXX")" || return
  @CD@="$__@BIN@_tmp" command @BIN@ "$@"
  __@BIN@_rc=$?
  if [ -s "$__@BIN@_tmp" ]; then
    cd -- "$(cat -- "$__@BIN@_tmp")" || __@BIN@_rc=$?
  fi
  rm -f -- "$__@BIN@_tmp"
  return $__@BIN@_rc
}
# `@SHORT@` runs `@BIN@` through this wrapper (so it can cd too) when the name is free or is
# @BIN@'s own `@SHORT@` link. Anything else called `@SHORT@` (autojump, an alias) is left alone.
__@BIN@_short_ours() {
  if [ -n "${ZSH_VERSION-}" ]; then
    case "$(whence -w @SHORT@ 2>/dev/null)" in
      *": none" | "") return 0 ;;
      *": command") [ "$(whence -p @SHORT@)" -ef "$(whence -p @BIN@)" ] ;;
      *) return 1 ;;
    esac
  else
    case "$(type -t @SHORT@ 2>/dev/null)" in
      "") return 0 ;;
      file) [ "$(type -P @SHORT@)" -ef "$(type -P @BIN@)" ] ;;
      *) return 1 ;;
    esac
  fi
}
if __@BIN@_short_ours; then
  @SHORT@() { @BIN@ "$@"; }
  if [ -n "${ZSH_VERSION-}" ]; then
    (( $+functions[compdef] )) && compdef @SHORT@=@BIN@
  elif complete -p @BIN@ >/dev/null 2>&1; then
    eval "$(complete -p @BIN@ | sed 's/ @BIN@$/ @SHORT@/')"
  fi
fi
unset -f __@BIN@_short_ours
"#;

const FISH: &str = r#"function @BIN@
    set -l dir /tmp
    set -q TMPDIR; and set dir $TMPDIR
    set -l tmp (mktemp "$dir/@BIN@.XXXXXX"); or return
    @CD@=$tmp command @BIN@ $argv
    set -l rc $status
    if test -s $tmp
        cd (cat $tmp); or set rc $status
    end
    rm -f $tmp
    return $rc
end
# `@SHORT@` runs `@BIN@` through this wrapper when the name is free or is @BIN@'s own link.
if not type -q @SHORT@; or begin
        test (type -t @SHORT@) = file
        and test (path resolve (command -v @SHORT@)) = (path resolve (command -v @BIN@))
    end
    function @SHORT@ --wraps @BIN@
        @BIN@ $argv
    end
end
"#;

pub fn init(_ctx: &Ctx, shell: InitShell) -> Result<()> {
    print!(
        "{}",
        match shell {
            InitShell::Zsh | InitShell::Bash => POSIX,
            InitShell::Fish => FISH,
        }
        .replace("@BIN@", brand::BIN)
        .replace("@SHORT@", brand::SHORT)
        .replace("@CD@", &cd_env())
    );
    Ok(())
}

/// Ask the wrapper to cd into `dir`, or tell the user how to get there.
pub fn cd_into(dir: &Path) -> Result<()> {
    let abs = dir
        .canonicalize()
        .with_context(|| format!("resolving {}", dir.display()))?;
    match std::env::var_os(cd_env()) {
        Some(file) => std::fs::write(&file, abs.as_os_str().as_encoded_bytes())
            .with_context(|| format!("writing ${}", cd_env()))?,
        None => {
            let p = Paint::err();
            eprintln!(
                "{}",
                p.next(&format!("cd {}", shell_quote(&dir.display().to_string())))
            );
            eprintln!(
                "{}",
                p.dim(&format!(
                    "or add `eval \"$({} init zsh)\"` to your shell rc to cd automatically",
                    brand::BIN
                ))
            );
        }
    }
    Ok(())
}

pub fn mkcd(ctx: &Ctx, dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let abs = dir.canonicalize()?;
    emit(ctx, &serde_json::json!({ "dir": abs }), String::new)?;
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
