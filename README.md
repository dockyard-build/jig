# Jig CLI

A powerful terminal toolkit for developers to streamline their workflow. Jig provides essential commands for project management, performance testing, and development tasks.

## Features

- **Projects**: clone and install (`clone`), scaffold (`start`), clean build artifacts (`clean`)
- **Performance**: built-in HTTP load tester with a live chart (`perf load`), Web Vitals and page weight via headless Chrome (`perf page`)
- **Workflow**: open in your editor, deploy to Vercel or Netlify, shell integration that cds for you
- **Config**: TOML settings, global plus per-project `jig.toml`

## Installation

```bash
cargo install --path .   # or: make install
```

Then add the shell integration so `mkcd`, `clone` and `start` can cd into the new directory:

```bash
eval "$(jig init zsh)"     # ~/.zshrc
eval "$(jig init bash)"    # ~/.bashrc
jig init fish | source     # ~/.config/fish/config.fish
```

## Quick Start

```bash
jig clone https://github.com/user/repo     # clone, install deps (pnpm/yarn/bun/npm from the lockfile), cd in
jig start nextjs my-app                    # scaffold and cd in
jig perf load https://example.com -d 30s -c 100 --live
jig perf page example.com --json
jig clean --dry-run
```

## Commands

| Command | Description |
|---------|-------------|
| `init <zsh\|bash\|fish>` | Print the shell wrapper that lets jig cd your shell |
| `mkcd <dir>` | Create a directory and cd into it |
| `clone <repo> [dir] [--no-install]` | Clone a repo, install dependencies with the lockfile's package manager, cd in |
| `start <nextjs\|rust\|rust-lib> <dir> [--force]` | Scaffold a project (refuses a non-empty dir without `--force`) |
| `open [path]` | Open in config `editor`, else `$VISUAL`, `$EDITOR`, else `code` |
| `clean [--dry-run] [-y]` | Remove node_modules, target, .next, dist, build, .turbo, .svelte-kit, .parcel-cache, coverage and .DS_Store files from the current directory |
| `deploy [--provider P] [--env E] [--prod] [--dry-run] [-- args]`, `deploy status\|logs [target]\|rollback [target]` | Deploy with a provider: built-in `vercel`, `netlify`, `fly`, or your own (config `deploy.provider`) |
| `config get\|set\|unset\|list\|path` | Manage settings (dotted keys, e.g. `deploy.provider`) |
| `perf load <url> [-d 10s] [-c 50] [--timeout 10s] [--live] [--json] [-o file]` | Load test: RPS, latency p50/p90/p99/max, status codes, errors, throughput |
| `perf page <url> [--chrome path] [--json] [--save file]` | TTFB, DOMContentLoaded, load, LCP, CLS, page weight by resource type |
| `doctor` | Check git, gh, tmux, the project's stack tools (and versions) and deploy CLI; exits 1 on a failure |
| `completions <shell>` | Print shell completions |

Reports (`-o` / `--save`) are JSON when the file ends in `.json`, text otherwise. Nothing is written unless you ask.

## Configuration

Global settings live in `<config dir>/jig/config.toml` (`~/Library/Application Support` on macOS, `~/.config` on Linux; run `jig config path`), or wherever `$JIG_CONFIG` points. A `jig.toml` in the current directory overrides global values.

| Key | Used by |
|-----|---------|
| `editor` | `open` (global config only; a project `jig.toml` cannot set it) |
| `deploy.provider` | `deploy` (a built-in, global, trusted-project or installed provider; anything else is rejected) |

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
