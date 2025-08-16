use std::fs::{create_dir_all, OpenOptions};
use std::io::Write;
use std::process::Command;
use chrono::Local;
use regex::Regex;

use ratatui::{
    prelude::*,
    widgets::{Block, Borders, Gauge, Paragraph},
};
use crossterm::{
    execute,
    terminal::{enable_raw_mode, disable_raw_mode},
};

#[cfg(target_os = "macos")]
fn spawn_graph_terminal(url: &str, interval: &str, samples: usize) {
    let script = format!(
        r#"tell application "Terminal"
    activate
    do script "thunk graph-perf {url} --interval {interval} --samples {samples}"
end tell"#,
        url = url,
        interval = interval,
        samples = samples
    );

    let _ = std::process::Command::new("osascript")
        .arg("-e")
        .arg(script)
        .spawn();
}

#[cfg(target_os = "linux")]
fn spawn_graph_terminal(url: &str, interval: &str, samples: usize) {
    let _ = std::process::Command::new("gnome-terminal")
        .args([
            "--",
            "bash",
            "-c",
            &format!("thunk graph-perf {} --interval {} --samples {}", url, interval, samples),
        ])
        .spawn();
}

#[cfg(target_os = "windows")]
fn spawn_graph_terminal(url: &str, interval: &str, samples: usize) {
    let _ = std::process::Command::new("cmd")
        .args([
            "/C",
            "start",
            "thunk",
            "graph-perf",
            url,
            "--interval",
            interval,
            "--samples",
            &samples.to_string(),
        ])
        .spawn();
}

pub fn run(
    url: &str,
    time: &str,
    threads: u32,
    connections: u32,
    output: &Option<String>,
    graph: bool,
    interval: &str,
    samples: usize,
) {
    if std::env::args().any(|arg| arg == "graph-perf") {
        return;
    }

    if graph {
        println!("📈 Launching live graph in a new terminal window...");
        spawn_graph_terminal(url, interval, samples);
        return;
    }
    
    println!("📊 Benchmarking: {}", url);
    println!("⚙️  Threads: {}, Connections: {}, Time: {}", threads, connections, time);

    let output_result = Command::new("wrk")
        .args([
            &format!("-t{}", threads),
            &format!("-c{}", connections),
            &format!("-d{}", time),
            url,
        ])
        .output()
        .expect("❌ Failed to run wrk");

    if !output_result.status.success() {
        eprintln!("❌ wrk exited with an error");
        std::process::exit(1);
    }

    let stdout = String::from_utf8_lossy(&output_result.stdout);
    println!("{}", stdout);

    // Save report
    let report_path = if let Some(path) = output {
        path.clone()
    } else {
        let timestamp = Local::now().format("%Y-%m-%d_%H-%M-%S").to_string();
        let dir = "./perf-reports";
        create_dir_all(dir).expect("❌ Failed to create report directory");
        format!("{}/{}.txt", dir, timestamp)
    };

    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .open(&report_path)
        .expect("❌ Failed to open report file");

    writeln!(file, "Performance test for: {}", url).unwrap();
    writeln!(file, "Threads: {}, Connections: {}, Time: {}", threads, connections, time).unwrap();
    writeln!(file, "\n{}", stdout).unwrap();

    println!("✅ Report saved: {}", report_path);

    // Try to parse and graph
    if let Some((rps, latency, transfer)) = parse_wrk_output(&stdout) {
        draw_terminal(rps, &latency, &transfer);
    }
}

fn parse_wrk_output(output: &str) -> Option<(f64, String, String)> {
    let re_requests = Regex::new(r"Requests/sec:\s+([\d\.]+)").ok()?;
    let re_latency = Regex::new(r"Latency\s+([\d\.]+\w+)").ok()?;
    let re_transfer = Regex::new(r"Transfer/sec:\s+([\d\.]+\w+)").ok()?;

    let requests = re_requests.captures(output)?.get(1)?.as_str().parse().ok()?;
    let latency = re_latency.captures(output)?.get(1)?.as_str().to_string();
    let transfer = re_transfer.captures(output)?.get(1)?.as_str().to_string();

    Some((requests, latency, transfer))
}

fn draw_terminal(requests_per_sec: f64, latency: &str, transfer: &str) {
    enable_raw_mode().unwrap();
    let mut stdout = std::io::stdout();
    execute!(stdout, crossterm::terminal::EnterAlternateScreen).unwrap();
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).unwrap();

    terminal.draw(|f| {
        let size = f.size();

        let block = Block::default().title("Thunk Performance").borders(Borders::ALL);
        f.render_widget(block, size);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .margin(2)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(3),
                Constraint::Length(3),
                Constraint::Min(0),
            ])
            .split(size);

        let gauge = Gauge::default()
            .block(Block::default().title("Requests/sec").borders(Borders::ALL))
            .gauge_style(Style::default().fg(Color::Green))
            .percent((requests_per_sec.min(5000.0) / 5000.0 * 100.0) as u16)
            .label(format!("{:.2} req/sec", requests_per_sec));
        f.render_widget(gauge, chunks[0]);

        let latency_display = Paragraph::new(format!("Latency: {}", latency));
        let transfer_display = Paragraph::new(format!("Transfer/sec: {}", transfer));
        f.render_widget(latency_display, chunks[1]);
        f.render_widget(transfer_display, chunks[2]);
    }).unwrap();

    std::thread::sleep(std::time::Duration::from_secs(4));
    disable_raw_mode().unwrap();
    execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen).unwrap();
}