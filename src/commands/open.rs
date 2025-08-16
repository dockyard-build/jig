use std::process::Command;

pub fn run() {
    Command::new("code")
        .arg(".")
        .status()
        .expect("failed to open in VS Code");
}
