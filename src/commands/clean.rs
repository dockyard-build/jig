use std::process::Command;

pub fn run() {
    println!("🧹 Cleaning up...");
    let _ = Command::new("rm").args(["-rf", "node_modules"]).status();
    let _ = Command::new("find")
        .args([".", "-name", ".DS_Store", "-delete"])
        .status();
    println!("✅ Done.");
}
