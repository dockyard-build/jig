//! Native HTTP load generator: N workers each keep one request in flight until the time is up.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use hdrhistogram::Histogram;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::prelude::*;
use ratatui::widgets::{Axis, Block, Chart, Dataset, GraphType, Paragraph};
use serde::Serialize;

use crate::output::{Ctx, emit};
use crate::ui::Paint;
use crate::util::{human_bytes, with_scheme, write_report};

#[derive(clap::Args)]
pub struct Options {
    /// URL to test (https:// is assumed if no scheme is given)
    pub url: String,
    /// How long to run, e.g. 10s, 1m
    #[arg(short, long, default_value = "10s", value_parser = crate::util::parse_duration)]
    pub duration: Duration,
    /// Number of concurrent connections
    #[arg(short, long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..))]
    pub connections: u32,
    /// Per-request timeout, e.g. 5s
    #[arg(long, default_value = "10s", value_parser = crate::util::parse_duration)]
    pub timeout: Duration,
    /// Show a live chart of RPS and latency (press q to stop early)
    #[arg(long)]
    pub live: bool,
    /// Alias for the global --json (kept from the old `test-perf`)
    #[arg(long, hide = true)]
    pub json: bool,
    /// Write a report to this file (JSON if it ends in .json, else text)
    #[arg(short, long)]
    pub output: Option<PathBuf>,
}

/// Latencies in microseconds, 1µs..60s at 3 significant figures.
fn histogram() -> Histogram<u64> {
    Histogram::new_with_bounds(1, 60_000_000, 3).expect("valid bounds")
}

struct Stats {
    total: Histogram<u64>,
    statuses: BTreeMap<u16, u64>,
    errors: BTreeMap<&'static str, u64>,
    bytes: u64,
    /// Reset every second by the live view.
    window: Histogram<u64>,
}

impl Stats {
    fn new() -> Self {
        Self {
            total: histogram(),
            statuses: BTreeMap::new(),
            errors: BTreeMap::new(),
            bytes: 0,
            window: histogram(),
        }
    }
}

#[derive(Serialize)]
struct Summary {
    url: String,
    duration_secs: f64,
    connections: u32,
    requests: u64,
    errors: u64,
    requests_per_sec: f64,
    bytes: u64,
    bytes_per_sec: f64,
    latency_ms: Latency,
    status_codes: BTreeMap<u16, u64>,
    error_kinds: BTreeMap<&'static str, u64>,
}

#[derive(Serialize)]
struct Latency {
    mean: f64,
    p50: f64,
    p90: f64,
    p99: f64,
    max: f64,
}

pub fn run(ctx: &Ctx, opts: Options) -> Result<()> {
    let url = with_scheme(&opts.url);
    reqwest::Url::parse(&url).with_context(|| format!("invalid URL `{url}`"))?;
    let client = reqwest::Client::builder()
        .timeout(opts.timeout)
        .pool_max_idle_per_host(opts.connections as usize)
        .build()?;

    let rt = tokio::runtime::Runtime::new()?;
    let stats = Arc::new(Mutex::new(Stats::new()));
    let stop = Arc::new(AtomicBool::new(false));

    eprintln!(
        "{}",
        Paint::err().dim(&format!(
            "Testing {url} with {} connections for {:?}",
            opts.connections, opts.duration
        ))
    );
    let start = Instant::now();
    let workers: Vec<_> = (0..opts.connections)
        .map(|_| {
            rt.spawn(worker(
                client.clone(),
                url.clone(),
                stats.clone(),
                stop.clone(),
            ))
        })
        .collect();

    if opts.live {
        live_view(&stats, start, opts.duration)?;
    } else {
        rt.block_on(async {
            tokio::select! {
                _ = tokio::time::sleep(opts.duration) => {}
                _ = tokio::signal::ctrl_c() => eprintln!("{}", Paint::err().dim("Interrupted, stopping early")),
            }
        });
    }
    stop.store(true, Ordering::Relaxed);
    let elapsed = start.elapsed();
    rt.block_on(async {
        for w in workers {
            let _ = w.await;
        }
    });

    let stats = stats.lock().unwrap();
    let summary = summarize(&url, &opts, &stats, elapsed);
    // The saved report stays plain text; only the terminal copy is styled.
    let text = render(Paint(false), &summary);
    // Fail before emitting so --json stdout is exactly one document (the summary or the error).
    if summary.requests == 0 {
        bail!("no responses received");
    }
    if let Some(path) = &opts.output {
        write_report(path, &text, &summary)?;
    }
    emit(ctx, &summary, || render(Paint::out(), &summary))
}

async fn worker(
    client: reqwest::Client,
    url: String,
    stats: Arc<Mutex<Stats>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Relaxed) {
        let t = Instant::now();
        let result = match client.get(&url).send().await {
            Ok(resp) => {
                let status = resp.status().as_u16();
                resp.bytes().await.map(|b| (status, b.len() as u64))
            }
            Err(e) => Err(e),
        };
        let micros = t.elapsed().as_micros().clamp(1, 60_000_000) as u64;
        // Limit: one global lock per request; per-worker stats merged at the end if this ever bottlenecks.
        let failed = {
            let mut s = stats.lock().unwrap();
            match result {
                Ok((status, len)) => {
                    s.total.saturating_record(micros);
                    s.window.saturating_record(micros);
                    *s.statuses.entry(status).or_default() += 1;
                    s.bytes += len;
                    false
                }
                Err(e) => {
                    let kind = if e.is_timeout() {
                        "timeout"
                    } else if e.is_connect() {
                        "connect"
                    } else if e.is_body() || e.is_decode() {
                        "body"
                    } else {
                        "other"
                    };
                    *s.errors.entry(kind).or_default() += 1;
                    true
                }
            }
        };
        if failed {
            // Don't spin when the target is down.
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn summarize(url: &str, opts: &Options, s: &Stats, elapsed: Duration) -> Summary {
    let secs = elapsed.as_secs_f64().max(f64::EPSILON);
    let ms = |us: u64| us as f64 / 1000.0;
    let h = &s.total;
    Summary {
        url: url.to_string(),
        duration_secs: secs,
        connections: opts.connections,
        requests: h.len(),
        errors: s.errors.values().sum(),
        requests_per_sec: h.len() as f64 / secs,
        bytes: s.bytes,
        bytes_per_sec: s.bytes as f64 / secs,
        latency_ms: Latency {
            mean: h.mean() / 1000.0,
            p50: ms(h.value_at_quantile(0.5)),
            p90: ms(h.value_at_quantile(0.9)),
            p99: ms(h.value_at_quantile(0.99)),
            max: ms(h.max()),
        },
        status_codes: s.statuses.clone(),
        error_kinds: s.errors.clone(),
    }
}

fn render(p: Paint, s: &Summary) -> String {
    let l = &s.latency_ms;
    let codes: Vec<_> = s
        .status_codes
        .iter()
        .map(|(c, n)| format!("{c}: {n}"))
        .collect();
    let mut rows = vec![
        (
            "duration",
            format!("{:.1}s, {} connections", s.duration_secs, s.connections),
        ),
        (
            "requests",
            format!(
                "{} ({:.1}/s), {} errors",
                s.requests, s.requests_per_sec, s.errors
            ),
        ),
        (
            "transfer",
            format!(
                "{} ({}/s, body bytes)",
                human_bytes(s.bytes as f64),
                human_bytes(s.bytes_per_sec)
            ),
        ),
        (
            "latency",
            format!(
                "mean {:.2}  p50 {:.2}  p90 {:.2}  p99 {:.2}  max {:.2} ms",
                l.mean, l.p50, l.p90, l.p99, l.max
            ),
        ),
        (
            "status",
            if codes.is_empty() {
                "-".into()
            } else {
                codes.join(", ")
            },
        ),
    ];
    if !s.error_kinds.is_empty() {
        let kinds: Vec<_> = s
            .error_kinds
            .iter()
            .map(|(k, n)| format!("{k}: {n}"))
            .collect();
        rows.push(("errors", kinds.join(", ")));
    }
    let mut out = format!("{}\n", p.title("load test", &s.url));
    for (label, value) in rows {
        let value = if label == "errors" {
            p.bad(&value)
        } else {
            value
        };
        let _ = writeln!(out, "  {}", p.row(label, 8, &value));
    }
    out
}

/// In-process chart of RPS and latency, sampled each second. Returns when time is up or on q/Esc/Ctrl-C.
fn live_view(stats: &Mutex<Stats>, start: Instant, duration: Duration) -> Result<()> {
    // ratatui::try_init enables raw mode + alternate screen and installs a panic hook that restores
    // the terminal; restore() below covers every normal and error return.
    let mut terminal =
        ratatui::try_init().context("starting the live view (is this a terminal?)")?;
    let result = live_loop(&mut terminal, stats, start, duration);
    ratatui::restore();
    result
}

fn live_loop(
    terminal: &mut ratatui::DefaultTerminal,
    stats: &Mutex<Stats>,
    start: Instant,
    duration: Duration,
) -> Result<()> {
    let color = std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let style = |c: Color| {
        if color {
            Style::default().fg(c)
        } else {
            Style::default()
        }
    };
    let (mut rps, mut p50, mut p99) = (Vec::new(), Vec::new(), Vec::new());
    let mut next_tick = start + Duration::from_secs(1);

    loop {
        let now = Instant::now();
        if now >= start + duration {
            return Ok(());
        }
        if now >= next_tick {
            let mut s = stats.lock().unwrap();
            let t = (next_tick - start).as_secs_f64();
            rps.push((t, s.window.len() as f64));
            let (a, b) = if s.window.is_empty() {
                (0.0, 0.0)
            } else {
                (
                    s.window.value_at_quantile(0.5) as f64 / 1000.0,
                    s.window.value_at_quantile(0.99) as f64 / 1000.0,
                )
            };
            p50.push((t, a));
            p99.push((t, b));
            s.window.reset();
            next_tick += Duration::from_secs(1);
        }

        let (requests, errors) = {
            let s = stats.lock().unwrap();
            (s.total.len(), s.errors.values().sum::<u64>())
        };
        let x_max = duration.as_secs_f64().max(1.0);
        let y_max =
            |data: &[(f64, f64)]| data.iter().map(|p| p.1).fold(0.0, f64::max).max(1.0) * 1.1;
        let x_axis = || {
            Axis::default()
                .title("s")
                .bounds([0.0, x_max])
                .labels(["0".to_string(), format!("{x_max:.0}")])
        };
        let rps_max = y_max(&rps);
        let lat_max = y_max(&p99);

        terminal.draw(|f| {
            let [header, top, bottom] = Layout::vertical([
                Constraint::Length(1),
                Constraint::Percentage(50),
                Constraint::Fill(1),
            ])
            .areas(f.area());
            f.render_widget(
                Paragraph::new(format!(
                    "{:.0}s / {:.0}s   requests {requests}   errors {errors}   (q to stop)",
                    start.elapsed().as_secs_f64(),
                    x_max
                )),
                header,
            );
            let rps_chart = Chart::new(vec![
                Dataset::default()
                    .name("req/s")
                    .graph_type(GraphType::Line)
                    .style(style(Color::Cyan))
                    .data(&rps),
            ])
            .block(Block::bordered().title("Requests/sec"))
            .x_axis(x_axis())
            .y_axis(
                Axis::default()
                    .bounds([0.0, rps_max])
                    .labels(["0".to_string(), format!("{rps_max:.0}")]),
            );
            f.render_widget(rps_chart, top);
            let lat_chart = Chart::new(vec![
                Dataset::default()
                    .name("p50")
                    .graph_type(GraphType::Line)
                    .style(style(Color::Green))
                    .data(&p50),
                Dataset::default()
                    .name("p99")
                    .graph_type(GraphType::Line)
                    .style(style(Color::Yellow))
                    .data(&p99),
            ])
            .block(Block::bordered().title("Latency (ms)"))
            .x_axis(x_axis())
            .y_axis(
                Axis::default()
                    .bounds([0.0, lat_max])
                    .labels(["0".to_string(), format!("{lat_max:.1}")]),
            );
            f.render_widget(lat_chart, bottom);
        })?;

        if event::poll(Duration::from_millis(200))?
            && let Event::Key(k) = event::read()?
            && k.kind == KeyEventKind::Press
            && (matches!(k.code, KeyCode::Char('q') | KeyCode::Esc)
                || (k.code == KeyCode::Char('c') && k.modifiers.contains(KeyModifiers::CONTROL)))
        {
            return Ok(());
        }
    }
}
