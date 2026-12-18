# Storage, CPU and memory: reclaim and guard

Agent worktrees each get their own `node_modules`, `.next`, `.turbo` and `target`, which fills a disk quickly. jig has one engine for finding and removing that (`jig reclaim`) and a resident watcher that runs it and stops runaway dev processes for you (`jig guard`). Settings are in [config.md](config.md); getting agents to use jig for worktrees is in [agents.md](agents.md).

## jig reclaim

```bash
jig reclaim                          # report only, sorted by what removing would really free
jig reclaim --apply --dry-run        # show what --apply would do
jig reclaim --apply                  # remove every safe item
jig reclaim --force <path>           # also remove one named review item (repeatable)
jig reclaim --only worktrees|builds
jig reclaim log                      # what was removed, with estimate and real change in free disk
```

It scans the repos under `sys.scan_roots` (default `~`), lists every linked worktree and the build output (`node_modules`, `.next`, `.turbo`, `.vercel/output`, and git-ignored `dist`/`target`), and gives each one a class:

| Class | Meaning |
|-------|---------|
| `safe` | A worktree that is clean, has everything pushed, is idle for `sys.stale_days`, and is merged, has its remote branch gone, or has a merged or closed PR. Or build output in a checkout untouched for that long. |
| `review` | Uncommitted changes, unpushed commits, commits whose pushed state can't be told (no remote, no default branch), ignored local files the main checkout doesn't have (for example `.env.local`), or a pushed branch that isn't merged. Never removed unless you name it with `--force`. |
| `keep` | Active within `sys.stale_days` (the later of the last commit and the last write to the worktree's HEAD log), or a process has its working directory there. Never removed, `--force` or not. |

Worktrees go through `git worktree remove` then `git worktree prune`, never `rm -rf`; the branch stays. Build folders are deleted only when git doesn't track them, and every item is checked again right before it goes. A missing, slow or unauthenticated `gh` only means the PR state is unknown (`pr: null`): the git facts still decide the class.

### Why node_modules often shows as shared

On macOS, pnpm and bun fill `node_modules` from their store with APFS clones or hard links, so those files share disk blocks with the store. Removing such a `node_modules` frees little or nothing, so jig reports it as `shared` with 0 reclaimable and doesn't count it. The numbers that matter are the `.next`, `.turbo`, `target` and non-shared `node_modules` sizes, and the *freed* figure is always the measured change in free disk space, not the estimate.

## jig guard

```bash
jig guard install     # login service: a LaunchAgent on macOS, a systemd --user unit on Linux
jig guard install --dry-run
jig guard status      # runs or not, budgets, last tick, last actions
jig guard log         # one line per action
jig guard pause 2h    # also 30m, 1d
jig guard resume
jig guard uninstall
jig guard run         # the same loop in the foreground
```

Every `guard.sample_secs` it reads free disk, memory pressure and dev processes. A `reclaim` scan runs in the background at low priority: every `guard.idle_scan_mins` while disk is fine (no `gh`, unchanged folder sizes reused), every `guard.scan_mins` once free space is under `guard.disk_warn_gb`, and straight away when free space crosses a threshold or drops more than 2 GB.

### Budgets

| Key | Default | Effect |
|-----|---------|--------|
| `guard.disk_warn_gb` | 20 | Notify once per crossing. |
| `guard.disk_critical_gb` | 10 | Remove `safe` items: build output oldest first, then worktrees largest first, then `pnpm store prune`. |
| `guard.disk_target_gb` | 30 | Stop removing at this much free space. |
| `guard.cpu_percent`, `guard.cpu_minutes` | 90, 15 | A dev process busy this long, orphaned or in a linked worktree, is stopped. |
| `guard.idle_hours` | 24 | An orphaned dev process, or one in a merged clean worktree, idle this long is stopped. A dev process in a worktree whose directory is gone is stopped straight away, with no idle wait. |
| `guard.sample_secs`, `guard.scan_mins`, `guard.idle_scan_mins` | 5, 10, 60 | Sampling and scan cadence. |
| `guard.mode` | `auto` | `notify`: only notify and log what it would do. |

All `guard.*` keys are global only: a cloned repo cannot change them.

### What it may delete or stop, and what never

- It deletes only what `jig reclaim` calls `safe`, with the same re-checks as `--apply`, under `sys.scan_roots`. Never a `review` or `keep` item, never a dirty or unpushed worktree, never source.
- It stops only dev tooling (node, next, vite, turbo, cargo, bun and the like) owned by you, running in a checkout under `sys.scan_roots`. Never an editor or its language servers, a shell, a GUI app, a process whose parent it can't see, or an agent jig started (or anything below one). It sends SIGTERM, waits 10 seconds, then SIGKILL, re-checking the process is still the same one before each signal so a reused pid is never hit. Only under critical memory pressure, it also stops an orphaned dev process (parent pid 1) whether or not it is idle, largest first, and at most one per tick (the next tick checks the pressure again); never a protected process. On Linux an orphan is often adopted by a subreaper such as `systemd --user` rather than pid 1; jig doesn't treat those as orphans, so it stops fewer processes there, never more.
- Each action is a line in `guard.log` and a desktop notification. Only one guard runs at a time.

### Files

State is under `~/.local/state/jig/` (`$JIG_STATE_DIR`): `reclaim.log`, `guard.log`, the status and pause files. The service file is `~/Library/LaunchAgents/` on macOS or `~/.config/systemd/user/` on Linux; `uninstall` removes it.

## After merging: jig wt done

`jig wt done [name] [--remove] [--dry-run]` stops the worktree's dev processes, deletes its build output, and removes the worktree if nothing is unsaved and its branch is merged (`--remove` also when it isn't merged, never with unsaved work). It exits 1 and says what is unsaved otherwise. Agents are reminded to run it by the hooks from `jig agent hooks install`.
