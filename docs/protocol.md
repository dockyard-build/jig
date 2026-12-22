# jig provider protocol (version 1)

Providers are pluggable backends for jig's built-in commands: where `jig deploy` deploys to,
which coding agent `jig agent` launches, where `jig create` gets templates, and so on.
This document is the contract for writing one.

There are two forms with the same semantics:

1. **Command templates** in TOML, for wrapping an existing CLI.
2. **Executables** named `jig-provider-<kind>-<name>` that speak JSON over stdin/stdout, for
   anything richer. Write them in any language; `jig provider new <kind> <name> --lang
   sh|node|python|rust` scaffolds a working one.

## Kinds and ops

| kind        | ops jig calls                                   | notes |
|-------------|-------------------------------------------------|-------|
| `deploy`    | `deploy`, `status`, `wait`, `logs`, `rollback`  | `wait` and `deploy` may stream progress events. |
| `agent`     | `launch`, `status`                              | `launch` returns a launch spec that jig runs itself; providers never manage processes. `status` is optional. See [Agent providers](#agent-providers). |
| `template`  | `fetch`                                         | `jig create`: params `{source, dest, name}`; populate `dest` and return `{dir, install?}` (`install: false` skips the dependency install). Built-in providers: `git` (`gh:`, git URLs, local paths) and `builtin` (stacks). `jig create` drives `git` itself so it can ask a manifest's questions first; called as a provider, `git` answers every question with its default and runs no steps. A custom template provider fills `dest` itself, so manifests do not apply to it. |
| `secrets`   | `pull`, `list`                                  | `jig env pull`: params `{keys, env?}`; return `{values: {KEY: "value"}}`. See [Secrets providers](#secrets-providers). |
| `toolchain` | `check`, `install`                              | Provisional until `jig doctor --fix` ships. |

A provider implements the ops it can. Asked for any other op it fails with code
`unsupported` (template providers do this automatically).

## Resolution

`jig` finds provider `<name>` of `<kind>` in this order; the first match wins:

1. built into jig;
2. `[providers.<kind>.<name>]` in your global config (`~/.config/jig/config.toml`);
3. `[providers.<kind>.<name>]` in the project's `jig.toml`, only once you have trusted the
   project (`jig trust`);
4. an executable `jig-provider-<kind>-<name>` in `~/.local/share/jig/plugins/bin/` or on `PATH`.

Names are letters, digits, `-` and `_`. `jig provider ls` shows what resolves and from where.

## Command templates

Each key of the table is an op:

```toml
[providers.deploy.fly]
# An argv list: each element is exactly one argument after substitution.
deploy = ["fly", "deploy", "--app", "{{app}}", "{{args}}"]
# A string is split like a shell would (quotes respected) BEFORE substitution,
# so a value containing spaces or `;` stays one argument.
status = "fly status --app {{app}}"
# Explicit shell: values arrive as environment variables, never pasted into the script.
logs = { sh = 'fly logs --app "$JIG_VAR_APP" "$@" | tail -n 100' }
```

- `{{name}}`, where `name` is `[A-Za-z_][A-Za-z0-9_]*`, is replaced by the `name` param
  (string, number or bool), or by `project_root` / `worktree` from the context. A placeholder
  with no value is an error naming it. Any other `{{…}}`, like `{{.Names}}` for
  `docker ps --format`, is left as it is.
- `{{args}}` as a whole element expands to the extra arguments (`params.args`), one argument
  each. It can't be part of a larger string.
- `{{name?}}` as a whole element is dropped when there is no `name` param. It can't be part of
  a larger string, and `{{args?}}` is an error.
- `{ argv = [...], capture = true }` (or `{ sh = "…", capture = true }`) captures stdout (at most
  16 MiB) instead of printing it, and returns `{"exit_code", "stdout"}`. `jig deploy status`
  reads a template's `state` from JSON stdout.
- `jig deploy wait` polls the provider's `status` op (it never calls a `wait` op). A `state` of
  `ready` ends the wait with success; `error` (also `failed`, `canceled`, `cancelled`) fails it
  with code `deploy_failed`; `building` and anything else count as still in progress
  (`unknown`) until `--timeout` (code `timeout`). A failed poll counts as `unknown`; three in a
  row, or a program that can't be started, fail with `provider_failed`.
- `jig deploy --env <name>` needs a `deploy_env` op or an `{{env}}` reference in `deploy`
  (template providers), else it fails with `env_unsupported`. Exec providers get `params.env`.
- `sh` templates get every value as `$JIG_VAR_<NAME>` (upper-cased, non-alphanumerics become
  `_`) and the extra arguments as `"$@"`. Nothing in an `sh` script is substituted.
- The command runs in the project root with stdin, stdout and stderr inherited (stdout goes
  to stderr under `--json`). The result is `{"exit_code": <n>}` (`null` if killed by a
  signal). With `--dry-run` nothing runs and the result is `{"dry_run": true, "argv": […]}`
  (or `"sh": …`).

Project `jig.toml` templates are commands from a repo you cloned, so they are subject to
trust; global ones are yours and are not.

## Executable providers

### Describe

`jig-provider-<kind>-<name> --jig-describe` must print one JSON object and exit 0 within 2
seconds:

```json
{"kind": "deploy", "name": "fly", "ops": ["deploy", "status"], "protocol": 1}
```

### Request

For each call jig starts the executable with no arguments, in the project root, and writes one
line of JSON to its stdin, then closes it
([schema](../schema/provider-request.schema.json)):

```json
{
  "protocol": 1,
  "kind": "deploy",
  "op": "status",
  "params": {"args": ["--verbose"]},
  "context": {
    "project_root": "/home/me/src/app",
    "worktree": null,
    "json": false,
    "dry_run": false,
    "jig_version": "0.1.0"
  }
}
```

Honour `context.dry_run`: report what would happen and change nothing.

### Output

stdout is newline-delimited JSON ([schema](../schema/provider-response.schema.json)).
Every line except the last is an **event**; the last line is the **response**.

```
{"event": "progress", "message": "uploading 12 files"}
{"event": "url", "message": "preview at https://…", "url": "https://…"}
{"ok": true, "result": {"url": "https://…", "id": "dep_123"}}
```

- **Events** are objects with an `event` field and no `ok` field. jig prints each event's
  `message` (or the raw line) to stderr the moment the line arrives; under `--json` it
  collects them and returns them next to the result, or next to the error if the call fails.
  Any other line is the response, so it must be the last: more output after it is a protocol
  error.
- **Success:** `{"ok": true, "result": <any>}`, exit 0.
- **Failure:** `{"ok": false, "error": {"message": "…", "code": "…", "hint": "…"}}`, exit
  non-zero. jig shows your `message` (prefixed with the executable's name), `code`
  (default `provider_error`) and `hint` to the user as its own error, also under `--json`.
  Use code `unsupported` for ops you don't implement.
- **stderr** is passed straight through to the user: use it for logs.
- Exiting without a valid response line (no output, or a last line that isn't a response)
  is an error naming the executable and its exit status. So is reporting success with a
  non-zero exit.
- jig reads at most 16 MiB of stdout per call; beyond that it stops the provider and fails.

There is no timeout: long-running ops (`deploy wait`) are expected to stream events.

### Example: shell

```sh
#!/bin/sh
set -eu
if [ "${1:-}" = "--jig-describe" ]; then
  echo '{"kind":"deploy","name":"rsync","ops":["deploy"],"protocol":1}'
  exit 0
fi
request=$(cat)
op=$(printf '%s' "$request" | jq -r .op)
if [ "$op" != deploy ]; then
  echo "{\"ok\":false,\"error\":{\"message\":\"rsync can't $op\",\"code\":\"unsupported\"}}"
  exit 1
fi
echo '{"event":"progress","message":"syncing"}'
rsync -a --delete dist/ "$(printf '%s' "$request" | jq -r .params.target)" >&2
echo '{"ok":true,"result":{}}'
```

### Example: Python

```python
#!/usr/bin/env python3
import json, subprocess, sys

def out(doc, code=0):
    print(json.dumps(doc), flush=True)
    if code is not None:
        sys.exit(code)

if sys.argv[1:] == ["--jig-describe"]:
    out({"kind": "deploy", "name": "rsync", "ops": ["deploy"], "protocol": 1})

req = json.load(sys.stdin)
if req["op"] != "deploy":
    out({"ok": False, "error": {"message": f"rsync can't {req['op']}", "code": "unsupported"}}, 1)
target = req["params"].get("target")
if not target:
    out({"ok": False, "error": {"message": "no target", "hint": "pass target in params"}}, 1)
if req["context"]["dry_run"]:
    out({"ok": True, "result": {"would_sync_to": target}})
out({"event": "progress", "message": f"syncing to {target}"}, None)
subprocess.run(["rsync", "-a", "--delete", "dist/", target], check=True, stdout=sys.stderr)
out({"ok": True, "result": {"target": target}})
```

### Trying it

```sh
jig provider call deploy rsync deploy --params '{"target":"host:/srv/app"}'
jig --json provider call deploy rsync deploy --dry-run --params '{"target":"x"}'
```

`jig provider call` prints the result (or, with `--json`, `{"result": …, "events": […]}`;
on failure `{"error": {…}, "events": […]}`). For a template provider it exits 1 when the
command's `exit_code` is non-zero or `null`, still printing the result.

### Installing

Put the executable on `PATH`, or ship it as a plugin: a directory with a `plugin.toml` whose
`bin` lists `jig-provider-<kind>-<name>`, installed with `jig plugin install`. The Rust
skeleton includes one.

## Agent providers

`jig agent new "<task>"` creates a worktree on branch `agent/<name>`, gives it a port block,
asks the agent provider how to launch the agent, and runs it. jig owns the process: it starts
it, logs it, tracks it and stops it.

### `launch`

Params:

```json
{"prompt": "Fix the login bug", "mode": "supervised", "worktree": "/src/app.worktrees/agent-fix-the-login-bug", "port": 4010}
```

- `mode` is `"supervised"` (an interactive session you attach to and approve) or `"auto"`
  (unattended, with the agent's own pre-approved permission mode). A provider that can't do
  a mode fails with code `unsupported_mode`.
- `port` is the first port of the worktree's block (`null` under `--dry-run`, when nothing is
  allocated). The agent also gets `PORT` and `JIG_PORT_0`… in its environment.

Result:

```json
{"argv": ["my-agent", "--task", "Fix the login bug"], "env": {"K": "v"}, "cwd": "/path", "prompt_file": false}
```

- `argv` (required) is run as-is, never through a shell; keep the prompt one element.
- `env` (optional) is added to the agent's environment.
- `cwd` (optional) defaults to the worktree.
- `prompt_file` (optional): when true, jig writes the prompt to a file and passes its path
  as `JIG_PROMPT_FILE`.

Template providers can't branch on `mode`, so they define one op per mode instead of
`launch`; jig calls `launch_<mode>` and treats a missing one as `unsupported_mode`:

```toml
[providers.agent.mine]
launch_supervised = ["my-agent", "{{prompt}}"]
launch_auto = ["my-agent", "--yes", "{{prompt}}"]
```

`{{prompt}}`, `{{mode}}`, `{{worktree}}` and `{{port}}` are available. jig doesn't run the
template's command itself (as it would for `deploy`): it launches it as the agent.

The built-in `claude`, `codex` and `aider` providers are templates like this:

| agent    | supervised                        | auto                                                     |
|----------|-----------------------------------|----------------------------------------------------------|
| `claude` | `claude <prompt>`                 | `claude -p <prompt> --permission-mode acceptEdits`       |
| `codex`  | `codex <prompt>`                  | `codex exec <prompt>`                                    |
| `aider`  | `aider --message <prompt>`        | `aider --message <prompt> --yes-always`                  |

Global config `agent.<name>.cmd` replaces the program (the first element) of a built-in, and
`agent.<name>.auto = true` makes `--auto` the default for that agent. `agent.default` picks the
agent when `--agent` isn't given.

### `status` (optional)

Params `{"pid": 1234, "log_path": "/…/agents/<repo>/<name>.log"}` (`pid` is `null` once the
agent has exited). Result `{"state": "working" | "waiting" | "done" | "failed", "detail": "…"}`.
jig only asks executable providers that list `status` in `--jig-describe`. Without it (or when
the answer is unusable) jig decides:

- the process (or tmux session) is gone: `done` if it exited 0, else `failed`;
- supervised and the log hasn't grown for `agent.idle_minutes` (default 5): `waiting`;
- otherwise `working`.

### How jig runs the agent

- With `tmux` (2.1 or later) on `PATH`: a detached session `jig-<repo>-<name>`, started from
  the worktree (jig runs the tmux client there rather than passing `-c`, which tmux would
  format-expand), output appended to the log with `pipe-pane`. The environment is passed as
  `env K=V … sh -c …` after `--` (not `-e`, which needs tmux 3.2). Every argument gets tmux's
  `;` escaping, and sessions are always targeted exactly (`=name`).
  `jig agent attach <name>` attaches to it.
- Without tmux: a detached process in its own process group, stdin closed, stdout and stderr
  appended to the log. `jig agent attach <name>` follows the log.
- Either way the command runs as `sh -c '"$@"; echo $? > "$JIG_EXIT_FILE"' sh <argv…>`: the
  argv are positional parameters, so the task is never parsed by a shell, and the exit code
  is recorded next to the log.
- Logs live in `~/.local/state/jig/agents/<repo-id>/<name>.log`; the agents themselves in
  `~/.local/state/jig/agents.json`, keyed by repo and name.
- `jig agent stop` kills the tmux session or signals the process group (SIGTERM, then
  SIGKILL), but only while the pid still has the start time and command jig recorded at
  launch; a pid the system has reused is never signalled. jig records that identity once the
  process shows the `sh -c …` wrapper (up to a second after launch). If it never does, jig
  never signals the pid: a tmux agent is still stopped through its session, a detached one has
  to be stopped by hand.
- `env` names returned by a provider must be `[A-Za-z_][A-Za-z0-9_]*`.
- `jig agent review <name>` shows the diff stat against where the agent started and its
  uncommitted files. Running the project's checks there comes with `jig check`.

## Secrets providers

`jig env pull` calls `pull` with `params: {"keys": [...], "env": "<name>"?}`, where `keys` are the
names in `.env.example`, and expects `{"values": {"KEY": "value"}}`. Keys that aren't asked for,
and values that aren't strings, are ignored; keys left out are reported as "not provided".
`list` (optional) returns `{"keys": [...]}`. `context.dry_run` is true under `jig env pull
--dry-run`: jig writes nothing, and the provider should still return the values (a pull only
reads). Secrets providers must be executables: a command template can't return values to jig,
so jig refuses one.

jig never prints values, so values travel only in the response line on stdout. Log to stderr,
and never put a value in an error message: for secrets providers jig also drops an unparseable
last line from its protocol error instead of quoting it.

Built-in `dotenv-file` copies keys from the dotenv file named by the global-only config
`secrets.dotenv-file.path`. It serves the keys of whichever project's `.env.example` asks, so
point it at a file you are happy to share across projects. Pick a provider with `secrets.provider` (project or global) or
`--provider`.

## Versioning

The request carries `protocol: 1`. Additive changes (new optional fields, new ops, new kinds,
new event types) keep `protocol: 1`, so:

- providers must ignore request fields they don't know;
- jig ignores response and event fields it doesn't know.

Anything that would break an existing provider bumps the protocol number, and jig will keep
speaking the old version alongside the new one for a deprecation period.
