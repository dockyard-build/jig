//! The look every human-readable screen shares: one accent colour, dim labels, status marks.
//! Colour only on a terminal and never with `NO_COLOR`; `--json` output never passes through here.

use std::io::IsTerminal;

/// Accent (teal), shared by the logo, group names and headings.
const ACCENT: &str = "38;5;43";

/// Colour for stdout: a terminal and no `NO_COLOR`.
pub fn stdout_color() -> bool {
    std::io::stdout().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Colour for stderr: a terminal and no `NO_COLOR`.
pub fn stderr_color() -> bool {
    std::io::stderr().is_terminal() && std::env::var_os("NO_COLOR").is_none()
}

/// Styles text when colour is on, passes it through untouched when off.
#[derive(Clone, Copy)]
pub struct Paint(pub bool);

impl Paint {
    pub fn out() -> Paint {
        Paint(stdout_color())
    }
    pub fn err() -> Paint {
        Paint(stderr_color())
    }
    fn wrap(self, code: &str, s: &str) -> String {
        if self.0 {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn accent(self, s: &str) -> String {
        self.wrap(ACCENT, s)
    }
    pub fn dim(self, s: &str) -> String {
        self.wrap("2", s)
    }
    pub fn bold(self, s: &str) -> String {
        self.wrap("1", s)
    }
    pub fn ok(self, s: &str) -> String {
        self.wrap("32", s)
    }
    pub fn warn(self, s: &str) -> String {
        self.wrap("33", s)
    }
    pub fn bad(self, s: &str) -> String {
        self.wrap("31", s)
    }
    /// A screen's title line: bold title, dim detail.
    pub fn title(self, title: &str, detail: &str) -> String {
        if detail.is_empty() {
            self.bold(title)
        } else {
            format!("{}  {}", self.bold(title), self.dim(detail))
        }
    }
    /// A section heading inside a screen, in the accent colour.
    pub fn heading(self, s: &str) -> String {
        self.accent(s)
    }
    /// `label  value` with the label dim and padded to `width`.
    pub fn row(self, label: &str, width: usize, value: &str) -> String {
        format!("{}  {value}", self.dim(&format!("{label:<width$}")))
    }
    /// ✓ in green.
    pub fn mark_ok(self) -> String {
        self.ok("✓")
    }
    /// ! in yellow.
    pub fn mark_warn(self) -> String {
        self.warn("!")
    }
    /// ✗ in red.
    pub fn mark_bad(self) -> String {
        self.bad("✗")
    }
    /// `Next: <cmd>` with the label dim.
    pub fn next(self, cmd: &str) -> String {
        format!("{} {cmd}", self.dim("Next:"))
    }
}

/// Columns padded to their widest cell, two spaces apart, header dim. Widths ignore colour codes.
pub fn table(p: Paint, header: &[&str], rows: &[Vec<String>]) -> String {
    let n = header.len();
    let mut w: Vec<usize> = header.iter().map(|h| visible_len(h)).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate().take(n) {
            w[i] = w[i].max(visible_len(c));
        }
    }
    let line = |cells: Vec<String>| {
        let mut s = String::new();
        for (i, c) in cells.iter().enumerate() {
            s += c;
            if i + 1 < cells.len() {
                s += &" ".repeat(w[i] - visible_len(c) + 2);
            }
        }
        s.trim_end().to_string()
    };
    let mut out = vec![line(header.iter().map(|h| p.dim(h)).collect())];
    out.extend(rows.iter().map(|r| line(r.clone())));
    out.join("\n")
}

/// Every line of `s` indented two spaces (blank lines stay blank).
pub fn indent(s: &str) -> String {
    s.lines()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("  {l}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Characters a terminal shows: escape sequences don't count.
pub fn visible_len(s: &str) -> usize {
    let mut n = 0;
    let mut esc = false;
    for c in s.chars() {
        match (esc, c) {
            (false, '\x1b') => esc = true,
            (true, 'm') => esc = false,
            (true, _) => {}
            _ => n += 1,
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_when_off_and_tables_align_through_colour() {
        let off = Paint(false);
        assert_eq!(off.accent("x"), "x");
        assert_eq!(Paint(true).dim("x"), "\x1b[2mx\x1b[0m");
        let on = Paint(true);
        let t = table(
            on,
            &["name", "state"],
            &[
                vec![on.ok("a"), "up".into()],
                vec!["bbb".into(), "down".into()],
            ],
        );
        let lines: Vec<&str> = t.lines().collect();
        // "name" is the widest in column one, so column two starts at 4 + 2.
        let col = |l: &str, w: &str| l.find(w).map(|i| visible_len(&l[..i]));
        assert_eq!(col(lines[1], "up"), Some(6));
        assert_eq!(col(lines[2], "down"), Some(6));
    }
}
