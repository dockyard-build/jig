# Trust

A `jig.toml` that comes with a cloned repo can define commands. jig never runs them until you approve them, so cloning a repo and running `jig check` cannot execute something you have not seen.

## What needs trust

These top-level tables of `jig.toml` can make jig run code, and are covered by trust:

`run`, `check`, `build`, `test`, `worktree`, `hooks`, `providers`

Everything else in `jig.toml` (for example `deploy.provider`) is plain settings and needs no approval. Keys that name a program (`editor`, `*.cmd`) are read from your global config only, whatever a project says.

Commands jig detects itself (for example `cargo test`, or `npm run lint` from `package.json`) are not project-defined and run without trust; jig prints each command before running it.

## Commands

```bash
jig trust --show     # list the commands and the trust state, change nothing
jig trust            # show the commands and ask; -y/--yes approves without asking
jig trust --revoke   # forget trust for this project
```

Anything that would run a project-defined command (`jig run`, `check`, `build`, `test`, worktree hooks, a project provider) checks first. In a terminal it shows the commands and asks. With no terminal (scripts, `--json`, `jig mcp`) it fails with the error code `untrusted` and a hint, and never prompts.

## How it is tied to the file

jig stores a SHA-256 fingerprint of the command-bearing tables, per project, in its state directory (`~/.local/state/jig/trust.json`, or `$JIG_STATE_DIR`). A project is its git repository (shared by all of its worktrees) plus the `jig.toml`'s path inside the repo, so a subproject with its own `jig.toml` is trusted separately from the root one. Change any of those tables and the fingerprint no longer matches: you are asked again. Edits to other parts of `jig.toml` do not matter. A project with no command tables is never asked.

Trusting a project does not trust its dependencies or the scripts those commands call: read what you approve.

## Your own config

Your global config is yours and always trusted. A `[providers.<kind>.<name>]` table there works without `jig trust`; the same table in a project `jig.toml` works only once the project is trusted (see [providers.md](providers.md)).
