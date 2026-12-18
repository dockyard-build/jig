# Plugins

A plugin is any executable named `jig-<name>`. If it is on `PATH`, or in jig's plugin directory, `jig <name> ...` runs it with the remaining arguments. It behaves like `git foo` finding `git-foo`.

- A plugin can never shadow a built-in command (`jig deploy` is always jig's).
- A plugin runs in your current directory with context in its environment: `JIG_VERSION`, `JIG_PROJECT_ROOT`, `JIG_CONFIG`, `JIG_STATE_DIR`, `JIG_WORKTREE` (inside a linked worktree) and `JIG_JSON=1` under `--json` (and only then, even if your shell exports it). Its exit code becomes jig's.
- The plugin directory is `~/.local/share/jig/plugins/bin/` (`$JIG_DATA_DIR/plugins/bin`).

## Managing plugins

```bash
jig plugin install gh:owner/repo   # git URL, gh:owner/repo, or a local directory
jig plugin ls                      # installed and discovered, with their `about` line
jig plugin update [name]           # pull and rebuild git-installed plugins
jig plugin rm <name>
```

`install` shows the plugin's manifest (name, build command, executables) and asks before it builds anything. With no terminal it needs `--yes`. `update` asks again only when the pull changed the build command or the executables; when they are unchanged it rebuilds without asking, so the build then runs whatever the new commit's sources do. `install`, `update` and `rm` take `--dry-run`.

Linking never replaces an executable another plugin (or anything else) put in the plugin bin dir, and `rm` removes only the links that point into the removed plugin.

## plugin.toml

The root of a plugin's source has a `plugin.toml`:

```toml
name = "hello"            # letters, digits, - and _
version = "0.1.0"         # optional
about = "Say hello"       # optional, shown by `jig plugin ls`
protocol = 1              # optional, default 1
build = ["cargo", "build", "--release"]   # optional argv, no shell, run in the source dir
bin = ["target/release/jig-hello"]        # executables to link into the plugin bin dir
provides = []             # optional list of what the plugin provides; informational, jig does not act on it
```

`bin` paths are checked to resolve inside the plugin directory before they are linked (copied on Windows).

## Describing yourself

An executable plugin may answer `--jig-describe` with one JSON object on stdout within 2 seconds, so `jig plugin ls` can show it:

```json
{"about": "Say hello", "version": "0.1.0", "protocol": 1}
```

Plugins that provide a backend for a built-in command (deploy, agents, secrets, ...) are provider executables named `jig-provider-<kind>-<name>`; those speak a JSON protocol, see [providers.md](providers.md).
