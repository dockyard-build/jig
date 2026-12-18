---
name: jig
description: Use when creating, listing or finishing git worktrees, starting dev servers in a worktree, or when disk space, build output or stray dev processes come up. jig manages worktrees on this machine; never run `git worktree add` or `git worktree remove` directly.
---
<!-- installed by jig: `jig agent hooks uninstall` removes this file -->

# jig: worktrees, ports and clean-up

Worktrees on this machine are made and removed with `jig`, so each gets shared dependencies,
its own port block, and is cleaned up when the work is done.

- **New worktree:** `jig wt new <name>` (add `--from <ref>` to branch from somewhere else). It
  prints the directory. Never `git worktree add`.
- **List:** `jig wt ls` (branch, uncommitted changes, ahead/behind, ports).
- **Finished:** once the work is committed and pushed or merged, run `jig wt done` inside the
  worktree (or `jig wt done <name>`). It stops the worktree's dev servers, deletes its build
  output (`node_modules`, `.next`, `target`, ...) and removes the worktree and its merged branch.
  If anything is unsaved it keeps the worktree, says what, and exits 1: commit or push, or tell
  the user. `--remove` removes a clean, pushed but unmerged worktree; it never discards work.
- **Ports:** `jig ports` shows what is listening and the worktree's port block; use the block's
  ports (`$PORT`, `$JIG_PORT_*`) for dev servers so worktrees don't collide.
- **Disk space:** `jig reclaim` reports old worktrees and build output that could be removed
  (read-only); don't pass `--apply` unless the user asks.

Stop dev servers you started before you finish. Don't leave a worktree behind once its branch is
merged.
