use std::collections::HashMap;
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{Context, Result, anyhow};
use headless_chrome::{Browser, LaunchOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::output::{Ctx, emit};
use crate::ui::Paint;
use crate::util::{human_bytes, with_scheme, write_report};

/// Runs in the page after navigation: waits for `load`, gives buffered observers a moment, then
/// returns navigation timing, LCP, CLS and the resource list as a JSON string.
const COLLECT_JS: &str = r#"
(async () => {
  if (document.readyState !== 'complete') {
    await new Promise(r => addEventListener('load', r, { once: true }));
  }
  const observe = type => new Promise(resolve => {
    const out = [];
    try {
      const po = new PerformanceObserver(list => out.push(...list.getEntries()));
      po.observe({ type, buffered: true });
      setTimeout(() => { po.disconnect(); resolve(out); }, 1000);
    } catch (e) { resolve(out); }
  });
  const [lcp, shifts] = await Promise.all([observe('largest-contentful-paint'), observe('layout-shift')]);
  const nav = performance.getEntriesByType('navigation')[0];
  const entry = (r, type) => ({
    name: String(r.name),
    initiatorType: type || String(r.initiatorType),
    transferSize: Number(r.transferSize || 0),
    encodedBodySize: Number(r.encodedBodySize || 0),
  });
  return JSON.stringify({
    url: location.href,
    ttfbMs: nav ? nav.responseStart : null,
    domContentLoadedMs: nav ? nav.domContentLoadedEventEnd : null,
    loadMs: nav ? nav.loadEventEnd : null,
    lcpMs: lcp.length ? lcp[lcp.length - 1].startTime : null,
    cls: shifts.filter(s => !s.hadRecentInput).reduce((a, s) => a + s.value, 0),
    resources: (nav ? [entry(nav, 'document')] : []).concat(
      performance.getEntriesByType('resource').map(r => entry(r))),
  });
})()
"#;

#[derive(Deserialize)]
struct Raw {
    url: String,
    #[serde(rename = "ttfbMs")]
    ttfb_ms: Option<f64>,
    #[serde(rename = "domContentLoadedMs")]
    dom_content_loaded_ms: Option<f64>,
    #[serde(rename = "loadMs")]
    load_ms: Option<f64>,
    #[serde(rename = "lcpMs")]
    lcp_ms: Option<f64>,
    cls: f64,
    resources: Vec<ResourceEntry>,
}

#[derive(Serialize, Deserialize)]
struct ResourceEntry {
    name: String,
    #[serde(rename(deserialize = "initiatorType"))]
    initiator_type: String,
    #[serde(rename(deserialize = "transferSize"))]
    transfer_size: u64,
    #[serde(rename(deserialize = "encodedBodySize"))]
    encoded_body_size: u64,
    /// Bytes counted in totals: transfer size, else encoded body size (cached), else 0.
    #[serde(skip_deserializing)]
    size: u64,
    /// "network", "cache" (transferSize 0 but body size known) or "unknown"
    /// (cross-origin without Timing-Allow-Origin reports 0 for both).
    #[serde(skip_deserializing)]
    size_source: &'static str,
}

#[derive(Serialize)]
struct Report {
    url: String,
    ttfb_ms: Option<f64>,
    dom_content_loaded_ms: Option<f64>,
    load_ms: Option<f64>,
    lcp_ms: Option<f64>,
    cls: f64,
    total_bytes: u64,
    image_bytes: u64,
    request_count: usize,
    unknown_size_count: usize,
    bytes_by_type: Vec<(String, u64)>,
    resources: Vec<ResourceEntry>,
}

#[derive(clap::Args)]
pub struct Options {
    /// URL to analyze (https:// is assumed if no scheme is given)
    pub url: String,
    /// Path to a Chrome/Chromium binary (default: auto-detect)
    #[arg(long)]
    pub chrome: Option<PathBuf>,
    /// Alias for the global --json (kept from the old `page-perf`)
    #[arg(long, hide = true)]
    pub json: bool,
    /// Write a report to this file (JSON if it ends in .json, else text)
    #[arg(long)]
    pub save: Option<PathBuf>,
}

pub fn run(ctx: &Ctx, o: Options) -> Result<()> {
    let (chrome, save) = (o.chrome, o.save);
    let url = with_scheme(&o.url);
    eprintln!(
        "{}",
        Paint::err().dim(&format!("Loading {url} in headless Chrome..."))
    );

    let launch = LaunchOptions::default_builder()
        .path(chrome)
        .build()
        .map_err(|e| anyhow!("{e}"))?;
    let browser = Browser::new(launch)
        .context("couldn't launch Chrome; install Chrome/Chromium or pass --chrome <path>")?;
    let tab = browser.new_tab()?;
    tab.navigate_to(&url)?
        .wait_until_navigated()
        .with_context(|| format!("loading {url}"))?;
    let value = tab
        .evaluate(COLLECT_JS, true)?
        .value
        .context("page returned no metrics")?;
    let Value::String(raw) = value else {
        return Err(anyhow!("unexpected metrics value: {value}"));
    };
    let raw: Raw = serde_json::from_str(&raw).context("parsing page metrics")?;

    let report = build(raw);
    emit(ctx, &report, || render(Paint::out(), &report))?;
    if let Some(path) = save {
        // The saved report stays plain text.
        write_report(&path, &render(Paint(false), &report), &report)?;
    }
    Ok(())
}

fn build(raw: Raw) -> Report {
    let mut resources = raw.resources;
    for r in &mut resources {
        (r.size, r.size_source) = match (r.transfer_size, r.encoded_body_size) {
            (t, _) if t > 0 => (t, "network"),
            (_, e) if e > 0 => (e, "cache"),
            _ => (0, "unknown"),
        };
    }
    let mut by_type: HashMap<&str, u64> = HashMap::new();
    for r in &resources {
        *by_type.entry(&r.initiator_type).or_default() += r.size;
    }
    let mut bytes_by_type: Vec<(String, u64)> = by_type
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    bytes_by_type.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));

    Report {
        url: raw.url,
        ttfb_ms: raw.ttfb_ms,
        dom_content_loaded_ms: raw.dom_content_loaded_ms,
        load_ms: raw.load_ms,
        lcp_ms: raw.lcp_ms,
        cls: raw.cls,
        total_bytes: resources.iter().map(|r| r.size).sum(),
        image_bytes: images(&resources).map(|r| r.size).sum(),
        request_count: resources.len(),
        unknown_size_count: resources
            .iter()
            .filter(|r| r.size_source == "unknown")
            .count(),
        bytes_by_type,
        resources,
    }
}

fn images(resources: &[ResourceEntry]) -> impl Iterator<Item = &ResourceEntry> {
    resources.iter().filter(|r| r.initiator_type == "img")
}

/// Web Vitals "good / needs improvement / poor" bands.
fn rate(v: f64, good: f64, poor: f64) -> &'static str {
    if v <= good {
        "good"
    } else if v <= poor {
        "needs improvement"
    } else {
        "poor"
    }
}

/// A verdict word coloured by how good it is.
fn verdict(p: Paint, word: &str) -> String {
    match word {
        "good" | "excellent" | "reasonable" => p.ok(word),
        "needs improvement" => p.warn(word),
        "poor" | "heavy" | "too large" => p.bad(word),
        _ => word.to_string(),
    }
}

fn render(p: Paint, r: &Report) -> String {
    let mut out = format!("{}\n", p.title("page", &r.url));
    let ms = |v: Option<f64>| v.map_or("n/a".to_string(), |v| format!("{v:.0} ms"));
    // A row: label, right-aligned value, optional verdict.
    let row = |label: &str, value: String, word: &str| {
        let line = format!("{value:>10}  {}", verdict(p, word));
        format!("    {}\n", p.row(label, 16, line.trim_end()))
    };

    let _ = writeln!(out, "\n  {}", p.heading("Timing"));
    out += &row(
        "TTFB",
        ms(r.ttfb_ms),
        r.ttfb_ms.map_or("", |v| rate(v, 800.0, 1800.0)),
    );
    out += &row("DOMContentLoaded", ms(r.dom_content_loaded_ms), "");
    out += &row("Load", ms(r.load_ms), "");
    out += &row(
        "LCP",
        ms(r.lcp_ms),
        r.lcp_ms.map_or("", |v| rate(v, 2500.0, 4000.0)),
    );
    out += &row("CLS", format!("{:.3}", r.cls), rate(r.cls, 0.1, 0.25));

    let _ = writeln!(out, "\n  {}", p.heading("Weight"));
    out += &row("Requests", r.request_count.to_string(), "");
    let weight = if r.total_bytes < 800_000 {
        "excellent"
    } else if r.total_bytes < 1_400_000 {
        "good"
    } else {
        "heavy"
    };
    out += &row("Total", human_bytes(r.total_bytes as f64), weight);
    out += &row("Images", human_bytes(r.image_bytes as f64), "");
    if let Some(img) = images(&r.resources).max_by_key(|i| i.size) {
        let word = if img.size < 100_000 {
            "reasonable"
        } else {
            "too large"
        };
        let line = format!(
            "{:>10}  {}  {}",
            human_bytes(img.size as f64),
            verdict(p, word),
            img.name
        );
        let _ = writeln!(out, "    {}", p.row("Largest image", 16, &line));
    }
    if r.unknown_size_count > 0 {
        let _ = writeln!(
            out,
            "    {}",
            p.dim(&format!(
                "({} cross-origin resource(s) report no size without Timing-Allow-Origin; not counted)",
                r.unknown_size_count
            ))
        );
    }

    let _ = writeln!(out, "\n  {}", p.heading("By type"));
    for (t, size) in &r.bytes_by_type {
        let share = if r.total_bytes == 0 {
            0.0
        } else {
            *size as f64 / r.total_bytes as f64
        };
        let bar = "#".repeat((share * 30.0).round() as usize);
        let _ = writeln!(
            out,
            "    {}  {:>10}  {}",
            p.dim(&format!("{t:<16}")),
            human_bytes(*size as f64),
            p.accent(&bar)
        );
    }
    out
}
