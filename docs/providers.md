# Providers

A provider is a pluggable backend for one of jig's commands. There are five kinds:

| Kind | Used by | Built in |
|------|---------|----------|
| `deploy` | `jig deploy` | `vercel`, `netlify`, `fly` |
| `agent` | `jig agent` | `claude`, `codex`, `aider` |
| `template` | `jig start` | `git`, `builtin` (stacks) |
| `secrets` | `jig env pull` | `dotenv-file` |
| `toolchain` | `jig install`, `jig doctor --fix` | `mise`, `brew`, `rustup`, `corepack` |

You can add your own in two ways.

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

## Where jig looks

First match wins: built in, then your global config, then the project `jig.toml` (only once the project is [trusted](trust.md)), then executables.

## The contract

The full protocol (ops per kind, request and result shapes, events, error codes, the agent launch spec, secrets) is in [protocol.md](protocol.md).
