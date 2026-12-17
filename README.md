# Jig CLI

A powerful terminal toolkit for developers to streamline their workflow. Jig provides essential commands for project management, performance testing, and development tasks.

## Features

- **Projects**: clone and install (`start`), scaffold (`setup`), clean build artifacts (`clean`)
- **Performance**: built-in HTTP load tester with a live chart (`test-perf`), Web Vitals and page weight via headless Chrome (`page-perf`)
- **Workflow**: open in your editor, deploy to Vercel or Netlify, shell integration that cds for you
- **Config**: TOML settings, global plus per-project `jig.toml`

## Installation

```bash
cargo install --path .   # or: make install
```

Then add the shell integration so `mkcd`, `start` and `setup` can cd into the new directory:

```bash
eval "$(jig init zsh)"     # ~/.zshrc
eval "$(jig init bash)"    # ~/.bashrc
jig init fish | source     # ~/.config/fish/config.fish
```

## Quick Start

```bash
jig start https://github.com/user/repo     # clone, install deps (pnpm/yarn/bun/npm from the lockfile), cd in
jig setup nextjs my-app                    # scaffold and cd in
jig test-perf https://example.com -d 30s -c 100 --live
jig page-perf example.com --json
jig clean --dry-run
```

## Commands

| Command | Description |
|---------|-------------|
| `init <zsh\|bash\|fish>` | Print the shell wrapper that lets jig cd your shell |
| `mkcd <dir>` | Create a directory and cd into it |
| `start <repo> [--no-install]` | Clone a repo, install dependencies with the lockfile's package manager, cd in |
| `setup <nextjs\|rust\|rust-lib> <dir> [--force]` | Scaffold a project (refuses a non-empty dir without `--force`) |
| `open [path]` | Open in config `editor`, else `$VISUAL`, `$EDITOR`, else `code` |
| `clean [--dry-run] [-y]` | Remove node_modules, target, .next, dist, build, .turbo, .svelte-kit, .parcel-cache, coverage and .DS_Store files from the current directory |
| `deploy [--provider P] [--env E] [--prod] [--dry-run] [-- args]`, `deploy status\|logs [target]\|rollback [target]` | Deploy with a provider: built-in `vercel`, `netlify`, `fly`, or your own (config `deploy.provider`) |
| `config get\|set\|unset\|list\|path` | Manage settings (dotted keys, e.g. `deploy.provider`) |
| `test-perf <url> [-d 10s] [-c 50] [--timeout 10s] [--live] [--json] [-o file]` | Load test: RPS, latency p50/p90/p99/max, status codes, errors, throughput |
| `page-perf <url> [--chrome path] [--json] [--save file]` | TTFB, DOMContentLoaded, load, LCP, CLS, page weight by resource type |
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
