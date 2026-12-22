# Jig CLI

A powerful terminal toolkit for developers to streamline their workflow. Jig provides essential commands for project management, performance testing, and development tasks.

## Features

- **Projects**: clone and install (`clone`), scaffold from templates and profiles (`create`, `profile`), clean build artifacts (`clean`)
- **Performance**: built-in HTTP load tester with a live chart (`perf load`), Web Vitals and page weight via headless Chrome (`perf page`)
- **Workflow**: git worktrees with their own ports, parallel coding agents, deploy to Vercel, Netlify, Fly or your own provider, shell integration that cds for you
- **Config**: TOML settings, global plus per-project `jig.toml`

## Installation

```bash
cargo install --locked --git https://github.com/dockyard-build/jig jig-cli   # installs `jig` (the `j` short name comes with brew and the shell installer)
# or from a checkout: cargo install --path .   (make install)
```

Once released, with Homebrew (not available yet):

```bash
brew tap dockyard-build/tap   # once
brew install jig
```

Then add the shell integration so `mkcd`, `clone` and `create` can cd into the new directory:

```bash
eval "$(jig init zsh)"     # ~/.zshrc
eval "$(jig init bash)"    # ~/.bashrc
jig init fish | source     # ~/.config/fish/config.fish
```

`j` is installed alongside `jig` as a short name: `j status`, `j wt new fix-login`. With the shell integration it can cd too and gets the same tab completion. If you already have a different `j`, such as autojump's, the shell integration leaves yours in charge; `jig` always works.

`jig upgrade --self` updates jig with whatever installed it (brew or cargo; add `--dry-run` to see the command first).

## Quick start

```bash
jig clone https://github.com/user/repo       # clone, install deps with the lockfile's package manager, cd in
cd repo && jig doctor                        # are the tools this project needs installed, at the right versions?
jig run                                      # the dev command, on this worktree's own port block
jig check                                    # typecheck, lint and tests; keeps going past failures
jig wt new feature-x                         # a second worktree on branch feature-x, with its own ports
jig agent new "fix the login redirect"       # a coding agent in its own worktree (see docs/agents.md)
jig status && jig save "fix redirect"        # what changed, then commit
jig pr                                       # push and open a pull request (needs gh)
jig deploy --prod                            # vercel, netlify, fly or your own provider
jig sys                                      # disk, memory, CPU and stale node_modules/target/.next
```

Run `jig` with no arguments for a home screen: the project, branch, agents, ports in use and doctor warnings.

## Commands

| Command | Description |
|---------|-------------|
| `init <zsh\|bash\|fish>` | Print the shell wrapper that lets jig cd your shell, plus `j` as a short name |
| `mkcd <dir>` | Create a directory and cd into it |
| `clone <repo> [dir] [--no-install]` | Clone a repo, install dependencies with the lockfile's package manager, cd in |
| `create [<template> <dir>] [--set k=v]... [--dry-run] [--force] [--no-post]` | Scaffold a project (alias `start`) from an added profile, a builtin stack (`nextjs`, `rust`, `rust-lib`), a name from `templates.sources`, `gh:owner/repo[/subdir][#ref]`, a git URL (`#ref`, `//subdir`) or a local directory. A template's `jig-template.toml` can ask questions, fill answers and npm versions into files, include files conditionally and list steps to run: see [docs/profiles.md](docs/profiles.md). `--set` answers a question up front; without a terminal (or with `--json`/`--yes`) defaults are used and missing answers are an error. Then installs dependencies (this runs the package manager, including package lifecycle scripts), runs the template's steps and makes an initial commit; `--no-post` skips all three. A remote template's commands run only once approved (`untrusted` without a terminal unless `--yes`). `--dry-run` shows the answers, versions, files and commands. One positional that is a git URL hints `jig clone`; give a dir to use it as a template. Refuses a non-empty dir without `--force` |
| `profile add <source> [items...] [--as name]`, `ls`, `show <name>`, `update [name]`, `rm <name>` | Shared profiles for `create`: add one profile, or the profiles a `jig-registry.toml` lists, pinned to the source's commit; `update` shows what changed before moving the pin. With no arguments in a terminal, `create` lists added profiles, `templates.sources` names and stacks. See [docs/profiles.md](docs/profiles.md) |
| `open [path]` | Open in config `editor`, else `$VISUAL`, `$EDITOR`, else `code` |
| `clean [--dry-run] [-y]` | Remove node_modules, target, .next, dist, build, .turbo, .svelte-kit, .parcel-cache, coverage and .DS_Store files from the project root (git repos only; skips anything git tracks and dirs without their package.json/Cargo.toml beside them) |
| `deploy [--provider P] [--env E] [--prod] [--dry-run] [-- args]`, `deploy status\|logs [target]\|rollback [target]` | Deploy with a provider: built-in `vercel`, `netlify`, `fly`, or your own (config `deploy.provider`) |
| `config get\|set\|unset\|list\|path\|edit\|schema [--global\|--project]` | Manage settings (dotted keys, e.g. `deploy.provider`); global is the default scope, `--project` targets `jig.toml`; `edit` opens the global config, `schema` prints its JSON schema |
| `perf load <url> [-d 10s] [-c 50] [--timeout 10s] [--live] [--json] [-o file]` | Load test: RPS, latency p50/p90/p99/max, status codes, errors, throughput |
| `perf page <url> [--chrome path] [--json] [--save file]` | TTFB, DOMContentLoaded, load, LCP, CLS, page weight by resource type |
| `doctor` | Check git, gh, tmux, the project's stack tools (and versions) and deploy CLI; exits 1 on a failure |
| `deploy status\|wait\|logs\|rollback` | `wait [--timeout 10m] [--interval 5s]` polls until the deployment is ready (exit 0), failed or timed out (exit 1) |
| `run`, `check [--only a,b]`, `build`, `test` | The project's own commands (a trusted `jig.toml`) or the detected ones, each with `--dry-run` |
| `env diff\|check\|pull` | Compare `.env` with `.env.example`; pull values from a secrets provider. Prints key names, never values |
| `status`, `save`, `sync`, `pull`, `branch`, `pr`, `prs`, `ci` | Everyday git and GitHub (`pr`, `prs` and `ci` need `gh`). `save` commits every tracked change, staged or not (like `git add -u`), plus untracked files with `--all` |
| `wt new\|ls\|rm\|done`, `ports` | Git worktrees, each with its own port block; `done` stops its dev processes, removes its build output and the worktree once merged; what is listening |
| `agent new\|ls\|attach\|logs\|stop\|review\|pr\|merge\|rm`, `agent hooks install\|uninstall\|status` | Coding agents in parallel worktrees; hooks make claude and codex use jig for worktrees: [docs/agents.md](docs/agents.md) |
| `sys [--watch]`, `sys clean` | Machine load and stale dev clutter; `clean` frees it |
| `reclaim [--apply] [--force PATH] [--only worktrees\|builds]`, `reclaim log` | Report and free space held by agent worktrees and build output, sorted by what you'd really get back: [docs/guard.md](docs/guard.md) |
| `guard install\|uninstall\|run\|status\|log\|pause\|resume` | Resident watcher that keeps disk, memory and CPU within budgets: [docs/guard.md](docs/guard.md) |
| `install <tool>` | Install node, rust, go, python, pnpm, yarn, git, gh or tmux with mise, brew, rustup or corepack |
| `trust`, `plugin`, `provider` | See below |
| `mcp` | Serve jig's commands to MCP clients over stdio |
| `upgrade --self [--dry-run]` | Upgrade jig itself |
| `completions <shell>` | Print shell completions |

Reports (`-o` / `--save`) are JSON when the file ends in `.json`, text otherwise. Nothing is written unless you ask.

## Configuration

Global settings live in `~/.config/jig/config.toml` on every OS (run `jig config path`), or wherever `$JIG_CONFIG` points. A project's `jig.toml` is the nearest one from the current directory up to the git root (outside a git repo: up to your home directory, never above it); its directory is the project root; it overrides global values, except keys that name a program or choose where things go on your machine, which only your global config can set.

Layers, highest first: environment (`JIG_<KEY>`), project `jig.toml`, global config. `jig config list` shows which layer each value comes from. Every key, its default and scope is in [docs/config.md](docs/config.md).

## Trust

A `jig.toml` from a cloned repo can define commands (`run`, `check`, `build`, `test`, `worktree`, `hooks`, `providers`). jig never runs them until you approve:

```bash
jig trust --show     # list the commands and the trust state
jig trust            # review and approve
jig trust --revoke   # forget trust for this project
```

Trust is tied to the file contents, so a changed command table has to be approved again. Details: [docs/trust.md](docs/trust.md).

## Plugins

Any executable named `jig-<name>` on `PATH` (or installed by jig) runs as `jig <name>`.

```bash
jig plugin install gh:owner/repo   # git URL, gh:owner/repo or a local directory
jig plugin ls
jig plugin update [name]
jig plugin rm <name>
```

See [docs/plugins.md](docs/plugins.md).

## Providers

Providers are pluggable backends for deploy, agents, templates, secrets and toolchains. Wrap an existing CLI with a TOML template, or write an executable `jig-provider-<kind>-<name>` that speaks JSON over stdin/stdout. `jig provider new <kind> <name> --lang sh|node|python|rust` scaffolds one, `jig provider ls` shows what resolves and where it came from. `jig provider add <source> [items...]` installs TOML providers a registry shares (approved before first use, never shadowing yours), with `update` and `rm`. Overview in [docs/providers.md](docs/providers.md), the contract in [docs/protocol.md](docs/protocol.md).

## Agents

`jig agent new "<task>"` starts a coding agent (built in: `claude`, `codex`, `aider`, or your own provider) on its own branch and worktree with its own ports, in tmux when available. See [docs/agents.md](docs/agents.md).

## MCP

`jig mcp` serves jig's read-only commands (`status`, `wt_ls`, `agent_ls`, `ports`, `doctor`, `sys`) to an MCP client over stdio. Register it as a stdio server with a generic entry like this (the surrounding file and key differ per client):

```json
{ "command": "jig", "args": ["mcp"] }
```

The write tools `save`, `wt_new` and `agent_new` appear only with `mcp.allow_writes = true` in your global config. Tools never prompt, trust a repo or confirm anything on your behalf: whatever needs that fails with its normal error code.

## Environment files

`jig env diff|check|pull` compares `.env` (and `.env.local`) with `.env.example`. Output is key names only: it never prints a value, not even from `pull`, which writes values to `.env` without echoing them.

## Cleaning up safely

`jig sys clean` removes the build output `jig reclaim` marks safe (below), plus orphaned worktree entries and dead agent entries. Preview with `--dry-run`; narrow it with `--kind node_modules|target|next|dist|turbo|vercel-output|worktrees|agents`. In `jig sys --json`, each `clutter.items[].kind` uses the same names (`next` is `.next`, `turbo` is `.turbo`, `vercel-output` is `.vercel/output`); `clutter.partial` is true when the overview's 5-second sizing budget ran out and some sizes are 0 (`sys clean` always sizes everything). `freed_bytes` is the real change in free disk space; `estimate` is what the scan expected. It deletes nothing without a confirmation (or `-y`), and it refuses anything that fails these checks, again immediately before deleting:

- only inside a git repo under `sys.scan_roots` (default `~`, set in your global config only; a cloned repo cannot widen it), skipping `Library`, `Applications` and `node_modules` while looking for repos;
- only a real directory at its canonical path (never a symlink, never a path that resolves elsewhere) that git does not track (and for `dist`/`target`, that git ignores);
- never across a mount point, and never while a process has its working directory in that checkout (or when processes can't be listed);
- only if the folder and its checkout were untouched for `sys.stale_days` (default 14), and not touched since the scan.

`jig reclaim` reports what agent worktrees and build output (`node_modules`, `.next`, `.turbo`, `.vercel/output`, and git-ignored `dist`/`target`) under `sys.scan_roots` take up, sorted by what removing them would really free. Each worktree is `keep` (a process has its cwd there, or it was active within `sys.stale_days`), `review` (uncommitted changes, unpushed or unknown-pushed commits, ignored files the main checkout doesn't have, or pushed but not merged) or `safe` (clean, everything pushed, idle, and merged, its remote branch gone or its PR merged or closed). `node_modules` installed by pnpm or bun count as 0 reclaimable: they share disk blocks with the package store. The report is read-only unless you pass `--apply` (every safe item) or, on a terminal, pick items by number (`1,3-5`, `all`). `--force <path>` (repeatable) also allows one named `review` item; `keep` items are never touched. A linked worktree that lives outside `sys.scan_roots` (its repo is inside) is only removed when named with `--force`; build folders are only removed under the roots. Worktrees go through `git worktree remove` then `git worktree prune` (the branch is kept), build folders are deleted with the `sys clean` checks above, and every item is re-checked right before it goes. `--apply --dry-run` shows what would happen. Each action is appended to `reclaim.log` in the state directory with the estimate and the real change in free disk space; `jig reclaim log` prints it. `--only worktrees|builds` narrows it.

`jig guard run` watches in the foreground; `jig guard install` makes it a login service (a LaunchAgent on macOS, a `systemd --user` unit on Linux; `uninstall` removes it, `--dry-run` previews both). Every `guard.sample_secs` it reads free disk, memory pressure and dev processes, and it runs the `jig reclaim` scan in the background at low priority: every `guard.idle_scan_mins` (60) while disk is fine, without `gh` and reusing unchanged folder sizes, every `guard.scan_mins` (10) once free space is under `guard.disk_warn_gb`, and at once when free space crosses a threshold or, below `guard.disk_warn_gb`, drops more than 2 GB. Under `guard.disk_warn_gb` it notifies once per crossing; under `guard.disk_critical_gb` it removes safe build output oldest first, then safe worktrees largest first, then runs `pnpm store prune`, until `guard.disk_target_gb` is free, with the same re-checks as `jig reclaim --apply`, and never a `review` or `keep` item. It stops a dev process (node, next, vite, turbo, cargo, bun and the like, never an editor's, a shell or an agent jig started) whose checkout is gone or merged and idle for `guard.idle_hours`, an orphan idle that long, one busy over `guard.cpu_percent` for `guard.cpu_minutes`, and, under critical memory pressure, orphans largest first. Each action is a line in `guard.log` in the state directory (`jig guard log`) and a desktop notification. `guard.mode = "notify"` only notifies and logs what it would do; `jig guard pause 2h` and `jig guard resume` pause it; `jig guard status` shows whether it runs, its budgets and its last actions. Only one guard runs at a time.

Orphaned worktree entries are only jig's records of directories that are already gone. Dead agent entries are only the state records of agents that are no longer running, with their log files under jig's own state directory; an agent that is running again is skipped.

## Update check

At most once a day, when stderr is a terminal, jig checks GitHub for a newer release and prints a one-line notice at exit. The check runs in a detached background process, never delays a command, and sends only a generic `jig/<version>` User-Agent. It is silent under `--json` and when `CI=true`. Turn it off with `jig config set update.check false` or `JIG_NO_UPDATE_CHECK=1`.

## Output contract

- `--json` prints one machine-readable JSON document on stdout, errors included; human text goes to stderr.
- Exit codes: `0` success, `1` failure (including `doctor` checks that fail), `2` usage error.
- `-y/--yes` skips prompts; `-v`/`-vv` adds logging on stderr. Without a terminal nothing prompts: a command that needs a yes fails with `confirmation_required` unless you pass `--yes`, and answering no exits 1 with `cancelled`.
- Usage errors under `--json` are the same error document with code `usage` (exit 2).
- `init` and `completions` print raw shell code (and `config schema` raw JSON schema), not a JSON document; `--help` prints help text.
- Commands that delete, deploy or touch a remote take `--dry-run`. Exempt: `clone` and `mkcd` (they only create a new directory), `pull` (a fast-forward of your own branch), `config set|unset|edit` (your own settings; `config get` shows the value) and `trust` (`trust --show` is its preview).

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
