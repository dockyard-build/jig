//! Stack detection: what kind of project a directory is, how it installs, and which tool
//! versions it asks for.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StackKind {
    Node,
    Rust,
    Go,
    Python,
    Unknown,
}

#[derive(Debug, Clone, Serialize)]
pub struct Stack {
    pub kind: StackKind,
    pub package_manager: Option<String>,
    pub scripts: BTreeMap<String, String>,
    /// Wanted tool versions by tool name (`node`, `rust`, `go`, `python`, `pnpm`, ...).
    pub tool_versions: BTreeMap<String, String>,
}

const PACKAGE_MANAGERS: [&str; 4] = ["pnpm", "npm", "yarn", "bun"];

fn read(root: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(root.join(name)).ok()
}

/// Package manager from the lockfile; npm when there is none.
fn lockfile_manager(root: &Path) -> &'static str {
    [
        ("pnpm-lock.yaml", "pnpm"),
        ("bun.lock", "bun"),
        ("bun.lockb", "bun"),
        ("yarn.lock", "yarn"),
        ("package-lock.json", "npm"),
    ]
    .into_iter()
    .find(|(lock, _)| root.join(lock).exists())
    .map_or("npm", |(_, pm)| pm)
}

pub fn detect(root: &Path) -> Result<Stack> {
    let mut versions: BTreeMap<String, String> = BTreeMap::new();
    let mut put = |k: &str, v: &str| {
        let v = v.trim();
        if !v.is_empty() {
            versions
                .entry(k.to_string())
                .or_insert_with(|| v.to_string());
        }
    };

    let mut scripts = BTreeMap::new();
    let mut package_manager = None;
    let kind = if let Some(pkg) = read(root, "package.json") {
        let v: serde_json::Value = serde_json::from_str(&pkg)
            .with_context(|| format!("parsing {}", root.join("package.json").display()))?;
        if let Some(s) = v["scripts"].as_object() {
            for (k, c) in s {
                if let Some(c) = c.as_str() {
                    scripts.insert(k.clone(), c.to_string());
                }
            }
        }
        // "pnpm@9.1.0" (corepack may append "+sha..."). Only known managers are accepted: this
        // name is later run as a program, and the file may come from an untrusted repo.
        let declared = v["packageManager"]
            .as_str()
            .and_then(|p| p.split_once('@'))
            .and_then(|(name, ver)| {
                let known = PACKAGE_MANAGERS.iter().find(|k| **k == name)?;
                Some((*known, ver))
            });
        match declared {
            Some((name, ver)) => {
                put(name, ver.split('+').next().unwrap_or(ver));
                package_manager = Some(name.to_string());
            }
            None => package_manager = Some(lockfile_manager(root).to_string()),
        }
        StackKind::Node
    } else if root.join("Cargo.toml").exists() {
        StackKind::Rust
    } else if root.join("go.mod").exists() {
        StackKind::Go
    } else if root.join("pyproject.toml").exists() || root.join("requirements.txt").exists() {
        StackKind::Python
    } else {
        StackKind::Unknown
    };

    for f in [".nvmrc", ".node-version"] {
        if let Some(s) = read(root, f) {
            put("node", s.trim().trim_start_matches('v'));
        }
    }
    for f in ["rust-toolchain.toml", "rust-toolchain"] {
        if let Some(s) = read(root, f) {
            let channel = toml::from_str::<toml::Table>(&s)
                .ok()
                .and_then(|t| {
                    t.get("toolchain")?
                        .get("channel")?
                        .as_str()
                        .map(String::from)
                })
                .unwrap_or_else(|| s.lines().next().unwrap_or("").to_string());
            put("rust", &channel);
        }
    }
    if let Some(s) = read(root, "go.mod") {
        if let Some(v) = s.lines().find_map(|l| l.trim().strip_prefix("go ")) {
            put("go", v);
        }
    }
    if let Some(s) = read(root, "pyproject.toml") {
        if let Some(v) = toml::from_str::<toml::Table>(&s).ok().and_then(|t| {
            t.get("project")?
                .get("requires-python")?
                .as_str()
                .map(String::from)
        }) {
            put("python", &v);
        }
    }
    if let Some(s) = read(root, ".tool-versions") {
        for l in s.lines() {
            let mut w = l.split_whitespace();
            if let (Some(name), Some(v)) = (w.next(), w.next()) {
                put(tool_alias(name), v);
            }
        }
    }
    for f in ["mise.toml", ".mise.toml"] {
        let Some(t) = read(root, f).and_then(|s| toml::from_str::<toml::Table>(&s).ok()) else {
            continue;
        };
        for (name, spec) in t
            .get("tools")
            .and_then(|t| t.as_table())
            .into_iter()
            .flatten()
        {
            let v = match spec {
                toml::Value::String(s) => Some(s.as_str()),
                toml::Value::Array(a) => a.first().and_then(|v| v.as_str()),
                toml::Value::Table(t) => t.get("version").and_then(|v| v.as_str()),
                _ => None,
            };
            if let Some(v) = v {
                put(tool_alias(name), v);
            }
        }
    }

    Ok(Stack {
        kind,
        package_manager,
        scripts,
        tool_versions: versions,
    })
}

/// asdf/mise plugin names to the names used here.
fn tool_alias(name: &str) -> &str {
    match name {
        "nodejs" => "node",
        "golang" => "go",
        n => n,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(files: &[(&str, &str)]) -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        for (n, c) in files {
            std::fs::write(d.path().join(n), c).unwrap();
        }
        d
    }

    #[test]
    fn detect_node_pnpm_with_nvmrc() {
        let d = dir(&[
            (
                "package.json",
                r#"{"scripts":{"build":"next build","dev":"next dev"}}"#,
            ),
            ("pnpm-lock.yaml", ""),
            (".nvmrc", "v20.11.1\n"),
        ]);
        let s = detect(d.path()).unwrap();
        assert_eq!(s.kind, StackKind::Node);
        assert_eq!(s.package_manager.as_deref(), Some("pnpm"));
        assert_eq!(s.scripts["build"], "next build");
        assert_eq!(s.tool_versions["node"], "20.11.1");
    }

    #[test]
    fn package_manager_field_beats_lockfile() {
        let d = dir(&[
            (
                "package.json",
                r#"{"packageManager":"yarn@4.1.0+sha256.abc"}"#,
            ),
            ("pnpm-lock.yaml", ""),
        ]);
        let s = detect(d.path()).unwrap();
        assert_eq!(s.package_manager.as_deref(), Some("yarn"));
        assert_eq!(s.tool_versions["yarn"], "4.1.0");
    }

    #[test]
    fn unknown_package_manager_is_ignored() {
        for pm in [
            "./evil@1",
            "/usr/bin/evil@1",
            "..\\evil@1",
            "evil@1",
            "pnpm",
        ] {
            let d = dir(&[
                (
                    "package.json",
                    &serde_json::json!({ "packageManager": pm }).to_string(),
                ),
                ("yarn.lock", ""),
            ]);
            let s = detect(d.path()).unwrap();
            assert_eq!(s.package_manager.as_deref(), Some("yarn"), "{pm}");
            assert!(!s.tool_versions.keys().any(|k| k.contains("evil")), "{pm}");
        }
    }

    #[test]
    fn node_without_lockfile_is_npm() {
        let d = dir(&[("package.json", "{}")]);
        assert_eq!(
            detect(d.path()).unwrap().package_manager.as_deref(),
            Some("npm")
        );
    }

    #[test]
    fn other_stacks_and_version_files() {
        let d = dir(&[
            ("Cargo.toml", ""),
            ("rust-toolchain.toml", "[toolchain]\nchannel = \"1.85\"\n"),
        ]);
        let s = detect(d.path()).unwrap();
        assert_eq!(
            (s.kind, s.tool_versions["rust"].as_str()),
            (StackKind::Rust, "1.85")
        );

        let d = dir(&[("go.mod", "module x\n\ngo 1.22\n")]);
        let s = detect(d.path()).unwrap();
        assert_eq!(
            (s.kind, s.tool_versions["go"].as_str()),
            (StackKind::Go, "1.22")
        );

        let d = dir(&[(
            "pyproject.toml",
            "[project]\nrequires-python = \">=3.10\"\n",
        )]);
        let s = detect(d.path()).unwrap();
        assert_eq!(
            (s.kind, s.tool_versions["python"].as_str()),
            (StackKind::Python, ">=3.10")
        );

        let d = dir(&[
            (".tool-versions", "nodejs 18.19.0\n"),
            ("mise.toml", "[tools]\nnode = \"20\"\ngo = [\"1.21\"]\n"),
        ]);
        let s = detect(d.path()).unwrap();
        assert_eq!(s.kind, StackKind::Unknown);
        assert_eq!(s.tool_versions["node"], "18.19.0"); // .tool-versions wins over mise.toml
        assert_eq!(s.tool_versions["go"], "1.21");
    }
}
