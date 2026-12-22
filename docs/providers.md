# Providers

A provider is a pluggable backend for one of jig's commands. There are five kinds:

| Kind | Used by | Built in |
|------|---------|----------|
| `deploy` | `jig deploy` | `vercel`, `netlify`, `fly` |
| `agent` | `jig agent` | `claude`, `codex`, `aider` |
| `template` | `jig create` | `git`, `builtin` (stacks) |
| `secrets` | `jig env pull` | `dotenv-file` |
| `toolchain` | `jig install`, `jig doctor --fix` | `mise`, `brew`, `rustup`, `corepack` |

You can add your own in two ways, or install one someone has shared.

## 1. Wrap a CLI with a TOML template

In your global config, or in a trusted project `jig.toml`:

```toml
[providers.deploy.fly]
deploy = ["fly", "deploy", "--app", "{{app}}", "{{args}}"]
status = "fly status --app {{app}}"
```

Each key is an op. An argv list is one argument per element, a string is split like a shell would before values are substituted, and `{ sh = '...' }` runs a script that receives values as environment variables. Values are never pasted into a shell string.

## 2. Write an executable

An executable named `jig-provider-<kind>-<name>` on `PATH` (or in the plugin directory) that speaks JSON on stdin and stdout.

```bash
jig provider new deploy rsync --lang sh   # sh, node, python or rust; scaffolds a working one
jig provider ls                           # what resolves, and from where
jig provider call deploy rsync status     # run one op and print the result
```

## 3. Install a shared provider

A registry (`jig-registry.toml`, see [profiles.md](profiles.md#a-registry)) can share TOML providers, so nobody has to paste them into their config:

```toml
[[items]]
type = "provider"
name = "acme"
kind = "deploy"
description = "Deploy to Acme Cloud"
ops = { deploy = ["acme", "deploy", "{{args}}"], status = "acme status" }
```

```bash
jig provider add gh:acme/jig-registry           # every provider it lists; name items to pick some
jig provider add gh:acme/jig-registry acme --as acme2
jig provider add gh:acme/jig-registry --dry-run # what would be added and the commands each runs
jig provider ls                                 # origin `shared`, and the source it came from
jig provider update [<kind> <name>]             # newest commit; changed commands are shown and asked about
jig provider rm deploy acme
```

`ops` is the same table as `[providers.<kind>.<name>]` and runs on the same engine. jig checks it when it is added: only the kind's ops, the usual shapes, no control characters.

- **Pinned.** `add` records the source and commit. `update` fetches again; if the ops changed, it shows the old and new commands and asks (`--yes` without a terminal), and if only the commit moved, it just records the new one.
- **Approved before first use.** The first time a shared provider runs, jig shows its source, commit and commands and asks. Without a terminal it fails with `untrusted` unless you pass `--yes`. The approval covers the source and the exact ops, so it is asked again only when they change. `rm` forgets it. See [trust.md](trust.md).
- **Never in your way.** `add` refuses a name that is built in, in your config, an executable, or another shared provider (`name_taken`; `--as` picks another). Shared providers come last when jig resolves a name, so anything you define later with the same name wins.
- **No credentials kept.** A token in the source URL is used for that fetch only.

## Where jig looks

First match wins: built in, then your global config, then the project `jig.toml` (only once the project is [trusted](trust.md)), then executables, then shared providers.

## The contract

The full protocol (ops per kind, request and result shapes, events, error codes, the agent launch spec, secrets) is in [protocol.md](protocol.md).
