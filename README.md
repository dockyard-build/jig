# Thunk CLI

A powerful terminal toolkit for developers to streamline their workflow. Thunk provides essential commands for project management, performance testing, and development tasks.

## Features

- **Project Management**: Clone repos, setup templates, clean projects
- **Performance Testing**: Load testing with real-time graphs and page analysis
- **Development Tools**: VS Code integration, deployment helpers
- **Configuration**: Global settings management

## Installation

```bash
# Install from source
cargo install --path .

# Or use make
make install
```

## Quick Start

```bash
# Clone and setup a project
thunk start https://github.com/user/repo

# Setup a new project from template
thunk setup nextjs my-app

# Performance testing
thunk test-perf https://example.com --time 30s --threads 8

# Clean project files
thunk clean
```

## Commands

| Command | Description |
|---------|-------------|
| `start <repo>` | Clone repo and install dependencies |
| `setup <stack> <dir>` | Setup new project from template |
| `test-perf <url>` | Load test with real-time graphs |
| `page-perf <url>` | Analyze page performance |
| `clean` | Remove build artifacts and cache |
| `deploy` | Deploy project (Vercel, etc.) |
| `open` | Open current directory in VS Code |
| `mkcd <dir>` | Create directory and suggest cd |
| `config <key> <value>` | Manage global settings |

## Development

```bash
# Build
make build

# Run with args
make run ARGS="help"

# Install globally
make install
```

## License

MIT
