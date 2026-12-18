# Agents

`jig agent` runs coding agents in parallel, each on its own branch in its own git worktree with its own port block, so they cannot trample each other or your working tree. jig starts, logs, tracks and stops the processes; the agent itself comes from an [agent provider](providers.md). Built in: `claude`, `codex`, `aider`.

```bash
jig config set agent.default claude
jig agent new "fix the login redirect"     # worktree agent/fix-the-login-redirect, ports, agent started
jig agent ls                               # status, changes, ports, age
jig agent attach fix-the-login-redirect    # watch it, or answer it
jig agent review fix-the-login-redirect    # what changed since it started
jig agent pr fix-the-login-redirect        # push and open a pull request (needs gh)
jig agent merge fix-the-login-redirect     # merge it (git.merge_method, default squash)
jig agent rm fix-the-login-redirect        # stop, free ports, remove worktree, delete branch if merged
```

`agent new` takes `--agent <provider>`, `--name`, `--from <ref>` (default: the base branch), `--auto` and `--dry-run` (print the plan and the command, create nothing). Names are lower case letters, digits and `-`, at most 40 characters; the default is made from the task.

## Modes

- **supervised** (default): an interactive session. You attach, approve what the agent asks, and can type to it.
- **auto** (`--auto`, or `agent.<name>.auto = true` in your global config): the agent's unattended mode, started with its own pre-approved permission setting (for `claude`, `-p ... --permission-mode acceptEdits`). Nothing waits for you; review the result with `agent review` before merging.

A provider that does not support a mode fails with `unsupported_mode` before anything is created.

## How an agent runs

- **With tmux** (2.1 or later) on `PATH`: a detached session named `jig-<repo>-<name>`. `jig agent attach` attaches (or switches client when you are already inside tmux). Output is also appended to the agent's log.
- **Without tmux**: a detached process in its own process group, stdin closed, output appended to the log. `jig agent attach` follows the log instead (Ctrl-C stops following, not the agent). This needs a Unix system.

Either way the agent outlives the terminal that started it. Its exit code is recorded next to the log, and the task text is passed as an argument, never through a shell.

Logs: `jig agent logs <name> [-f] [-n 200]`. They live under `~/.local/state/jig/agents/` (`$JIG_STATE_DIR`).

## Status

`working`, `waiting`, `done` or `failed`. A provider may report its own; otherwise jig decides: the process is gone, so `done` if it exited 0 and `failed` otherwise; a supervised agent whose log has been quiet for `agent.idle_minutes` (default 5) is `waiting`; anything else is `working`.

## Reviewing

`jig agent review <name>` shows the diff since the agent started and runs the project's checks in its worktree. If the agent changed a file that decides what those checks run (`package.json`, `Makefile`, `GNUmakefile`, `makefile`, `Cargo.toml`, `go.mod` or `jig.toml`), the checks don't run on their own: at a terminal you see the commands and confirm; without one (or under `--json`) they are skipped unless you pass `--check`.

`agent stop`, `pr`, `merge` and `rm` take `--dry-run`. `agent pr` targets the local branch the agent started from (`origin/main` → `main`), else the repo's default branch.

## Stopping

`jig agent stop <name>` kills the tmux session, or signals the process group (SIGTERM, then SIGKILL after about three seconds). The worktree and branch stay, so you can still review or continue.

jig only signals a process it can prove is still the one it started: it records the process's start time and command at launch and re-checks before each signal, so a pid the system has reused is never touched. If that identity could not be recorded, a detached agent has to be stopped by hand (a tmux agent is still stopped through its session). `agent rm --delete-branch` also deletes an unmerged branch (it needs `--force`). `agent rm` refuses while the worktree has uncommitted changes (or you are inside it) unless `--force`, and stops the agent before removing anything.

`jig sys clean --kind agents` drops the state entries of agents that are no longer running, see [safety rules there](../README.md#cleaning-up-safely).

## Agents you run yourself

`jig agent hooks install [claude|codex|all]` makes agents you start yourself use jig too. Re-running it is safe, `--dry-run` lists the files it would write, `uninstall` removes exactly what it added and `status` says what is installed where. The hooks call `jig hook <event>` with jig's absolute path.

- **claude**: the handlers are merged into `~/.claude/settings.json` (other hooks and the order of keys kept, the previous file saved as `settings.json.bak`) and the `jig` skill goes in `~/.claude/skills/jig/SKILL.md`. Its worktrees (`--worktree`, subagent isolation) are created by `jig hook worktree-create`: the usual jig directory (`<repo>.worktrees/worktree-<name>`, which must be outside any checkout), branch `worktree-<name>`, a port block, `worktree.copy` and setup, recorded as `created_by = "agent:claude"`. Asked again for the same name it returns the same directory; if setup fails the new worktree, its registry entry and (when it has no commits of its own) its branch are rolled back. Removing one runs `jig wt done --remove`: a worktree with unsaved work is kept and the removal fails with the reason.
- **codex** has no worktree hooks: it gets the skill in `~/.agents/skills/jig/SKILL.md` and session-start and stop handlers merged into `$CODEX_HOME/hooks.json` (default `~/.codex`). codex asks you to review and trust new hooks once, in `/hooks`.

Install reads every file it would change first: a settings or hooks file that isn't valid JSON (or whose `hooks` isn't an object of lists) is refused and left untouched, and a `SKILL.md` jig didn't write (ours carries an `installed by jig` comment) is never replaced or removed. Uninstall removes only handlers that run `jig hook … --agent <agent>`, and only the groups and events that held them.

At session start the agent is told to use `jig wt new` and `jig wt done` (and warned when disk is under `guard.disk_warn_gb`). When it stops inside a linked worktree that has uncommitted changes, dev processes still running, or a pushed branch that has been merged, it is asked once to deal with that before stopping. The reminder is per kind of situation: more edits to already-dirty work don't repeat it, a new dev process or a merge does. Dev processes the agent itself spawned directly (its MCP servers) don't count, and a hook that can't read its input lets the agent stop.
