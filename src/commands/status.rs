use std::collections::BTreeMap;
use std::fmt::Write;

use anyhow::Result;
use serde_json::json;

use crate::git;
use crate::output::{Ctx, emit};
use crate::util::printable;

pub fn run(ctx: &Ctx) -> Result<()> {
    let root = git::repo_root(&std::env::current_dir()?)?;
    let branch = git::current_branch(&root)?;
    let base = git::base_branch(&root).ok();
    let counts = match &branch {
        Some(b) => match git::upstream(&root, b) {
            Some(up) => git::ahead_behind(&root, b, &up)?,
            None => None,
        },
        None => None,
    };
    let changes = git::changes(&root)?;

    let doc = json!({
        "branch": branch,
        "base": base,
        "ahead": counts.map(|c| c.0),
        "behind": counts.map(|c| c.1),
        "changes": changes,
    });
    emit(ctx, &doc, || {
        let mut s = String::new();
        let name = branch.as_deref().unwrap_or("(detached HEAD)");
        let _ = write!(s, "{}", printable(name));
        if let Some(b) = &base {
            let _ = write!(s, " (base {b})");
        }
        if let Some((a, b)) = counts {
            let _ = write!(s, ", ahead {a}, behind {b}");
        }
        s.push('\n');
        if changes.is_empty() {
            s.push_str("clean\n");
            return s;
        }
        let mut by_area: BTreeMap<&str, Vec<&git::Change>> = BTreeMap::new();
        for c in &changes {
            by_area.entry(&c.area).or_default().push(c);
        }
        for (area, mut list) in by_area {
            list.sort_by_key(|c| (c.kind, c.path.as_str()));
            let _ = writeln!(s, "{}", printable(area));
            for c in list {
                let star = if c.staged { "*" } else { " " };
                let _ = writeln!(s, "  {star}{:<10} {}", c.kind.label(), printable(&c.path));
            }
        }
        s
    })
}
