pub fn run(dir: &str) {
    std::fs::create_dir_all(dir).unwrap();
    println!("📁 Created directory '{}'", dir);
    println!("➡️  Run: cd {}", dir);
}