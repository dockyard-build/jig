# Jig CLI

A powerful terminal toolkit for developers to streamline their workflow. Jig provides essential commands for project management, performance testing, and development tasks.

## Features

- **Projects**: clone and install (`clone`), scaffold (`start`), clean build artifacts (`clean`)
- **Performance**: built-in HTTP load tester with a live chart (`perf load`), Web Vitals and page weight via headless Chrome (`perf page`)
- **Workflow**: open in your editor, deploy to Vercel or Netlify, shell integration that cds for you
- **Config**: TOML settings, global plus per-project `jig.toml`

## Installation

```bash
cargo install --git https://github.com/sneddonisaac/thunk jig-cli   # installs the `jig` binary
# or from a checkout: cargo install --path .   (make install)
```

A Homebrew formula will follow.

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
| `start <template> <dir> [--force] [--no-post]` | Scaffold a project from a template: a builtin stack (`nextjs`, `rust`, `rust-lib`), a name from `templates.sources`, `gh:owner/repo[/subdir][#ref]`, a git URL (`#ref`, `//subdir`) or a local directory. A template's `jig-template.toml` can set `render = ["README.md", "docs/*.md"]` (replaces `{{name}}` in those files) and `[post] install = false`. Then installs dependencies (this runs the package manager, including package lifecycle scripts) and makes an initial commit; `--no-post` skips both. One positional that is a git URL hints `jig clone`; give a dir to use it as a template. Refuses a non-empty dir without `--force` |
| `open [path]` | Open in config `editor`, else `$VISUAL`, `$EDITOR`, else `code` |
| `clean [--dry-run] [-y]` | Remove node_modules, target, .next, dist, build, .turbo, .svelte-kit, .parcel-cache, coverage and .DS_Store files from the current directory |
| `deploy [--provider P] [--env E] [--prod] [--dry-run] [-- args]`, `deploy status\|logs [target]\|rollback [target]` | Deploy with a provider: built-in `vercel`, `netlify`, `fly`, or your own (config `deploy.provider`) |
| `config get\|set\|unset\|list\|path\|edit\|schema [--global\|--project]` | Manage settings (dotted keys, e.g. `deploy.provider`); global is the default scope, `--project` targets `jig.toml`; `edit` opens the global config, `schema` prints its JSON schema |
| `perf load <url> [-d 10s] [-c 50] [--timeout 10s] [--live] [--json] [-o file]` | Load test: RPS, latency p50/p90/p99/max, status codes, errors, throughput |
| `perf page <url> [--chrome path] [--json] [--save file]` | TTFB, DOMContentLoaded, load, LCP, CLS, page weight by resource type |
| `doctor` | Check git, gh, tmux, the project's stack tools (and versions) and deploy CLI; exits 1 on a failure |
| `completions <shell>` | Print shell completions |

Reports (`-o` / `--save`) are JSON when the file ends in `.json`, text otherwise. Nothing is written unless you ask.

## Configuration

Global settings live in `~/.config/jig/config.toml` on every OS (run `jig config path`), or wherever `$JIG_CONFIG` points. A `jig.toml` in the current directory overrides global values.

| Key | Used by |
|-----|---------|
| `editor` | `open` (global config only; a project `jig.toml` cannot set it) |
| `deploy.provider` | `deploy` (a built-in, global, trusted-project or installed provider; anything else is rejected) |

Layers, highest first: environment, project `jig.toml`, global config. `jig config list` shows which layer each value comes from; `jig config schema` prints the JSON schema.

## Trust

A `jig.toml` from a cloned repo can define commands (`run`, `check`, `build`, `test`, `worktree`, `hooks`, `providers`). jig never runs them until you approve:

```bash
jig trust --show     # list the commands and the trust state
jig trust            # review and approve
jig trust --revoke   # forget trust for this project
```

Trust is tied to the file contents, so a changed `jig.toml` has to be approved again. Global config is yours and always trusted.

## Plugins

Any executable named `jig-<name>` on `PATH` (or installed by jig) runs as `jig <name>`.

```bash
jig plugin install gh:owner/repo   # git URL, gh:owner/repo or a local directory
jig plugin ls
jig plugin update [name]
jig plugin rm <name>
```

## Providers

Providers are pluggable backends for built-in commands (`deploy` today). Wrap an existing CLI with a TOML template:

```toml
# global config, or a trusted project jig.toml
[providers.deploy.fly]
deploy = ["fly", "deploy", "--app", "{{app}}", "{{args}}"]
status = "fly status --app {{app}}"
```

Or write an executable `jig-provider-<kind>-<name>` that speaks JSON over stdin/stdout. `jig provider new <kind> <name> --lang sh|node|python|rust` scaffolds one, `jig provider ls` shows what resolves, `jig provider call` runs a single op. The contract is in [docs/protocol.md](docs/protocol.md).

## Output contract

- `--json` prints one machine-readable JSON document on stdout, errors included; human text goes to stderr.
- Exit codes: `0` success, `1` failure (including `doctor` checks that fail), `2` usage error.
- `-y/--yes` skips prompts; `-v`/`-vv` adds logging on stderr.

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
