use std::process::Command;
use std::time::Duration;
use std::thread::sleep;
use std::fs::{create_dir_all, File};
use std::io::{Write, BufWriter};

use regex::Regex;
use ratatui::prelude::*;
use ratatui::widgets::{Axis, Block, Borders, Chart, Dataset, GraphType};
use crossterm::{execute, terminal::{enable_raw_mode, disable_raw_mode}};
use chrono::Local;

pub fn run(url: &str, interval: &str, samples: usize) {
    let duration = humantime::parse_duration(interval).unwrap_or(Duration::from_secs(2));
    let mut data = vec![];

    enable_raw_mode().unwrap();
    let mut stdout = std::io::stdout();
    execute!(stdout, crossterm::terminal::EnterAlternateScreen).unwrap();
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend).unwrap();

    for i in 0..samples {
        let output = Command::new("wrk")
            .args(["-t2", "-c50", &format!("-d{}", interval), url])
            .output()
            .expect("❌ Failed to run wrk");

        let stdout = String::from_utf8_lossy(&output.stdout);
        if let Some(rps) = parse_requests_per_sec(&stdout) {
            data.push((i as f64, rps));
        } else {
            data.push((i as f64, 0.0));
        }

        terminal.draw(|f| {
            let size = f.size();
            let block = Block::default().title("Live Performance").borders(Borders::ALL);
            f.render_widget(block, size);

            let chart = Chart::new(vec![Dataset::default()
                .name("Requests/sec")
                .marker(symbols::Marker::Dot)
                .style(Style::default().fg(Color::Cyan))
                .data(&data)])
                .block(Block::default().title("Requests/sec over time").borders(Borders::ALL))
                .x_axis(Axis::default().title("Sample").bounds([0.0, samples as f64]))
                .y_axis(Axis::default().title("RPS").bounds([0.0, 5000.0]));

            f.render_widget(chart, size);
        }).unwrap();

        sleep(Duration::from_millis(500));
    }

    disable_raw_mode().unwrap();
    execute!(std::io::stdout(), crossterm::terminal::LeaveAlternateScreen).unwrap();

    // Optionally save results
    let timestamp = Local::now().format("%Y-%m-%d_%H-%M-%S");
    let path = format!("./perf-reports/live_graph_{}.csv", timestamp);
    create_dir_all("./perf-reports").unwrap();
    let file = File::create(path).unwrap();
    let mut writer = BufWriter::new(file);
    use std::io::Write; // Import Write trait here for writeln! to work
    for (x, y) in data {
        writeln!(writer, "{x},{y}").unwrap();
    }
}

fn parse_requests_per_sec(output: &str) -> Option<f64> {
    let re = Regex::new(r"Requests/sec:\s+([\d\.]+)").ok()?;
    let cap = re.captures(output)?;
    cap.get(1)?.as_str().parse().ok()
}