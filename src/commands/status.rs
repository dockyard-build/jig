use std::collections::BTreeMap;
use std::fmt::Write;

use anyhow::Result;
use serde_json::json;

use crate::git;
use crate::output::{Ctx, emit};
use crate::ui::Paint;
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
        let p = Paint::out();
        let name = branch.as_deref().unwrap_or("(detached HEAD)");
        let mut detail = vec![];
        if let Some(b) = &base {
            detail.push(format!("base {}", printable(b)));
        }
        if let Some((a, b)) = counts {
            detail.push(format!("{a} ahead, {b} behind"));
        }
        let mut s = format!("{}\n", p.title(&printable(name), &detail.join(" · ")));
        if changes.is_empty() {
            let _ = writeln!(s, "  {} clean", p.mark_ok());
            return s;
        }
        let mut by_area: BTreeMap<&str, Vec<&git::Change>> = BTreeMap::new();
        for c in &changes {
            by_area.entry(&c.area).or_default().push(c);
        }
        for (area, mut list) in by_area {
            list.sort_by_key(|c| (c.kind, c.path.as_str()));
            let _ = writeln!(s, "\n{}", p.heading(&printable(area)));
            for c in list {
                let star = if c.staged { p.ok("*") } else { " ".into() };
                let kind = p.dim(&format!("{:<10}", c.kind.label()));
                let _ = writeln!(s, "  {star}{kind} {}", printable(&c.path));
            }
        }
        s
    })
}
