//! `jig-template.toml`: the manifest a template or profile may carry, the questions it asks and
//! the values those answers become. Declarative only: no code runs from here.

use std::collections::BTreeMap;
use std::io::{BufRead, Read, Write};
use std::time::Duration;

use anyhow::Result;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::brand;
use crate::output::JigError;
use crate::ui::Paint;

/// The newest manifest version this jig understands.
pub const VERSION: u32 = 1;

/// Top-level keys of a manifest. A versioned manifest may use no others; an unversioned one
/// (written for older jigs) keeps having unknown keys ignored.
const KEYS: &[&str] = &[
    "version",
    "type",
    "name",
    "description",
    "render",
    "versions",
    "questions",
    "files",
    "steps",
    "post",
];

#[derive(Deserialize, Default, Debug)]
pub struct Manifest {
    pub version: Option<u32>,
    #[serde(rename = "type")]
    pub item_type: Option<String>,
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(default)]
    pub render: Vec<String>,
    #[serde(default)]
    pub versions: BTreeMap<String, NpmVersion>,
    #[serde(default)]
    pub questions: Vec<Question>,
    #[serde(default)]
    pub files: Vec<FileRule>,
    #[serde(default)]
    pub steps: Vec<Step>,
    #[serde(default)]
    pub post: Post,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct NpmVersion {
    pub npm: String,
    #[serde(default = "latest")]
    pub tag: String,
}

fn latest() -> String {
    "latest".into()
}

#[derive(Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum QType {
    Text,
    Select,
    Multiselect,
    Confirm,
}

pub type When = BTreeMap<String, toml::Value>;

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub key: String,
    #[serde(rename = "type")]
    pub qtype: QType,
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<String>,
    pub default: Option<toml::Value>,
    pub validate: Option<Validate>,
    pub when: Option<When>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Validate {
    pub pattern: String,
    pub message: Option<String>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct FileRule {
    pub path: String,
    pub when: When,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub run: Vec<String>,
    pub when: Option<When>,
}

#[derive(Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Post {
    #[serde(default = "yes")]
    pub install: bool,
}

impl Default for Post {
    fn default() -> Post {
        Post { install: true }
    }
}

fn yes() -> bool {
    true
}

fn bad(msg: impl Into<String>) -> anyhow::Error {
    JigError::new(
        "bad_template",
        format!("{}: {}", brand::TEMPLATE_FILE, msg.into()),
    )
    .into()
}

fn usage(msg: impl Into<String>) -> anyhow::Error {
    JigError::new("usage", msg).into()
}

/// A variable name: `[a-z][a-z0-9_]*`.
fn key_ok(k: &str) -> bool {
    let mut c = k.chars();
    c.next().is_some_and(|f| f.is_ascii_lowercase())
        && c.all(|x| x.is_ascii_lowercase() || x.is_ascii_digit() || x == '_')
}

/// A path rule (render or files): relative, no `..`, at most one `*`, only in the last segment.
pub fn path_rule_ok(p: &str) -> bool {
    use std::path::{Component, Path};
    let comps: Vec<_> = Path::new(p).components().collect();
    let normal = !comps.is_empty() && comps.iter().all(|c| matches!(c, Component::Normal(_)));
    let stars = p.matches('*').count();
    let last_only = stars == 0
        || (stars == 1
            && !p
                .trim_end_matches('/')
                .rsplit_once('/')
                .is_some_and(|(d, _)| d.contains('*')));
    normal && last_only && !p.ends_with('/')
}

/// npm package names and dist-tags end up in a URL path, so they are kept to plain characters.
fn npm_ok(s: &str, scoped: bool) -> bool {
    let body = match s.strip_prefix('@') {
        Some(rest) if scoped => match rest.split_once('/') {
            Some((scope, name)) if !scope.is_empty() && !name.is_empty() => {
                return [scope, name].iter().all(|p| npm_ok(p, false));
            }
            _ => return false,
        },
        _ => s,
    };
    !body.is_empty()
        && !body.starts_with('.')
        && body
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '~'))
}

/// Parse a manifest's text and check it whole: keys, types, defaults, conditions, rules.
pub fn parse(text: &str) -> Result<Manifest> {
    let table: toml::Table = toml::from_str(text).map_err(|e| bad(e.to_string()))?;
    let versioned = table.contains_key("version");
    if versioned && let Some(k) = table.keys().find(|k| !KEYS.contains(&k.as_str())) {
        return Err(bad(format!("unknown key `{k}`")));
    }
    let m: Manifest = table
        .try_into()
        .map_err(|e: toml::de::Error| bad(e.to_string()))?;
    m.check()?;
    Ok(m)
}

impl Manifest {
    fn question(&self, key: &str) -> Option<&Question> {
        self.questions.iter().find(|q| q.key == key)
    }

    fn check(&self) -> Result<()> {
        match self.version {
            None | Some(VERSION) => {}
            Some(v) => {
                return Err(JigError::new(
                    "bad_template",
                    format!(
                        "{} is manifest version {v}; this {} reads version {VERSION}",
                        brand::TEMPLATE_FILE,
                        brand::BIN
                    ),
                )
                .with_hint(format!("upgrade with `{} upgrade`", brand::BIN))
                .into());
            }
        }
        for t in [&self.name, &self.description].into_iter().flatten() {
            clean(t).map_err(|e| bad(format!("name/description: {e}")))?;
        }
        if let Some(t) = &self.item_type
            && t != "profile"
        {
            return Err(bad(format!(
                "`type = \"{t}\"`: a template manifest is a `profile`"
            )));
        }
        for p in self.render.iter().chain(self.files.iter().map(|f| &f.path)) {
            if !path_rule_ok(p) {
                return Err(bad(format!(
                    "path `{p}` must be relative, without `..`, with at most one `*` in the last segment"
                )));
            }
        }
        let mut seen: Vec<&str> = vec![];
        let claim = |k: &str, what: &str, seen: &[&str]| -> Result<()> {
            if !key_ok(k) {
                return Err(bad(format!(
                    "{what} key `{k}` must be lowercase letters, digits and `_`, starting with a letter"
                )));
            }
            if k == "name" || seen.contains(&k) {
                return Err(bad(format!(
                    "{what} key `{k}` is already used (`name` is reserved)"
                )));
            }
            Ok(())
        };
        for (k, v) in &self.versions {
            claim(k, "versions", &seen)?;
            seen.push(k);
            if !npm_ok(&v.npm, true) || !npm_ok(&v.tag, false) {
                return Err(bad(format!(
                    "versions.{k}: `{}` at `{}` is not a valid npm package and tag",
                    v.npm, v.tag
                )));
            }
        }
        for (i, q) in self.questions.iter().enumerate() {
            claim(&q.key, "question", &seen)?;
            let earlier = &self.questions[..i];
            self.check_question(q, earlier)?;
            seen.push(&q.key);
        }
        for f in &self.files {
            self.check_when(&f.when, &self.questions, &format!("files `{}`", f.path))?;
        }
        for (i, s) in self.steps.iter().enumerate() {
            let what = format!("steps[{i}]");
            for a in &s.run {
                clean(a).map_err(|e| bad(format!("{what}: {e}")))?;
            }
            match s.run.first() {
                None => return Err(bad(format!("{what}: `run` is empty"))),
                Some(p) if p.contains("{{") => {
                    return Err(bad(format!(
                        "{what}: the program (`{p}`) can't come from a variable"
                    )));
                }
                _ => {}
            }
            if let Some(w) = &s.when {
                self.check_when(w, &self.questions, &what)?;
            }
        }
        Ok(())
    }

    fn check_question(&self, q: &Question, earlier: &[Question]) -> Result<()> {
        let what = format!("question `{}`", q.key);
        for t in [
            Some(&q.prompt),
            q.validate.as_ref().and_then(|v| v.message.as_ref()),
        ]
        .into_iter()
        .flatten()
        {
            clean(t).map_err(|e| bad(format!("{what}: {e}")))?;
        }
        let choice = matches!(q.qtype, QType::Select | QType::Multiselect);
        if choice && q.options.is_empty() {
            return Err(bad(format!("{what} needs `options`")));
        }
        if !choice && !q.options.is_empty() {
            return Err(bad(format!(
                "{what}: `options` is only for select and multiselect"
            )));
        }
        for (i, o) in q.options.iter().enumerate() {
            if q.options[..i].contains(o) || o.is_empty() || o.contains(',') {
                return Err(bad(format!(
                    "{what}: option `{o}` is empty, repeated or holds a `,`"
                )));
            }
            clean(o).map_err(|e| bad(format!("{what}: {e}")))?;
        }
        if q.validate.is_some() && q.qtype != QType::Text {
            return Err(bad(format!("{what}: `validate` is only for text")));
        }
        if let Some(v) = &q.validate {
            regex::Regex::new(&v.pattern).map_err(|e| bad(format!("{what}: bad pattern: {e}")))?;
        }
        if let Some(d) = &q.default {
            let as_answer = match (q.qtype, d) {
                (QType::Text | QType::Select, toml::Value::String(s)) => json!(s),
                (QType::Confirm, toml::Value::Boolean(b)) => json!(b),
                (QType::Multiselect, toml::Value::Array(a)) => {
                    let items: Option<Vec<&str>> = a.iter().map(|v| v.as_str()).collect();
                    json!(items.ok_or_else(|| bad(format!("{what}: default must be strings")))?)
                }
                _ => {
                    return Err(bad(format!(
                        "{what}: default must be {}",
                        match q.qtype {
                            QType::Confirm => "true or false",
                            QType::Multiselect => "a list of options",
                            _ => "a string",
                        }
                    )));
                }
            };
            check_answer(q, &as_answer).map_err(|e| bad(format!("{what}: default: {e}")))?;
        }
        if let Some(w) = &q.when {
            self.check_when(w, earlier, &what)?;
        }
        Ok(())
    }

    /// A condition names questions in `scope` and compares them with values of the right type.
    fn check_when(&self, w: &When, scope: &[Question], what: &str) -> Result<()> {
        if w.is_empty() {
            return Err(bad(format!("{what}: `when` is empty")));
        }
        for (k, v) in w {
            let Some(q) = scope.iter().find(|q| &q.key == k) else {
                let why = if self.question(k).is_some() {
                    "a later question"
                } else {
                    "not a question"
                };
                return Err(bad(format!("{what}: `when` uses `{k}`, {why}")));
            };
            let values: Vec<&toml::Value> = match v {
                toml::Value::Array(a) if !a.is_empty() => a.iter().collect(),
                other => vec![other],
            };
            for x in values {
                let ok = match (q.qtype, x) {
                    (QType::Confirm, toml::Value::Boolean(_)) => true,
                    (QType::Text, toml::Value::String(_)) => true,
                    (QType::Select | QType::Multiselect, toml::Value::String(s)) => {
                        q.options.contains(s)
                    }
                    _ => false,
                };
                if !ok {
                    return Err(bad(format!(
                        "{what}: `when` compares `{k}` with `{x}`, which it can never be"
                    )));
                }
            }
        }
        Ok(())
    }
}

/// Text jig prints or writes must not steer the terminal: no control characters, and no bidi
/// overrides that could make a shown command read differently from what runs.
pub fn unsafe_char(c: char) -> bool {
    c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `s` with anything [`unsafe_char`] escaped, for printing text that came from a repo.
pub fn printable(s: &str) -> String {
    s.chars()
        .flat_map(|c| {
            if unsafe_char(c) {
                c.escape_unicode().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

/// Answers end up in files and arguments: no newlines, control or bidi characters.
fn clean(s: &str) -> Result<(), String> {
    match s.chars().find(|c| unsafe_char(*c)) {
        Some(c) => Err(format!(
            "{c:?} is not allowed (no newlines or control characters)"
        )),
        None => Ok(()),
    }
}

/// Check an answer against the question's type, options, pattern and character rules.
fn check_answer(q: &Question, a: &Value) -> Result<(), String> {
    match (q.qtype, a) {
        (QType::Confirm, Value::Bool(_)) => Ok(()),
        (QType::Text, Value::String(s)) => {
            clean(s)?;
            if let Some(v) = &q.validate {
                // Compiled again here: answers are few and patterns small.
                let re = regex::Regex::new(&v.pattern).map_err(|e| e.to_string())?;
                if !re.is_match(s) {
                    return Err(v
                        .message
                        .clone()
                        .unwrap_or_else(|| format!("`{s}` doesn't match `{}`", v.pattern)));
                }
            }
            Ok(())
        }
        (QType::Select, Value::String(s)) if q.options.contains(s) => Ok(()),
        (QType::Multiselect, Value::Array(items))
            if items
                .iter()
                .all(|i| i.as_str().is_some_and(|s| q.options.iter().any(|o| o == s))) =>
        {
            Ok(())
        }
        _ => Err(format!(
            "`{}` is not one of: {}",
            display(a),
            q.options.join(", ")
        )),
    }
}

/// An answer as text: lists comma-joined, bools as `true`/`false`.
pub fn display(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(display).collect::<Vec<_>>().join(","),
        other => other.to_string(),
    }
}

/// Parse typed text (from `--set` or a prompt) as an answer to `q`.
fn parse_answer(q: &Question, raw: &str) -> Result<Value, String> {
    let v = match q.qtype {
        QType::Text | QType::Select => json!(raw),
        QType::Confirm => match raw.trim().to_lowercase().as_str() {
            "y" | "yes" | "true" => json!(true),
            "n" | "no" | "false" => json!(false),
            _ => return Err(format!("`{raw}` is not yes or no")),
        },
        QType::Multiselect => {
            let picked: Vec<&str> = raw
                .split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .collect();
            if let Some(p) = picked.iter().find(|p| !q.options.iter().any(|o| o == *p)) {
                return Err(format!("`{p}` is not one of: {}", q.options.join(", ")));
            }
            // Kept in option order, each once.
            json!(
                q.options
                    .iter()
                    .filter(|o| picked.contains(&o.as_str()))
                    .collect::<Vec<_>>()
            )
        }
    };
    check_answer(q, &v)?;
    Ok(v)
}

/// Does `when` hold for these answers? A skipped question matches nothing.
pub fn holds(when: Option<&When>, answers: &BTreeMap<String, Value>) -> bool {
    let Some(w) = when else { return true };
    w.iter().all(|(k, want)| {
        let Some(got) = answers.get(k) else {
            return false;
        };
        let wants: Vec<&toml::Value> = match want {
            toml::Value::Array(a) => a.iter().collect(),
            one => vec![one],
        };
        wants.iter().any(|w| {
            let w = match w {
                toml::Value::String(s) => json!(s),
                toml::Value::Boolean(b) => json!(b),
                _ => return false,
            };
            match got {
                Value::Array(items) => items.contains(&w),
                one => *one == w,
            }
        })
    })
}

/// `key=value` from `--set`.
pub fn parse_set(s: &str) -> Result<(String, String), String> {
    s.split_once('=')
        .map(|(k, v)| (k.trim().to_string(), v.to_string()))
        .filter(|(k, _)| !k.is_empty())
        .ok_or_else(|| format!("`{s}`: expected key=value"))
}

/// Gather every answer: `--set` first, then a prompt on `input` (a terminal), else the default.
/// Fails listing every required answer that is still missing. Never touches `input` when None.
pub fn answers(
    m: &Manifest,
    sets: &[(String, String)],
    mut input: Option<&mut dyn BufRead>,
) -> Result<BTreeMap<String, Value>> {
    let mut given: BTreeMap<&str, &str> = BTreeMap::new();
    for (k, v) in sets {
        if m.question(k).is_none() && !m.versions.contains_key(k) {
            let known: Vec<&str> = m
                .questions
                .iter()
                .map(|q| q.key.as_str())
                .chain(m.versions.keys().map(String::as_str))
                .collect();
            return Err(usage(format!(
                "--set {k}: this template has no `{k}` (it has: {})",
                if known.is_empty() {
                    "nothing to set".into()
                } else {
                    known.join(", ")
                }
            )));
        }
        if given.insert(k, v).is_some() {
            return Err(usage(format!("--set {k} is given twice")));
        }
    }
    let mut out = BTreeMap::new();
    let mut missing = vec![];
    for q in &m.questions {
        if !holds(q.when.as_ref(), &out) {
            continue;
        }
        let default = q.default.as_ref().map(|d| match d {
            toml::Value::Boolean(b) => json!(b),
            toml::Value::Array(a) => json!(a.iter().filter_map(|v| v.as_str()).collect::<Vec<_>>()),
            other => json!(other.as_str().unwrap_or_default()),
        });
        // A multiselect with no default may select nothing.
        let default = default.or_else(|| (q.qtype == QType::Multiselect).then(|| json!([])));
        let v = if let Some(raw) = given.get(q.key.as_str()) {
            parse_answer(q, raw).map_err(|e| usage(format!("--set {}: {e}", q.key)))?
        } else if let Some(inp) = input.as_deref_mut() {
            ask(q, default.as_ref(), inp)?
        } else if let Some(d) = default {
            d
        } else {
            missing.push(q.key.clone());
            continue;
        };
        out.insert(q.key.clone(), v);
    }
    if !missing.is_empty() {
        return Err(JigError::new(
            "missing_answers",
            format!("this template needs answers for: {}", missing.join(", ")),
        )
        .with_hint(format!(
            "pass them with {}",
            missing
                .iter()
                .map(|k| format!("--set {k}=…"))
                .collect::<Vec<_>>()
                .join(" ")
        ))
        .into());
    }
    for (k, v) in &given {
        if let Some(q) = m.question(k)
            && !out.contains_key(*k)
        {
            eprintln!(
                "{} --set {k}={v} is ignored: `{}` isn't asked with these answers",
                Paint::err().mark_warn(),
                q.key
            );
        }
    }
    Ok(out)
}

/// Ask one question on stderr until the answer is valid. Empty input takes the default.
fn ask(q: &Question, default: Option<&Value>, input: &mut dyn BufRead) -> Result<Value> {
    let p = Paint::err();
    loop {
        let hint = match (q.qtype, default) {
            (QType::Confirm, Some(Value::Bool(true))) => "[Y/n]".to_string(),
            (QType::Confirm, Some(Value::Bool(false))) => "[y/N]".to_string(),
            (QType::Confirm, _) => "[y/n]".to_string(),
            (QType::Multiselect, Some(d)) if !display(d).is_empty() => {
                format!("numbers, comma-separated [{}]", display(d))
            }
            (QType::Multiselect, _) => "numbers, comma-separated, or empty for none".into(),
            (_, Some(d)) => format!("[{}]", display(d)),
            _ => String::new(),
        };
        eprintln!("{}  {}", p.bold(&q.prompt), p.dim(&hint));
        for (i, o) in q.options.iter().enumerate() {
            eprintln!("  {}) {o}", i + 1);
        }
        eprint!("> ");
        std::io::stderr().flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            return Err(crate::output::cancelled());
        }
        let raw = line.trim_end_matches(['\n', '\r']);
        if raw.trim().is_empty() {
            match default {
                Some(d) => return Ok(d.clone()),
                None => {
                    eprintln!("{} an answer is required", p.mark_bad());
                    continue;
                }
            }
        }
        // Numbers pick options.
        let raw = if q.options.is_empty() {
            raw.to_string()
        } else {
            raw.split(',')
                .map(|s| {
                    let s = s.trim();
                    match s.parse::<usize>() {
                        Ok(n) if (1..=q.options.len()).contains(&n) => q.options[n - 1].clone(),
                        _ => s.to_string(),
                    }
                })
                .collect::<Vec<_>>()
                .join(",")
        };
        match parse_answer(q, &raw) {
            Ok(v) => return Ok(v),
            Err(e) => eprintln!("{} {e}", p.mark_bad()),
        }
    }
}

/// Resolve each `[versions]` entry (unless `--set` gave one) from the npm registry
/// (`$npm_config_registry`, else registry.npmjs.org).
pub fn versions(m: &Manifest, sets: &[(String, String)]) -> Result<BTreeMap<String, String>> {
    let mut out = BTreeMap::new();
    for (k, v) in &m.versions {
        let value = match sets.iter().find(|(s, _)| s == k) {
            Some((_, given)) => {
                clean(given).map_err(|e| usage(format!("--set {k}: {e}")))?;
                given.clone()
            }
            None => dist_tag(&v.npm, &v.tag).map_err(|e| {
                JigError::new(
                    "version_lookup",
                    format!("can't resolve npm `{}` at `{}`: {e:#}", v.npm, v.tag),
                )
                .with_hint(format!("give it with --set {k}=<version>"))
            })?,
        };
        out.insert(k.clone(), value);
    }
    Ok(out)
}

fn registry() -> String {
    ["npm_config_registry", "NPM_CONFIG_REGISTRY"]
        .iter()
        .find_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()))
        .unwrap_or_else(|| "https://registry.npmjs.org".into())
        .trim_end_matches('/')
        .to_string()
}

fn dist_tag(pkg: &str, tag: &str) -> Result<String> {
    let url = format!(
        "{}/-/package/{}/dist-tags",
        registry(),
        pkg.replace('/', "%2f")
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(10))
        .user_agent(format!("{}/{}", brand::BIN, env!("CARGO_PKG_VERSION")))
        .build()?;
    let res = client.get(&url).send()?.error_for_status()?;
    let mut body = String::new();
    res.take(1024 * 1024).read_to_string(&mut body)?;
    let tags: Value = serde_json::from_str(&body)?;
    let v = tags[tag]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no dist-tag `{tag}`"))?;
    clean(v).map_err(|e| anyhow::anyhow!("registry answered a bad version: {e}"))?;
    Ok(v.to_string())
}

/// Escape `value` for the inside of a string literal in a `.json` or `.toml` file (JSON string
/// escapes are valid TOML basic-string escapes); other files get it as is.
pub fn escape_for(file: &str, value: &str) -> String {
    let ext = file.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("json" | "toml") => {
            let s = serde_json::to_string(value).expect("a string serialises");
            s[1..s.len() - 1].to_string()
        }
        _ => value.to_string(),
    }
}

/// Whether a `.json`/`.toml` file's text parses (None for other files).
pub fn parses(file: &str, text: &str) -> Option<bool> {
    let ext = file.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase());
    match ext.as_deref() {
        Some("json") => Some(serde_json::from_str::<Value>(text).is_ok()),
        Some("toml") => Some(toml::from_str::<toml::Table>(text).is_ok()),
        _ => None,
    }
}

/// Replace each exact `{{key}}` whose key is in `vars`, escaped for `file`; anything else is left.
pub fn fill(file: &str, text: &str, vars: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        match after
            .find("}}")
            .and_then(|end| vars.get(&after[..end]).map(|v| (v, end)))
        {
            Some((v, end)) => {
                out.push_str(&escape_for(file, v));
                rest = &after[end + 2..];
            }
            None => {
                out.push_str("{{");
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = r#"
version = 1
name = "x"
render = ["package.json"]
[versions]
payload = { npm = "payload" }
[[questions]]
key = "database"
type = "select"
prompt = "Which database?"
options = ["postgres", "sqlite"]
default = "postgres"
[[questions]]
key = "docker"
type = "confirm"
prompt = "Docker?"
default = true
when = { database = "postgres" }
[[questions]]
key = "features"
type = "multiselect"
prompt = "Features?"
options = ["auth", "blog"]
[[questions]]
key = "slug"
type = "text"
prompt = "Slug?"
validate = { pattern = "^[a-z]+$" }
[[files]]
path = "docker-compose.yml"
when = { docker = true }
[[steps]]
run = ["pnpm", "gen", "{{database}}"]
when = { features = "auth" }
"#;

    fn sets(v: &[(&str, &str)]) -> Vec<(String, String)> {
        v.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[test]
    fn parses_a_full_manifest() {
        let m = parse(GOOD).unwrap();
        assert_eq!(m.questions.len(), 4);
        assert_eq!(m.versions["payload"].tag, "latest");
    }

    #[test]
    fn unversioned_manifests_ignore_unknown_keys() {
        assert!(parse("render = []\nextra = 1\n").is_ok());
        assert!(parse("version = 1\nextra = 1\n").is_err());
    }

    #[test]
    fn rejects_bad_manifests() {
        for (bad, needle) in [
            ("version = 2", "version 2"),
            ("type = \"provider\"", "profile"),
            (
                "[[questions]]\nkey = \"Bad\"\ntype = \"text\"\nprompt = \"?\"",
                "lowercase",
            ),
            (
                "[[questions]]\nkey = \"name\"\ntype = \"text\"\nprompt = \"?\"",
                "reserved",
            ),
            (
                "[[questions]]\nkey = \"a\"\ntype = \"select\"\nprompt = \"?\"",
                "needs `options`",
            ),
            (
                "[[questions]]\nkey = \"a\"\ntype = \"select\"\nprompt = \"?\"\noptions = [\"x\"]\ndefault = \"y\"",
                "default",
            ),
            (
                "[[questions]]\nkey = \"a\"\ntype = \"confirm\"\nprompt = \"?\"\ndefault = \"yes\"",
                "true or false",
            ),
            (
                "[[questions]]\nkey = \"a\"\ntype = \"text\"\nprompt = \"?\"\nwhen = { b = true }\n[[questions]]\nkey = \"b\"\ntype = \"confirm\"\nprompt = \"?\"",
                "later question",
            ),
            (
                "[[questions]]\nkey = \"a\"\ntype = \"confirm\"\nprompt = \"?\"\n[[files]]\npath = \"x\"\nwhen = { a = \"yes\" }",
                "never be",
            ),
            (
                "[[questions]]\nkey = \"a\"\ntype = \"text\"\nprompt = \"?\"\nnope = 1",
                "unknown field",
            ),
            (
                "[[questions]]\nkey = \"a\"\ntype = \"text\"\nprompt = \"?\"\nvalidate = { pattern = \"(\" }",
                "bad pattern",
            ),
            (
                "[[files]]\npath = \"../x\"\nwhen = { a = true }",
                "relative",
            ),
            ("[[steps]]\nrun = []", "empty"),
            ("[[steps]]\nrun = [\"{{a}}\"]", "program"),
            ("[[steps]]\nrun = [\"echo\", \"\\u001b[2K\"]", "control"),
            ("[[steps]]\nrun = [\"echo\", \"\\u202e\"]", "not allowed"),
            ("description = \"a\\u001bb\"", "control"),
            ("[versions]\nx = { npm = \"a/../b\" }", "npm"),
            ("[versions]\nx = { npm = \"ok\", tag = \"a/b\" }", "npm"),
            (
                "[versions]\nx = { npm = \"p\" }\n[[questions]]\nkey = \"x\"\ntype = \"text\"\nprompt = \"?\"",
                "already used",
            ),
        ] {
            let e = parse(bad).unwrap_err().to_string();
            assert!(e.contains(needle), "{bad}: {e}");
        }
    }

    #[test]
    fn defaults_sets_and_conditions() {
        let m = parse(GOOD).unwrap();
        // `slug` has no default.
        let e = answers(&m, &[], None).unwrap_err().to_string();
        assert!(e.contains("slug"), "{e}");
        let a = answers(&m, &sets(&[("slug", "abc")]), None).unwrap();
        assert_eq!(a["database"], json!("postgres"));
        assert_eq!(a["docker"], json!(true));
        assert_eq!(a["features"], json!([]));
        // `docker` is not asked for sqlite.
        let a = answers(
            &m,
            &sets(&[
                ("slug", "abc"),
                ("database", "sqlite"),
                ("features", "blog,auth"),
            ]),
            None,
        )
        .unwrap();
        assert!(!a.contains_key("docker"));
        assert_eq!(a["features"], json!(["auth", "blog"]));
        for bad in [
            ("database", "oracle"),
            ("docker", "maybe"),
            ("features", "auth,nope"),
            ("slug", "ABC"),
            ("slug", "a\nb"),
            ("nope", "x"),
        ] {
            let mut s = sets(&[bad]);
            if bad.0 != "slug" {
                s.push(("slug".into(), "abc".into()));
            }
            assert!(answers(&m, &s, None).is_err(), "{bad:?}");
        }
        assert!(answers(&m, &sets(&[("slug", "a"), ("slug", "b")]), None).is_err());
    }

    #[test]
    fn prompts_take_numbers_defaults_and_retry() {
        let m = parse(GOOD).unwrap();
        // database: default; docker: n; features: 2; slug: bad then good.
        let mut input = std::io::Cursor::new("\nn\n2\nBAD\nok\n");
        let a = answers(&m, &[], Some(&mut input)).unwrap();
        assert_eq!(a["database"], json!("postgres"));
        assert_eq!(a["docker"], json!(false));
        assert_eq!(a["features"], json!(["blog"]));
        assert_eq!(a["slug"], json!("ok"));
        // Running out of input cancels instead of looping.
        let mut input = std::io::Cursor::new("");
        assert!(answers(&m, &[], Some(&mut input)).is_err());
    }

    #[test]
    fn when_matches_lists_and_any_of() {
        let a: BTreeMap<String, Value> =
            [("f".into(), json!(["a", "b"])), ("d".into(), json!("x"))].into();
        let w = |s: &str| -> When { toml::from_str(s).unwrap() };
        assert!(holds(Some(&w("f = \"b\"")), &a));
        assert!(!holds(Some(&w("f = \"c\"")), &a));
        assert!(holds(Some(&w("d = [\"y\", \"x\"]")), &a));
        assert!(!holds(Some(&w("missing = true")), &a));
    }

    #[test]
    fn filling_escapes_for_json_and_toml_only() {
        let vars: BTreeMap<String, String> = [("v".into(), "a\"b\\c".into())].into();
        assert_eq!(
            fill("p.json", r#"{"x": "{{v}}"}"#, &vars),
            r#"{"x": "a\"b\\c"}"#
        );
        assert_eq!(fill("c.toml", r#"x = "{{v}}""#, &vars), r#"x = "a\"b\\c""#);
        assert_eq!(
            fill("R.md", "{{v}} {{ v }} {{w}}", &vars),
            "a\"b\\c {{ v }} {{w}}"
        );
        assert_eq!(parses("p.json", r#"{"x": "a\"b"}"#), Some(true));
        assert_eq!(parses("x.md", ""), None);
    }
}
