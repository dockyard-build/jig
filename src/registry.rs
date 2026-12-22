//! Shared items: profiles (and, later, providers) fetched from a source, pinned to a commit and
//! kept under jig's data directory.
//!
//! A source root holds either `jig-registry.toml`, an index of typed items, or a single
//! `jig-template.toml` (one profile). Records live in the state file `profiles.json`; each
//! profile's files are a snapshot in `<data dir>/profiles/<name>/`.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::brand;
use crate::output::JigError;
use crate::paths;
use crate::providers::Kind;
use crate::providers::builtin::templates::{self, Fetched, Source};
use crate::scaffold::{self, Manifest};
use crate::state;
use crate::util::redact;

pub const INDEX: &str = "jig-registry.toml";
pub const INDEX_VERSION: u32 = 1;
/// Item types this jig understands.
pub const TYPES: &[&str] = &["profile", "provider"];
const STORE: &str = "profiles";

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Index {
    pub version: u32,
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub items: Vec<Item>,
}

#[derive(Deserialize, Debug, Clone)]
#[serde(deny_unknown_fields)]
pub struct Item {
    #[serde(rename = "type")]
    pub item_type: String,
    pub name: String,
    pub description: Option<String>,
    /// profile: the directory holding its jig-template.toml, relative to the index.
    pub path: Option<String>,
    /// provider: its kind and ops table.
    pub kind: Option<String>,
    pub ops: Option<toml::Table>,
}

fn bad(msg: impl Into<String>) -> anyhow::Error {
    JigError::new("bad_registry", format!("{INDEX}: {}", msg.into())).into()
}

pub fn usage(msg: impl Into<String>) -> anyhow::Error {
    JigError::new("usage", msg).into()
}

/// Item names select directories and config keys: letters, digits, `-` and `_`.
pub fn name_ok(n: &str) -> bool {
    !n.is_empty()
        && n.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        && !n.starts_with('-')
}

fn plain_path(p: &str) -> bool {
    let comps: Vec<_> = Path::new(p).components().collect();
    !comps.is_empty() && comps.iter().all(|c| matches!(c, Component::Normal(_)))
}

pub fn parse_index(text: &str) -> Result<Index> {
    let idx: Index = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
    if idx.version != INDEX_VERSION {
        return Err(JigError::new(
            "bad_registry",
            format!(
                "{INDEX} is version {}; this {} reads version {INDEX_VERSION}",
                idx.version,
                brand::BIN
            ),
        )
        .with_hint(format!("upgrade with `{} upgrade`", brand::BIN))
        .into());
    }
    for (i, it) in idx.items.iter().enumerate() {
        let what = format!("item `{}`", it.name);
        if !name_ok(&it.name) {
            return Err(bad(format!(
                "{what}: names are letters, digits, `-` and `_`"
            )));
        }
        if idx.items[..i]
            .iter()
            .any(|o| o.name == it.name && o.item_type == it.item_type)
        {
            return Err(bad(format!("{what} is listed twice")));
        }
        for t in [&it.description].into_iter().flatten() {
            if t.chars().any(scaffold::unsafe_char) {
                return Err(bad(format!("{what}: description has control characters")));
            }
        }
        match it.item_type.as_str() {
            "profile" => {
                if !it.path.as_deref().is_some_and(plain_path) {
                    return Err(bad(format!(
                        "{what}: a profile needs `path`, relative and without `..`"
                    )));
                }
                if it.kind.is_some() || it.ops.is_some() {
                    return Err(bad(format!("{what}: `kind` and `ops` are for providers")));
                }
            }
            "provider" if it.kind.is_none() || it.ops.is_none() || it.path.is_some() => {
                return Err(bad(format!(
                    "{what}: a provider needs `kind` and `ops`, and no `path`"
                )));
            }
            // Unknown types (newer jigs) are only refused when asked for: see `select`.
            _ => {}
        }
    }
    Ok(idx)
}

/// The items of `item_type` to add: those named, or every one when none are named. Asking for an
/// item of a type this jig doesn't know is an error; when taking all, they are skipped with a note.
pub fn select<'a>(idx: &'a Index, item_type: &str, names: &[String]) -> Result<Vec<&'a Item>> {
    if names.is_empty() {
        let unknown: Vec<String> = idx
            .items
            .iter()
            .filter(|i| !TYPES.contains(&i.item_type.as_str()))
            .map(|i| format!("{} ({})", i.name, i.item_type))
            .collect();
        if !unknown.is_empty() {
            eprintln!(
                "{} skipping items of types this {} doesn't know: {}",
                crate::ui::Paint::err().mark_warn(),
                brand::BIN,
                unknown.join(", ")
            );
        }
        return Ok(idx
            .items
            .iter()
            .filter(|i| i.item_type == item_type)
            .collect());
    }
    names
        .iter()
        .map(|n| {
            let found: Vec<&Item> = idx.items.iter().filter(|i| &i.name == n).collect();
            if let Some(i) = found.iter().find(|i| i.item_type == item_type) {
                return Ok(*i);
            }
            match found.first() {
                Some(i) if !TYPES.contains(&i.item_type.as_str()) => Err(JigError::new(
                    "unsupported_item_type",
                    format!(
                        "`{n}` is a `{}`, which this {} doesn't know (it knows: {})",
                        i.item_type,
                        brand::BIN,
                        TYPES.join(", ")
                    ),
                )
                .with_hint(format!("`{} upgrade` may add it", brand::BIN))
                .into()),
                Some(i) => Err(usage(format!(
                    "`{n}` is a {}, not a {item_type}",
                    i.item_type
                ))),
                None => Err(usage(format!("the registry has no item `{n}`"))),
            }
        })
        .collect()
}

/// Where a source lives: what to clone, at which ref, and the directory inside the clone.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Origin {
    /// As given, minus any credentials (see `without_credentials`).
    pub source: String,
    pub url: String,
    pub git_ref: Option<String>,
    pub subdir: Option<String>,
}

impl Origin {
    /// Resolve a source string. A local directory must be inside a git repo, so it can be pinned.
    pub fn parse(source: &str) -> Result<Origin> {
        match templates::parse(source)? {
            Source::Remote {
                url,
                git_ref,
                subdir,
            } => Ok(Origin {
                source: source.into(),
                url,
                git_ref,
                subdir: subdir.map(|s| s.to_string_lossy().into_owned()),
            }),
            Source::Local(p) => {
                let dir = p
                    .canonicalize()
                    .ok()
                    .filter(|d| d.is_dir())
                    .ok_or_else(|| usage(format!("`{source}` is not a directory")))?;
                let top = crate::util::git(&["rev-parse", "--show-toplevel"], &dir)
                    .ok()
                    .and_then(|t| PathBuf::from(t).canonicalize().ok())
                    .ok_or_else(|| {
                        JigError::new("not_a_repo", format!("`{source}` is not in a git repo"))
                            .with_hint(format!(
                                "{} pins the commit it adds: commit the directory to git first",
                                brand::BIN
                            ))
                    })?;
                let rel = dir.strip_prefix(&top).unwrap_or(Path::new(""));
                let subdir =
                    (!rel.as_os_str().is_empty()).then(|| rel.to_string_lossy().into_owned());
                Ok(Origin {
                    source: dir.to_string_lossy().into_owned(),
                    url: top.to_string_lossy().into_owned(),
                    git_ref: None,
                    subdir,
                })
            }
        }
    }

    /// This origin with any credentials removed from the source and URL: what gets stored.
    /// Later fetches authenticate through git's own credential helpers.
    pub fn without_credentials(&self) -> Origin {
        Origin {
            source: redact(&self.source),
            url: redact(&self.url),
            ..self.clone()
        }
    }

    pub fn label(&self) -> String {
        redact(&self.source)
    }

    pub fn fetch(&self, json: bool) -> Result<Fetched> {
        templates::clone_at(
            &self.url,
            self.git_ref.as_deref(),
            self.subdir.as_deref().map(Path::new),
            json,
        )
    }
}

/// What a fetched source root holds.
pub enum Contents {
    Index(Index),
    Profile(Manifest),
}

pub fn contents(root: &Path, label: &str) -> Result<Contents> {
    let idx = root.join(INDEX);
    if idx.symlink_metadata().is_ok_and(|m| m.is_file()) {
        return Ok(Contents::Index(parse_index(&std::fs::read_to_string(
            &idx,
        )?)?));
    }
    if root
        .join(brand::TEMPLATE_FILE)
        .symlink_metadata()
        .is_ok_and(|m| m.is_file())
    {
        return Ok(Contents::Profile(templates::manifest(root)?));
    }
    Err(JigError::new(
        "not_a_registry",
        format!(
            "`{label}` has neither {INDEX} nor {} at its root",
            brand::TEMPLATE_FILE
        ),
    )
    .into())
}

/// An item's directory inside the fetched root, refusing anything that leaves it.
pub fn item_root(root: &Path, item: &Item) -> Result<PathBuf> {
    let path = item.path.as_deref().unwrap_or_default();
    root.join(path)
        .canonicalize()
        .ok()
        .filter(|p| p.starts_with(root) && p.is_dir())
        .ok_or_else(|| {
            bad(format!(
                "item `{}`: `{path}` is not a directory here",
                item.name
            ))
        })
}

/// One added profile.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    #[serde(flatten)]
    pub origin: Origin,
    /// The index item it came from, when the source is a registry.
    pub item: Option<String>,
    pub commit: String,
    pub description: Option<String>,
}

pub fn profiles() -> Result<BTreeMap<String, Profile>> {
    state::read(STORE)
}

pub fn profiles_dir() -> Result<PathBuf> {
    Ok(paths::data_dir()?.join("profiles"))
}

/// Where a profile's files are kept.
pub fn profile_dir(name: &str) -> Result<PathBuf> {
    Ok(profiles_dir()?.join(name))
}

/// The trust key a profile's commands are approved under.
pub fn trust_key(name: &str) -> String {
    format!("profile:{name}")
}

/// Record a profile, failing if the name is taken (unless `replace`).
pub fn save(name: &str, p: Profile, replace: bool) -> Result<()> {
    state::update(STORE, |m: &mut BTreeMap<String, Profile>| {
        if !replace && m.contains_key(name) {
            return Err(taken(name, "a profile"));
        }
        m.insert(name.into(), p);
        Ok(())
    })
}

pub fn forget(name: &str) -> Result<bool> {
    state::update(STORE, |m: &mut BTreeMap<String, Profile>| {
        Ok(m.remove(name).is_some())
    })
}

pub fn taken(name: &str, by: &str) -> anyhow::Error {
    JigError::new("name_taken", format!("`{name}` is already {by}"))
        .with_hint(format!(
            "add it under another name with --as <name>, or remove the other one first (`{} profile rm {name}`)",
            brand::BIN
        ))
        .into()
}

/// Copy `src` into a new directory `dst`: files, directories and relative symlinks that stay
/// inside `src`; never `.git`.
pub fn snapshot(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for e in std::fs::read_dir(src)? {
        let e = e?;
        let (n, ft) = (e.file_name(), e.file_type()?);
        if n == ".git" {
            continue;
        }
        let (s, d) = (src.join(&n), dst.join(&n));
        if ft.is_symlink() {
            templates::link(src, &s, &d)?;
        } else if ft.is_dir() {
            snapshot(&s, &d)?;
        } else if ft.is_file() {
            std::fs::copy(&s, &d).with_context(|| format!("copying {}", s.display()))?;
        }
    }
    Ok(())
}

/// Swap a profile's stored files for `new` (a snapshot made next to them), keeping the old ones
/// until the new ones are in place.
pub fn install_snapshot(name: &str, new: &Path) -> Result<()> {
    let dir = profile_dir(name)?;
    let old = dir.with_file_name(format!(".old-{name}-{}", std::process::id()));
    let had = dir.exists();
    if had {
        std::fs::rename(&dir, &old)?;
    }
    if let Err(e) = std::fs::rename(new, &dir) {
        if had {
            let _ = std::fs::rename(&old, &dir);
        }
        return Err(e.into());
    }
    if had {
        let _ = std::fs::remove_dir_all(&old);
    }
    Ok(())
}

/// A fresh staging directory beside the stored profiles (so a rename moves it in).
pub fn staging(name: &str) -> Result<PathBuf> {
    let base = profiles_dir()?;
    std::fs::create_dir_all(&base)?;
    let p = base.join(format!(".staging-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    Ok(p)
}

/// Every file and link under `root` (not `.git`), with its contents (a link's target).
fn tree(root: &Path, rel: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> Result<()> {
    for e in std::fs::read_dir(root.join(rel))? {
        let e = e?;
        let (n, ft) = (e.file_name(), e.file_type()?);
        if n == ".git" {
            continue;
        }
        let r = rel.join(&n);
        let key = r.to_string_lossy().replace('\\', "/");
        if ft.is_dir() {
            tree(root, &r, out)?;
        } else if ft.is_symlink() {
            let t = std::fs::read_link(e.path())?;
            out.insert(key, format!("-> {}", t.display()).into_bytes());
        } else {
            out.insert(key, std::fs::read(e.path())?);
        }
    }
    Ok(())
}

/// What changed between two versions of a profile: files added, removed and changed.
#[derive(Debug, Default, Serialize)]
pub struct Changes {
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub changed: Vec<String>,
}

pub fn changes(old: &Path, new: &Path) -> Result<Changes> {
    let (mut a, mut b) = (BTreeMap::new(), BTreeMap::new());
    tree(old, Path::new(""), &mut a)?;
    tree(new, Path::new(""), &mut b)?;
    let mut c = Changes::default();
    for (k, v) in &b {
        match a.get(k) {
            None => c.added.push(k.clone()),
            Some(o) if o != v => c.changed.push(k.clone()),
            _ => {}
        }
    }
    c.removed = a.keys().filter(|k| !b.contains_key(*k)).cloned().collect();
    Ok(c)
}

/// The commands a manifest can run, as lines to compare: the install setting and each step.
pub fn command_lines(m: &Manifest) -> Vec<String> {
    let mut v = vec![format!("install = {}", m.post.install)];
    for s in &m.steps {
        let when = s
            .when
            .as_ref()
            .map(|w| {
                format!(
                    "  when {}",
                    toml::Value::Table(w.clone().into_iter().collect())
                )
            })
            .unwrap_or_default();
        // `when` values of text questions aren't held to the character rules, so escape here.
        v.push(scaffold::printable(&format!(
            "{}{when}",
            shlex::try_join(s.run.iter().map(String::as_str)).unwrap_or_default()
        )));
    }
    v
}

/// A provider installed from a registry: a TOML command template like
/// `[providers.<kind>.<name>]`, recorded with where it came from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SharedProvider {
    pub kind: Kind,
    pub name: String,
    #[serde(flatten)]
    pub origin: Origin,
    /// The registry item it came from (its name there; `--as` may rename it here).
    pub item: String,
    pub commit: String,
    pub description: Option<String>,
    pub ops: toml::Table,
}

const PROVIDERS: &str = "providers";

fn provider_id(kind: Kind, name: &str) -> String {
    format!("{kind}.{name}")
}

pub fn shared_providers() -> Result<BTreeMap<String, SharedProvider>> {
    state::read(PROVIDERS)
}

pub fn shared_provider(kind: Kind, name: &str) -> Result<Option<SharedProvider>> {
    Ok(shared_providers()?.remove(&provider_id(kind, name)))
}

pub fn save_provider(p: SharedProvider, replace: bool) -> Result<()> {
    state::update(PROVIDERS, |m: &mut BTreeMap<String, SharedProvider>| {
        let id = provider_id(p.kind, &p.name);
        if !replace && m.contains_key(&id) {
            return Err(provider_taken(p.kind, &p.name, "a shared provider"));
        }
        m.insert(id, p);
        Ok(())
    })
}

pub fn forget_provider(kind: Kind, name: &str) -> Result<bool> {
    state::update(PROVIDERS, |m: &mut BTreeMap<String, SharedProvider>| {
        Ok(m.remove(&provider_id(kind, name)).is_some())
    })
}

pub fn provider_taken(kind: Kind, name: &str, by: &str) -> anyhow::Error {
    JigError::new(
        "name_taken",
        format!("{kind} provider `{name}` is already {by}"),
    )
    .with_hint(
        "add it under another name with --as <name>; a shared provider never replaces one you have",
    )
    .into()
}

impl SharedProvider {
    /// The trust key its commands are approved under.
    pub fn trust_key(&self) -> String {
        format!("provider:{}", provider_id(self.kind, &self.name))
    }

    /// What approval covers: where it came from and exactly what it runs. A new commit that
    /// leaves the ops alone doesn't ask again.
    pub fn fingerprint(&self) -> String {
        crate::trust::fingerprint_of(&serde_json::json!({
            "source": self.origin.label(), "kind": self.kind, "name": self.name, "ops": self.ops,
        }))
    }
}

/// An op table as lines (`op = …`), escaped for printing.
pub fn ops_lines(ops: &toml::Table) -> Vec<String> {
    ops.iter()
        .map(|(k, v)| scaffold::printable(&format!("{k} = {v}")))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_validation() {
        let ok = "version = 1\n[[items]]\ntype = \"profile\"\nname = \"a\"\npath = \"p/a\"\n\
                  [[items]]\ntype = \"provider\"\nname = \"d\"\nkind = \"deploy\"\nops = { deploy = [\"x\"] }\n\
                  [[items]]\ntype = \"machine\"\nname = \"m\"\n";
        let idx = parse_index(ok).unwrap();
        assert_eq!(select(&idx, "profile", &[]).unwrap().len(), 1);
        assert!(select(&idx, "profile", &["a".into()]).is_ok());
        let e = select(&idx, "profile", &["m".into()])
            .unwrap_err()
            .to_string();
        assert!(e.contains("`machine`"), "{e}");
        assert!(select(&idx, "profile", &["d".into()]).is_err());
        assert!(select(&idx, "profile", &["zz".into()]).is_err());
        for (bad, needle) in [
            ("version = 2", "version 2"),
            ("version = 1\nextra = 1", "unknown field"),
            (
                "version = 1\n[[items]]\ntype = \"profile\"\nname = \"a\"",
                "needs `path`",
            ),
            (
                "version = 1\n[[items]]\ntype = \"profile\"\nname = \"a\"\npath = \"../x\"",
                "needs `path`",
            ),
            (
                "version = 1\n[[items]]\ntype = \"profile\"\nname = \"a b\"\npath = \"x\"",
                "names are",
            ),
            (
                "version = 1\n[[items]]\ntype = \"provider\"\nname = \"a\"\nkind = \"deploy\"",
                "needs `kind`",
            ),
            (
                "version = 1\n[[items]]\ntype = \"profile\"\nname = \"a\"\npath = \"x\"\n[[items]]\ntype = \"profile\"\nname = \"a\"\npath = \"y\"",
                "twice",
            ),
        ] {
            let e = parse_index(bad).unwrap_err().to_string();
            assert!(e.contains(needle), "{bad}: {e}");
        }
    }
}
