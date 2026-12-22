//! Template providers behind `jig start`. Both implement op `fetch` with params
//! `{ source, dest, name }` and answer `{ dir, install }` (`install: false` = skip the
//! post-create dependency install).
//!
//! - `git`: `gh:owner/repo[/subdir][#ref]`, a `https://`, `ssh://`, `file://` or `git@` URL
//!   (optional `#ref` and `//subdir`), or a local directory (absolute, `./`, `../`, `~`).
//! - `builtin`: `builtin:<stack>` for the stacks in [`STACKS`].
//!
//! A template root may hold `jig-template.toml` (see `crate::scaffold` and docs/profiles.md):
//! questions, variables for the files listed in `render`, conditional files, npm versions and
//! steps. The `fetch` op answers every question with its default and runs no steps; `jig create`
//! drives the same helpers itself so it can ask first. The manifest is not copied.

use std::collections::BTreeMap;
use std::io::IsTerminal;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};

use super::super::{Kind, Provider, Request, unsupported};
use crate::brand;
use crate::output::JigError;
use crate::scaffold;
use crate::util::{redact, run_cmd_err};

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

/// A template root ready to read: a local directory, or a clone kept alive by `_tmp`.
pub struct Fetched {
    pub root: PathBuf,
    /// The commit of a cloned source.
    pub commit: Option<String>,
    _tmp: Option<TmpDir>,
}

impl Fetched {
    /// Whether it came from a git remote (anything but a local directory).
    pub fn remote(&self) -> bool {
        self.commit.is_some()
    }
}

impl Fetched {
    /// A template already on disk at a known commit (an added profile).
    pub fn stored(root: PathBuf, commit: String) -> Fetched {
        Fetched {
            root,
            commit: Some(commit),
            _tmp: None,
        }
    }
}

/// Shallow-clone `url` (at `git_ref`) into a temp dir; the root is `subdir` of the clone.
/// git's own messages are shown with any credentials in the URL removed.
pub fn clone_at(
    url: &str,
    git_ref: Option<&str>,
    subdir: Option<&Path>,
    json: bool,
) -> Result<Fetched> {
    let tmp = TmpDir::new()?;
    let repo = tmp.0.join("repo");
    let mut cmd = crate::util::git_cmd();
    cmd.args(["clone", "-q", "--depth", "1"]);
    if json || !std::io::stdin().is_terminal() {
        cmd.env("GIT_TERMINAL_PROMPT", "0"); // no credential prompt without a terminal
    }
    if let Some(r) = git_ref {
        cmd.args(["--branch", r]);
    }
    let out = cmd
        .arg("--")
        .arg(url)
        .arg(&repo)
        .stdin(std::process::Stdio::inherit())
        .output()
        .context("failed to run `git`")?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr).replace(url, &redact(url));
        return Err(JigError::new(
            "clone_failed",
            format!("git clone of {} failed: {}", redact(url), msg.trim()),
        )
        .into());
    }
    let commit = crate::util::git(&["rev-parse", "HEAD"], &repo)?;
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
    if !inside || !root.is_dir() {
        return Err(usage(format!("`{}`: subdirectory not found", redact(url))));
    }
    Ok(Fetched {
        root: root.canonicalize()?,
        commit: Some(commit),
        _tmp: Some(tmp),
    })
}

/// Clone (or locate) `source` and return its template root.
pub fn fetch(source: &str, json: bool) -> Result<Fetched> {
    let root = match parse(source)? {
        Source::Local(p) => p,
        Source::Remote {
            url,
            git_ref,
            subdir,
        } => return clone_at(&url, git_ref.as_deref(), subdir.as_deref(), json),
    };
    let root = root
        .canonicalize()
        .ok()
        .filter(|r| r.is_dir())
        .ok_or_else(|| {
            JigError::new(
                "template_source",
                format!("template `{}` is not a directory", redact(source)),
            )
        })?;
    Ok(Fetched {
        root,
        commit: None,
        _tmp: None,
    })
}

/// The template's manifest, or the default when it has none.
pub fn manifest(root: &Path) -> Result<Manifest> {
    let path = root.join(MANIFEST);
    if !path.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Ok(Manifest::default());
    }
    scaffold::parse(&std::fs::read_to_string(&path)?)
}

/// The template variables: `name`, every answer and every resolved version.
pub fn vars(
    name: &str,
    answers: &BTreeMap<String, Value>,
    versions: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut v: BTreeMap<String, String> = answers
        .iter()
        .map(|(k, a)| (k.clone(), scaffold::display(a)))
        .collect();
    v.extend(versions.clone());
    v.insert("name".into(), name.into());
    v
}

/// Which template paths these answers leave out: `[[files]]` rules whose `when` fails, matching
/// the path or a directory above it.
pub struct Include<'a> {
    off: Vec<&'a str>,
}

impl<'a> Include<'a> {
    pub fn new(m: &'a Manifest, answers: &BTreeMap<String, Value>) -> Include<'a> {
        Include {
            off: m
                .files
                .iter()
                .filter(|f| !scaffold::holds(Some(&f.when), answers))
                .map(|f| f.path.as_str())
                .collect(),
        }
    }

    fn keeps(&self, rel: &str) -> bool {
        !self
            .off
            .iter()
            .any(|p| matches(p, rel) || rel.strip_prefix(*p).is_some_and(|r| r.starts_with('/')))
    }
}

fn rel_str(rel: &Path) -> String {
    rel.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Template entries in copy order, skipping `.git`, the root manifest and excluded paths.
fn walk(
    root: &Path,
    rel: &Path,
    inc: &Include,
    out: &mut Vec<(String, std::fs::FileType)>,
) -> Result<()> {
    let mut names: Vec<_> = std::fs::read_dir(root.join(rel))?
        .map(|e| e.map(|e| e.file_name()))
        .collect::<std::io::Result<_>>()?;
    names.sort();
    for n in names {
        if n == ".git" || (rel.as_os_str().is_empty() && n == MANIFEST) {
            continue;
        }
        let r = rel.join(&n);
        let s = rel_str(&r);
        if !inc.keeps(&s) {
            continue;
        }
        let ft = root.join(&r).symlink_metadata()?.file_type();
        out.push((s, ft));
        if ft.is_dir() {
            walk(root, &r, inc, out)?;
        }
    }
    Ok(())
}

/// The files and links these answers would create, relative to the destination.
pub fn files(root: &Path, inc: &Include) -> Result<Vec<String>> {
    let mut all = vec![];
    walk(root, Path::new(""), inc, &mut all)?;
    Ok(all
        .into_iter()
        .filter(|(_, ft)| !ft.is_dir())
        .map(|(r, _)| r)
        .collect())
}

/// Render every included file the manifest lists, in memory. A `.json`/`.toml` file that parsed
/// before its variables were filled in must still parse after.
pub fn render(
    root: &Path,
    m: &Manifest,
    inc: &Include,
    vars: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut all = vec![];
    walk(root, Path::new(""), inc, &mut all)?;
    let mut out = BTreeMap::new();
    for (f, ft) in all {
        if !ft.is_file() || !m.render.iter().any(|p| matches(p, &f)) {
            continue;
        }
        let text = match std::fs::read_to_string(root.join(&f)) {
            Ok(t) => t,
            Err(e) => {
                eprintln!(
                    "warning: not rendering {}: {e}",
                    crate::scaffold::printable(&f)
                );
                continue;
            }
        };
        let filled = scaffold::fill(&f, &text, vars);
        if scaffold::parses(&f, &text) == Some(true) && scaffold::parses(&f, &filled) == Some(false)
        {
            return Err(JigError::new(
                "bad_answer",
                format!("{f} no longer parses once the answers are filled in"),
            )
            .with_hint("a placeholder there is probably outside a quoted string")
            .into());
        }
        out.insert(f, filled);
    }
    Ok(out)
}

/// Copy the template into `dest` (which must exist), writing `rendered` files' new text.
pub fn write(
    root: &Path,
    dest: &Path,
    inc: &Include,
    rendered: &BTreeMap<String, String>,
) -> Result<()> {
    if dest.canonicalize()?.starts_with(root) {
        return Err(usage("the destination is inside the template"));
    }
    let mut all = vec![];
    walk(root, Path::new(""), inc, &mut all)?;
    for (rel, ft) in all {
        let (src, dst) = (root.join(&rel), dest.join(&rel));
        // Nothing is written through a symlink at the destination, nor below one.
        let through = Path::new(&rel)
            .ancestors()
            .filter(|a| !a.as_os_str().is_empty())
            .any(|a| {
                dest.join(a)
                    .symlink_metadata()
                    .is_ok_and(|m| m.file_type().is_symlink())
            });
        if through {
            if dst
                .symlink_metadata()
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                eprintln!(
                    "warning: not writing through symlink {}",
                    crate::scaffold::printable(&dst.display().to_string())
                );
            }
            continue;
        }
        if ft.is_symlink() {
            link(root, &src, &dst)?;
        } else if ft.is_dir() {
            std::fs::create_dir_all(&dst)?;
        } else if ft.is_file() {
            match rendered.get(&rel) {
                Some(text) => {
                    std::fs::write(&dst, text).with_context(|| format!("rendering {rel}"))?
                }
                None => {
                    std::fs::copy(&src, &dst)?;
                }
            }
        }
    }
    Ok(())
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

    /// The plain fetch: defaults for every question, no steps.
    fn call(&self, req: &Request) -> Result<Value> {
        if req.op != "fetch" {
            return Err(unsupported(Kind::Template, "git", &req.op));
        }
        let (source, name) = (param(req, "source")?, param(req, "name")?);
        let dest = PathBuf::from(param(req, "dest")?);
        let f = fetch(source, req.context.json)?;
        let m = manifest(&f.root)?;
        let answers = scaffold::answers(&m, &[], None)?;
        let versions = scaffold::versions(&m, &[])?;
        let inc = Include::new(&m, &answers);
        let rendered = render(&f.root, &m, &inc, &vars(name, &answers, &versions))?;
        write(&f.root, &dest, &inc, &rendered)?;
        Ok(json!({ "dir": dest, "install": m.post.install }))
    }
}

pub use scaffold::Manifest;

pub(crate) fn link(root: &Path, src: &Path, dst: &Path) -> Result<()> {
    let target = std::fs::read_link(src)?;
    let inside = target.is_relative() && src.canonicalize().is_ok_and(|r| r.starts_with(root));
    if !inside {
        eprintln!(
            "warning: skipping symlink {} (it points outside the template)",
            crate::scaffold::printable(&src.display().to_string())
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
        eprintln!(
            "warning: skipping symlink {} on this OS",
            crate::scaffold::printable(&src.display().to_string())
        );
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
