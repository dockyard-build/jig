pub fn run(key: &str, value: &str) {
    let config_path = dirs::config_dir()
        .unwrap()
        .join("thunk/config.toml");

    std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();

    let mut config = if config_path.exists() {
        std::fs::read_to_string(&config_path).unwrap()
    } else {
        String::new()
    };

    config.push_str(&format!("{} = \"{}\"\n", key, value));
    std::fs::write(&config_path, config).unwrap();

    println!("🔧 Config set: {} = {}", key, value);
}
