# Makefile for Jig CLI

BINARY_NAME = jig
CRATE_NAME = jig-cli
CARGO_BIN_PATH = ~/.cargo/bin/$(BINARY_NAME)

.PHONY: build release install uninstall run clean rebuild win mac version

# Build in debug mode
build:
	cargo build

# Build in release mode (optimized)
release:
	cargo build --release

# Install globally
install:
	cargo install --path .

# Uninstall globally
uninstall:
	cargo uninstall $(CRATE_NAME)

# Run with CLI args like: make run ARGS="help"
run:
	cargo run -- $(ARGS)

# Clean target dir
clean:
	cargo clean

# Clean and build
rebuild: clean build

# Show version from Cargo.toml
version:
	@grep '^version' Cargo.toml | head -n 1

# Windows install (PowerShell-style path)
win:
	cargo install --path . --root "$(USERPROFILE)\.cargo"

# macOS/Linux install (default path)
mac:
	cargo install --path . --root ~/.cargo