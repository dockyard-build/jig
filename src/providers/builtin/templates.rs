//! Template providers behind `jig start`. Both implement op `fetch` with params
//! `{ source, dest, name }` and answer `{ dir, install }` (`install: false` = skip the
//! post-create dependency install).
//!
//! - `git`: `gh:owner/repo[/subdir][#ref]`, a `https://`, `ssh://`, `file://` or `git@` URL
//!   (optional `#ref` and `//subdir`), or a local directory (absolute, `./`, `../`, `~`).
//! - `builtin`: `builtin:<stack>` for the stacks in [`STACKS`].
//!
//! A template root may hold `jig-template.toml`:
//! `render = ["README.md", "docs/*.md"]` replaces the literal `{{name}}` (the destination
//! directory's name) in those files only; `[post] install = false` skips the install step.
//! Render paths are relative to the template root; only the last segment may hold one `*`
//! (e.g. `*.md`, `README*`). No other variables, no code execution. The file is not copied.

use std::io::IsTerminal;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

use super::super::{Kind, Provider, Request, unsupported};
use crate::brand;
use crate::output::JigError;
use crate::util::run_cmd_err;

/// Built-in stacks, as bare template names.
pub const STACKS: [&str; 3] = ["nextjs", "rust", "rust-lib"];
const MANIFEST: &str = brand::TEMPLATE_FILE;

pub fn all() -> Vec<Box<dyn Provider>> {
    vec![Box::new(Git), Box::new(Builtin)]
}

fn usage(msg: impl Into<String>) -> anyhow::Error {
    JigError::new("usage", msg).into()
}

#[derive(Debug, PartialEq)]
pub enum Source {
    Remote {
        url: String,
        git_ref: Option<String>,
        subdir: Option<PathBuf>,
    },
    Local(PathBuf),
}

fn word(s: &str) -> bool {
    !s.is_empty()
        && s != "."
        && s != ".."
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Split a trailing `#ref` off and validate it: it ends up after `--branch`, so no leading `-`.
fn split_ref(s: &str) -> Result<(&str, Option<String>)> {
    let Some((rest, r)) = s.rsplit_once('#') else {
        return Ok((s, None));
    };
    let ok = !r.is_empty()
        && !r.starts_with('-')
        && !r.contains("..")
        && r.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-'));
    if !ok {
        return Err(usage(format!(
            "invalid ref `{r}` (letters, digits and `._/-`, not starting with `-`)"
        )));
    }
    Ok((rest, Some(r.to_string())))
}

fn check_subdir(s: &str) -> Result<PathBuf> {
    let p = PathBuf::from(s.trim_matches('/'));
    let ok = !p.as_os_str().is_empty() && p.components().all(|c| matches!(c, Component::Normal(_)));
    if !ok {
        return Err(usage(format!(
            "invalid subdirectory `{s}` (a relative path without `..`)"
        )));
    }
    Ok(p)
}

pub fn parse(raw: &str) -> Result<Source> {
    if let Some(rest) = raw.strip_prefix("gh:") {
        let (path, git_ref) = split_ref(rest)?;
        let mut segs = path.splitn(3, '/');
        let owner = segs.next().unwrap_or("");
        let repo = segs.next().unwrap_or("");
        let repo = repo.strip_suffix(".git").unwrap_or(repo);
        if !word(owner) || !word(repo) {
            return Err(usage(format!(
                "`{raw}`: expected gh:owner/repo[/subdir][#ref] (letters, digits and `._-`)"
            )));
        }
        let subdir = segs.next().map(check_subdir).transpose()?;
        return Ok(Source::Remote {
            url: format!("https://github.com/{owner}/{repo}.git"),
            git_ref,
            subdir,
        });
    }
    if ["https://", "ssh://", "file://", "git@"]
        .iter()
        .any(|p| raw.starts_with(p))
    {
        let (rest, git_ref) = split_ref(raw)?;
        let from = rest.find("://").map_or(0, |i| i + 3);
        let (url, subdir) = match rest[from..].find("//") {
            Some(i) => (
                &rest[..from + i],
                Some(check_subdir(&rest[from + i + 2..])?),
            ),
            None => (rest, None),
        };
        return Ok(Source::Remote {
            url: url.to_string(),
            git_ref,
            subdir,
        });
    }
    let path = match raw.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => dirs::home_dir()
            .ok_or_else(|| usage("can't find your home directory for `~`"))?
            .join(rest.trim_start_matches('/')),
        _ => PathBuf::from(raw),
    };
    Ok(Source::Local(path))
}

fn param<'a>(req: &'a Request, key: &str) -> Result<&'a str> {
    req.params
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("params.{key} must be a string"))
}

struct TmpDir(PathBuf);

impl TmpDir {
    fn new() -> Result<TmpDir> {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        for i in 0..100 {
            let p = std::env::temp_dir().join(format!(
                "{}-template-{}-{nanos}-{i}",
                brand::BIN,
                std::process::id()
            ));
            match std::fs::create_dir(&p) {
                Ok(()) => return Ok(TmpDir(p)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e).context("creating a temp directory"),
            }
        }
        bail!("can't create a temp directory")
    }
}

impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

struct Git;

impl Provider for Git {
    fn kind(&self) -> Kind {
        Kind::Template
    }

    fn name(&self) -> &str {
        "git"
    }

    fn ops(&self) -> Vec<String> {
        vec!["fetch".into()]
    }

    fn call(&self, req: &Request) -> Result<Value> {
        if req.op != "fetch" {
            return Err(unsupported(Kind::Template, "git", &req.op));
        }
        let (source, name) = (param(req, "source")?, param(req, "name")?);
        let dest = PathBuf::from(param(req, "dest")?);
        let _tmp; // keeps a clone alive until the copy is done
        let root = match parse(source)? {
            Source::Local(p) => p,
            Source::Remote {
                url,
                git_ref,
                subdir,
            } => {
                let tmp = TmpDir::new()?;
                let repo = tmp.0.join("repo");
                let mut cmd = crate::util::git_cmd();
                cmd.args(["clone", "--depth", "1"]);
                if req.context.json || !std::io::stdin().is_terminal() {
                    cmd.env("GIT_TERMINAL_PROMPT", "0"); // no credential prompt without a terminal
                }
                if let Some(r) = &git_ref {
                    cmd.args(["--branch", r]);
                }
                run_cmd_err(cmd.arg("--").arg(&url).arg(&repo))?;
                let root = match subdir {
                    Some(s) => repo.join(s),
                    None => repo.clone(),
                };
                // A symlinked subdir must not lead out of the clone.
                let inside = root
                    .canonicalize()
                    .ok()
                    .zip(repo.canonicalize().ok())
                    .is_some_and(|(r, c)| r.starts_with(c));
                if !inside {
                    return Err(usage(format!("`{source}`: subdirectory not found")));
                }
                _tmp = tmp;
                root
            }
        };
        let root = root
            .canonicalize()
            .ok()
            .filter(|r| r.is_dir())
            .ok_or_else(|| {
                JigError::new(
                    "template_source",
                    format!("template `{source}` is not a directory"),
                )
            })?;
        if dest.canonicalize()?.starts_with(&root) {
            return Err(usage("the destination is inside the template"));
        }
        let manifest = manifest(&root)?;
        let mut files = vec![];
        copy(&root, &root, &dest, Path::new(""), &mut files)?;
        render(&dest, &files, &manifest.render, name)?;
        Ok(json!({ "dir": dest, "install": manifest.post.install }))
    }
}

#[derive(Deserialize, Default)]
struct Manifest {
    #[serde(default)]
    render: Vec<String>,
    #[serde(default)]
    post: Post,
}

#[derive(Deserialize)]
struct Post {
    #[serde(default = "yes")]
    install: bool,
}

impl Default for Post {
    fn default() -> Post {
        Post { install: true }
    }
}

fn yes() -> bool {
    true
}

fn bad_template(msg: String) -> anyhow::Error {
    JigError::new("bad_template", msg).into()
}

fn manifest(root: &Path) -> Result<Manifest> {
    let path = root.join(MANIFEST);
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Ok(Manifest::default());
    }
    let m: Manifest = toml::from_str(&std::fs::read_to_string(&path)?)
        .map_err(|e| bad_template(format!("{MANIFEST}: {e}")))?;
    for p in &m.render {
        let comps: Vec<_> = Path::new(p).components().collect();
        let normal = !comps.is_empty() && comps.iter().all(|c| matches!(c, Component::Normal(_)));
        let stars = p.matches('*').count();
        let last_only = stars == 0
            || (stars == 1
                && !p
                    .trim_end_matches('/')
                    .rsplit_once('/')
                    .is_some_and(|(d, _)| d.contains('*')));
        if !normal || !last_only || p.ends_with('/') {
            return Err(bad_template(format!(
                "{MANIFEST}: render path `{p}` must be relative, without `..`, with at most one `*` in the last segment"
            )));
        }
    }
    Ok(m)
}

/// Copy the template tree, skipping `.git` and the manifest. Symlinks are kept only when they are
/// relative and resolve inside the template; nothing is written through a symlink at the destination.
fn copy(root: &Path, src: &Path, dst: &Path, rel: &Path, files: &mut Vec<String>) -> Result<()> {
    let ft = src.symlink_metadata()?.file_type();
    if dst
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        eprintln!("warning: not writing through symlink {}", dst.display());
    } else if ft.is_symlink() {
        link(root, src, dst)?;
    } else if ft.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let n = e?.file_name();
            if n == ".git" || (rel.as_os_str().is_empty() && n == MANIFEST) {
                continue;
            }
            copy(root, &src.join(&n), &dst.join(&n), &rel.join(&n), files)?;
        }
    } else if ft.is_file() {
        std::fs::copy(src, dst)?;
        files.push(
            rel.components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
        );
    }
    Ok(())
}

fn link(root: &Path, src: &Path, dst: &Path) -> Result<()> {
    let target = std::fs::read_link(src)?;
    let inside = target.is_relative() && src.canonicalize().is_ok_and(|r| r.starts_with(root));
    if !inside {
        eprintln!(
            "warning: skipping symlink {} (it points outside the template)",
            src.display()
        );
        return Ok(());
    }
    #[cfg(unix)]
    {
        if dst.symlink_metadata().is_ok_and(|m| !m.is_dir()) {
            std::fs::remove_file(dst)?;
        }
        std::os::unix::fs::symlink(&target, dst)?;
    }
    #[cfg(not(unix))]
    {
        let _ = dst;
        eprintln!("warning: skipping symlink {} on this OS", src.display());
    }
    Ok(())
}

fn matches(pattern: &str, rel: &str) -> bool {
    let (pd, pl) = pattern.rsplit_once('/').unwrap_or(("", pattern));
    let (rd, rl) = rel.rsplit_once('/').unwrap_or(("", rel));
    if pd != rd {
        return false;
    }
    match pl.split_once('*') {
        Some((pre, post)) => {
            rl.len() >= pre.len() + post.len() && rl.starts_with(pre) && rl.ends_with(post)
        }
        None => pl == rl,
    }
}

/// Replace `{{name}}` in the copied files that match a render pattern.
fn render(dest: &Path, files: &[String], patterns: &[String], name: &str) -> Result<()> {
    for f in files
        .iter()
        .filter(|f| patterns.iter().any(|p| matches(p, f)))
    {
        let path = dest.join(f);
        match std::fs::read_to_string(&path) {
            Ok(s) if s.contains("{{name}}") => std::fs::write(&path, s.replace("{{name}}", name))
                .with_context(|| format!("rendering {f}"))?,
            Ok(_) => {}
            Err(e) => eprintln!("warning: not rendering {f}: {e}"),
        }
    }
    Ok(())
}

struct Builtin;

impl Provider for Builtin {
    fn kind(&self) -> Kind {
        Kind::Template
    }

    fn name(&self) -> &str {
        "builtin"
    }

    fn ops(&self) -> Vec<String> {
        vec!["fetch".into()]
    }

    fn call(&self, req: &Request) -> Result<Value> {
        if req.op != "fetch" {
            return Err(unsupported(Kind::Template, "builtin", &req.op));
        }
        let source = param(req, "source")?;
        let dest = param(req, "dest")?;
        let stack = source.strip_prefix("builtin:").unwrap_or(source);
        if !STACKS.contains(&stack) {
            return Err(usage(format!(
                "unknown builtin stack `{stack}` ({})",
                STACKS.join(", ")
            )));
        }
        let argv: &[&str] = match stack {
            "nextjs" => &["pnpm", "create", "next-app@latest", "."],
            "rust" => &["cargo", "init", "--bin"],
            _ => &["cargo", "init", "--lib"], // rust-lib
        };
        run_cmd_err(Command::new(argv[0]).args(&argv[1..]).current_dir(dest))?;
        // The scaffolders install (or need nothing) themselves.
        Ok(json!({ "dir": dest, "install": false }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn remote(s: &str) -> (String, Option<String>, Option<PathBuf>) {
        match parse(s).unwrap() {
            Source::Remote {
                url,
                git_ref,
                subdir,
            } => (url, git_ref, subdir),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn gh_and_url_sources() {
        assert_eq!(
            remote("gh:me/tpl"),
            ("https://github.com/me/tpl.git".into(), None, None)
        );
        assert_eq!(
            remote("gh:me/tpl/web/app#v1.2"),
            (
                "https://github.com/me/tpl.git".into(),
                Some("v1.2".into()),
                Some("web/app".into())
            )
        );
        assert_eq!(
            remote("https://host/o/r.git//sub/dir#main"),
            (
                "https://host/o/r.git".into(),
                Some("main".into()),
                Some("sub/dir".into())
            )
        );
        assert_eq!(
            remote("git@host:o/r.git"),
            ("git@host:o/r.git".into(), None, None)
        );
        assert_eq!(
            remote("file:///tmp/r.git//x"),
            ("file:///tmp/r.git".into(), None, Some("x".into()))
        );
    }

    #[test]
    fn rejects_bad_sources() {
        for bad in [
            "gh:me",
            "gh:me/",
            "gh:../x",
            "gh:me/tpl/../x",
            "gh:me/tpl#-x",
            "gh:me/tpl#a..b",
            "gh:me/t pl",
            "https://h/r.git//../x",
            "https://h/r.git#--upload-pack=x",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn local_sources() {
        assert_eq!(parse("./t").unwrap(), Source::Local("./t".into()));
        assert!(matches!(parse("~/t").unwrap(), Source::Local(p) if p.ends_with("t")));
    }

    #[test]
    fn render_patterns() {
        assert!(matches("README.md", "README.md"));
        assert!(!matches("README.md", "docs/README.md"));
        assert!(matches("docs/*.md", "docs/a.md"));
        assert!(!matches("docs/*.md", "docs/a.txt"));
        assert!(!matches("docs/*.md", "docs/x/a.md"));
        assert!(matches("*", "a"));
    }
}
