# Configuration

Layers, highest first: environment, project `jig.toml`, global config.

- **Global config** is `~/.config/jig/config.toml` on every OS, or the file `$JIG_CONFIG` points at (`jig config path`).
- **Project `jig.toml`** is the nearest one between the current directory and the git root (outside a git repo: up to your home directory, never above it). It overrides global values, except the keys marked *global only*.
- **Environment**: `JIG_<KEY>`, dots as underscores, upper case (`deploy.provider` is `JIG_DEPLOY_PROVIDER`).

`jig config list` shows which layer each value comes from, `jig config schema` prints the JSON schema ([schema/config.schema.json](../schema/config.schema.json)). `jig config set` writes the global file; add `--project` for `jig.toml`.

*Global only* keys name a program to run, or choose where things go on this machine, so a cloned repo must not be able to set them. In a project `jig.toml` they are ignored with a warning. Environment variables still apply, except for `mcp.allow_writes`: `jig mcp` reads it from the global file only, so neither a project nor the environment can switch on write tools.

| Key | Type | Default | Scope | What it does |
|-----|------|---------|-------|--------------|
| `editor` | string | `$VISUAL`, `$EDITOR`, else `code` | global only | Command used by `jig open` and `jig config edit`. |
| `deploy.provider` | string | none (asked on first use) | any | Deploy provider for `jig deploy`: `vercel`, `netlify`, `fly`, or one you define or install. |
| `secrets.provider` | string | none | any | Secrets provider for `jig env pull` (`dotenv-file` or your own). |
| `secrets.dotenv-file.path` | string | none | global only | The dotenv file the `dotenv-file` provider copies keys from. |
| `templates.sources` | table or array | none | global only | Named `jig create` templates: `name = "source"` pairs, or a list of sources named by their last path segment. A source is `gh:owner/repo[/subdir][#ref]`, a git URL or a local path. |
| `toolchain.provider` | string | first usable of mise, brew, rustup, corepack | global only | Provider that installs missing tools (`jig install`, `jig doctor --fix`). |
| `worktrees.dir` | string | `<repo>.worktrees` next to the repo | global only | Where worktrees go: `<dir>/<repo>/<name>`. `~` is expanded. |
| `ports.base` | integer | `4000` | global only | First port of the first worktree port block. |
| `ports.block_size` | integer | `10` | global only | Ports per worktree block. |
| `sys.scan_roots` | list of strings | `["~"]` | global only | Directories `jig sys` and `jig reclaim` scan for repos, worktrees and build output. They decide where `jig sys clean` and `jig reclaim --apply` may delete. |
| `sys.scan_depth` | integer | `6` | any | How deep to scan below each root. |
| `sys.stale_days` | integer | `14` | global only | Only dirs untouched for this many days are listed or removed. Also the idle window for `jig reclaim`: worktrees and build output active more recently are kept. |
| `guard.sample_secs` | integer | `5` | global only | Seconds between `jig guard` samples of free disk, memory pressure and dev processes. |
| `guard.scan_mins` | integer | `10` | global only | Minutes between the guard's full reclaim scans while free disk is under `guard.disk_warn_gb`; there, free space dropping more than 2 GB, or crossing a threshold, scans sooner. |
| `guard.idle_scan_mins` | integer | `60` | global only | Minutes between scans while free disk is above `guard.disk_warn_gb`. These scans skip `gh` (merged or gone comes from git alone) and reuse the sizes of folders whose mtime hasn't changed. |
| `guard.disk_warn_gb` | integer | `20` | global only | Notify (once per crossing) when free disk falls under this many GB. |
| `guard.disk_critical_gb` | integer | `10` | global only | Under this, the guard removes safe build output (oldest first), then safe worktrees (largest first), then runs `pnpm store prune`, until `guard.disk_target_gb` is free. Never `review` or `keep` items. |
| `guard.disk_target_gb` | integer | `30` | global only | Free GB at which the guard stops removing. |
| `guard.cpu_percent` | integer | `90` | global only | CPU percent (of one core) at which a dev process counts as busy. |
| `guard.cpu_minutes` | integer | `15` | global only | A dev process busy this long, orphaned or in a linked worktree, is stopped. |
| `guard.idle_hours` | integer | `24` | global only | An orphaned dev process, or one in a merged clean worktree, with no CPU use this long is stopped. |
| `guard.mode` | `auto` or `notify` | `auto` | global only | `notify` makes the guard only notify and log what it would remove or stop. |
| `git.merge_method` | `squash`, `merge` or `rebase` | `squash` | any | How `jig agent merge` merges a pull request. |
| `agent.default` | string | none (asked on first use) | any | Agent provider `jig agent new` uses when `--agent` is not given. |
| `agent.idle_minutes` | integer | `5` | any | Minutes without log output after which a supervised agent shows as waiting. |
| `agent.<name>.cmd` | string | the built-in's own program | global only | Replaces the program of a built-in agent provider (`claude`, `codex`, `aider`). |
| `agent.<name>.auto` | boolean | `false` | global only | Always start that agent in its unattended mode, as if `--auto` was given. |
| `update.check` | boolean | `true` | global only | Check daily for a newer release and print a one-line notice; `false` turns it off like `JIG_NO_UPDATE_CHECK=1`. |
| `mcp.allow_writes` | boolean | `false` | global only | Lets `jig mcp` offer the write tools `save`, `wt_new` and `agent_new`. |

Anything else you put in the file is kept and shown by `jig config list`.

## Project-only tables

A project `jig.toml` can also define commands: `run`, `check`, `build`, `test`, `worktree`, `hooks` and `providers`. jig never runs them until you approve them, see [trust.md](trust.md).

## Commands

```bash
jig config list                   # every value and the layer it comes from
jig config get deploy.provider
jig config set deploy.provider fly
jig config set --project git.merge_method rebase
jig config unset deploy.provider
jig config path                   # the global file
jig config edit                   # open it in `editor`
```
