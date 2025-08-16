use std::process::Command;

pub fn run() {
    println!("🚀 Deploying via Vercel...");
    Command::new("vercel")
        .status()
        .expect("failed to deploy");
}
