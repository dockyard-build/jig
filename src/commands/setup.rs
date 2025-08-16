use std::process::Command;

pub fn run(stack: &str, dir: &str) {
    println!("🧱 Setting up a '{}' project at '{}'", stack, dir);

    std::fs::create_dir_all(dir).unwrap();
    std::env::set_current_dir(dir).unwrap();

    match stack.as_ref() {
        "nextjs" => {
            Command::new("pnpm")
                .args(["create", "next-app@latest", "."])
                .status()
                .expect("failed to create Next.js app");
        }
        "rust-api" => {
            Command::new("cargo")
                .args(["init", "--bin"])
                .status()
                .expect("failed to init Rust project");
        }
        "cli" => {
            Command::new("cargo")
                .args(["new", "--bin", "."])
                .status()
                .expect("failed to create CLI project");
        }
        _ => {
            eprintln!("❌ Unknown stack: {}", stack);
        }
    }
}