//! A small dotenv parser and writer: `KEY=VALUE`, an optional `export ` prefix, `#` comments,
//! single quotes (literal) and double quotes (`\n`, `\"`, `\\` escapes). No interpolation.
//!
//! Nothing here ever formats a value into a message: errors carry line numbers only.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result};

use crate::output::JigError;

pub fn valid_key(k: &str) -> bool {
    let mut c = k.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

#[derive(PartialEq, Eq)]
pub enum Line {
    Blank,
    Pair(String, String),
    Invalid,
}

/// Debug never shows the value.
impl std::fmt::Debug for Line {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Line::Blank => f.write_str("Blank"),
            Line::Pair(k, _) => write!(f, "Pair({k:?}, <redacted>)"),
            Line::Invalid => f.write_str("Invalid"),
        }
    }
}

pub fn parse_line(line: &str) -> Line {
    let t = line.trim();
    if t.is_empty() || t.starts_with('#') {
        return Line::Blank;
    }
    let t = match t.strip_prefix("export") {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim_start(),
        _ => t,
    };
    let Some((key, rest)) = t.split_once('=') else {
        return Line::Invalid;
    };
    let key = key.trim();
    if !valid_key(key) {
        return Line::Invalid;
    }
    match parse_value(rest.trim_start()) {
        Some(v) => Line::Pair(key.to_string(), v),
        None => Line::Invalid,
    }
}

fn parse_value(s: &str) -> Option<String> {
    let after = |rest: &str| {
        let r = rest.trim_start();
        r.is_empty() || r.starts_with('#')
    };
    if let Some(body) = s.strip_prefix('"') {
        let (mut out, mut chars) = (String::new(), body.char_indices());
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => return after(&body[i + 1..]).then_some(out),
                '\\' => match chars.next()?.1 {
                    'n' => out.push('\n'),
                    '"' => out.push('"'),
                    '\\' => out.push('\\'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                },
                c => out.push(c),
            }
        }
        None
    } else if let Some(body) = s.strip_prefix('\'') {
        let end = body.find('\'')?;
        after(&body[end + 1..]).then(|| body[..end].to_string())
    } else {
        // Unquoted: ends at whitespace followed by `#`.
        let end = s
            .char_indices()
            .find(|&(i, c)| c == '#' && s[..i].ends_with(char::is_whitespace))
            .map_or(s.len(), |(i, _)| i);
        Some(s[..end].trim_end().to_string())
    }
}

/// Parse `text`; later keys win. Returns the 1-based numbers of lines that aren't valid.
pub fn parse(text: &str) -> (BTreeMap<String, String>, Vec<usize>) {
    let (mut map, mut bad) = (BTreeMap::new(), vec![]);
    for (i, l) in text.lines().enumerate() {
        match parse_line(l) {
            Line::Pair(k, v) => {
                map.insert(k, v);
            }
            Line::Invalid => bad.push(i + 1),
            Line::Blank => {}
        }
    }
    (map, bad)
}

/// The text of `path` (None if it doesn't exist).
pub fn read_text(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// [`parse`] `text` read from `path`, warning about invalid lines by number.
pub fn parse_warn(path: &Path, text: &str) -> BTreeMap<String, String> {
    let (map, bad) = parse(text);
    for n in bad {
        eprintln!(
            "warning: {} line {n} is not KEY=VALUE, skipped",
            path.display()
        );
    }
    map
}

/// Read and parse `path` (None if it doesn't exist).
pub fn read(path: &Path) -> Result<Option<BTreeMap<String, String>>> {
    Ok(read_text(path)?.map(|t| parse_warn(path, &t)))
}

/// Single quotes (literal) unless the value has a `'` or newline, then double quotes.
fn quote(v: &str) -> String {
    if v.contains(['\'', '\n']) {
        format!(
            "\"{}\"",
            v.replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
        )
    } else {
        format!("'{v}'")
    }
}

/// `text` with each of `set` applied: an existing line for the key is replaced in place, new keys
/// are appended. Everything else (comments, order, other keys) is kept as it was.
pub fn apply(text: &str, set: &BTreeMap<String, String>) -> String {
    let mut done = std::collections::BTreeSet::new();
    let mut out = String::new();
    for l in text.lines() {
        match parse_line(l) {
            Line::Pair(k, _) if set.contains_key(&k) => {
                out.push_str(&format!("{k}={}\n", quote(&set[&k])));
                done.insert(k);
            }
            _ => {
                out.push_str(l);
                out.push('\n');
            }
        }
    }
    for (k, v) in set.iter().filter(|(k, _)| !done.contains(*k)) {
        out.push_str(&format!("{k}={}\n", quote(v)));
    }
    out
}

/// Write `content` to `path` atomically: a mode 0600 temp file in the same directory, then rename.
/// Refuses to write through a symlink.
pub fn refuse_symlink(path: &Path) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(JigError::new(
            "symlink",
            format!(
                "{} is a symlink; refusing to write through it",
                path.display()
            ),
        )
        .with_hint("replace it with a regular file, or remove it")
        .into());
    }
    Ok(())
}

pub fn write_private(path: &Path, content: &str) -> Result<()> {
    refuse_symlink(path)?;
    let name = path
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    // A dot-prefixed `.env*` name keeps the temp file covered by the usual .gitignore rules.
    // create_new never follows a symlink; on a clash retry, and only remove what we created.
    let (mut f, tmp) = (0..8)
        .find_map(|i| {
            let tmp = path.with_file_name(format!(
                ".{}.{}-tmp-{}-{}",
                name.trim_start_matches('.'),
                crate::brand::DIR,
                std::process::id(),
                nanos + i
            ));
            match opts.open(&tmp) {
                Ok(f) => Some(Ok((f, tmp))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(e).with_context(|| format!("creating {}", tmp.display()))),
            }
        })
        .unwrap_or_else(|| {
            Err(anyhow::anyhow!(
                "could not create a temporary file next to {}",
                path.display()
            ))
        })?;
    let result = (|| -> Result<()> {
        f.write_all(content.as_bytes())?;
        f.sync_all()?;
        std::fs::rename(&tmp, path).with_context(|| format!("writing {}", path.display()))
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(l: &str) -> Line {
        parse_line(l)
    }
    fn pair(k: &str, v: &str) -> Line {
        Line::Pair(k.into(), v.into())
    }

    #[test]
    fn parses_forms() {
        assert_eq!(p("A=1"), pair("A", "1"));
        assert_eq!(p("export A = 1 # note"), pair("A", "1"));
        assert_eq!(p("A=a#b"), pair("A", "a#b"));
        assert_eq!(p(r#"A="x\ny\"z\\""#), pair("A", "x\ny\"z\\"));
        assert_eq!(p("A='a $B \\n'"), pair("A", "a $B \\n"));
        assert_eq!(p(r#"A="q" # c"#), pair("A", "q"));
        assert_eq!(p("A="), pair("A", ""));
        assert_eq!(p("# c"), Line::Blank);
        assert_eq!(p("1A=x"), Line::Invalid);
        assert_eq!(p("A-B=x"), Line::Invalid);
        assert_eq!(p("nothing"), Line::Invalid);
        assert_eq!(p("A=\"open"), Line::Invalid);
        assert_eq!(p("A='x' junk"), Line::Invalid);
    }

    #[test]
    fn apply_replaces_and_appends() {
        let set = BTreeMap::from([("A".into(), "n'1".into()), ("C".into(), "3".into())]);
        let out = apply("# hi\nA=1\nB=2\n", &set);
        assert_eq!(out, "# hi\nA=\"n'1\"\nB=2\nC='3'\n");
        assert_eq!(parse(&out).0["A"], "n'1");
    }
}
