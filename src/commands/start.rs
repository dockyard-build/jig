use std::process::Command;

pub fn run(repo: &str) {
    println!("🐑 Cloning {}...", repo);
    Command::new("git")
        .args(["clone", repo])
        .status()
        .expect("failed to git clone");

    let name = repo.split('/').last().unwrap().replace(".git", "");
    println!("📂 Entering {}", name);
    std::env::set_current_dir(&name).unwrap();

    println!("📦 Installing dependencies with pnpm...");
    Command::new("pnpm")
        .arg("i")
        .status()
        .expect("failed to install dependencies");
}