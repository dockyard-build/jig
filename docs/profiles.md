# Profiles

A profile is a project template that asks questions. It is a directory (usually a git repo, or a subdirectory of one) with a `jig-template.toml` at its root. `jig create` reads the manifest, asks its questions, copies the files with your answers filled in, then installs dependencies and runs the profile's steps.

```bash
jig create gh:acme/site-profile my-site            # asks the profile's questions
jig create gh:acme/site-profile my-site --set database=sqlite --set docker=false
jig create gh:acme/site-profile my-site --dry-run  # answers, versions, files and commands; writes nothing
```

`jig start` is the same command under its old name. To keep a profile at hand, add it with `jig profile add` (see [Adding profiles](#adding-profiles)).

A profile is data. jig draws every prompt itself and runs nothing but the commands listed in the manifest, after you approve them (see [Approval](#approval)).

## A small profile

```
site-profile/
├── jig-template.toml
├── package.json
├── pnpm-lock.yaml
├── docker-compose.yml
└── src/
    ├── index.js
    └── blog/index.md
```

```toml
version = 1
name = "example-site"
description = "A small Next.js site with a choice of database"
render = ["package.json", "README.md", ".env.example"]

[versions]
next = { npm = "next", tag = "latest" }

[[questions]]
key = "database"
type = "select"
prompt = "Which database?"
options = ["postgres", "sqlite"]
default = "postgres"

[[questions]]
key = "docker"
type = "confirm"
prompt = "Add a Docker Compose file for Postgres?"
default = true
when = { database = "postgres" }

[[files]]
path = "docker-compose.yml"
when = { docker = true }

[[steps]]
run = ["pnpm", "run", "setup", "--db={{database}}"]
```

```json
{
  "name": "{{name}}",
  "dependencies": { "next": "{{next}}" }
}
```

A complete example, with every question type, lives in [`tests/fixtures/profile-example`](../tests/fixtures/profile-example). The JSON schema is [`schema/template.schema.json`](../schema/template.schema.json).

## The manifest

| Key | Meaning |
|-----|---------|
| `version` | Manifest version, `1`. With it, unknown keys are an error; without it (templates written for older jigs) they are ignored. A jig that only knows an older version refuses a newer manifest. |
| `type` | Optional, always `"profile"`. |
| `name`, `description` | Shown when picking a template. |
| `render` | Files whose variables are filled in. Every other file is copied byte for byte. |
| `versions` | npm packages resolved when the project is created. |
| `questions` | What to ask, in order. |
| `files` | Paths copied only when a condition holds. |
| `steps` | Commands run after the dependency install. |
| `post` | `install = false` skips the dependency install. |

Paths (`render`, `files`) are relative to the template root, without `..`, and may hold one `*` in their last segment (`docs/*.md`, `README*`). The manifest itself and any `.git` are never copied.

### Questions

Every question has a `key`, a `type` and a `prompt`. Keys are lowercase letters, digits and `_`, start with a letter, and are unique across questions and versions. `name` is reserved.

| `type` | Answer | `default` | Extra keys |
|--------|--------|-----------|------------|
| `text` | a line of text | a string | `validate = { pattern = "^[a-z-]+$", message = "lowercase and -" }` |
| `select` | one of `options` | one of `options` | `options` |
| `multiselect` | any of `options` | a list of options (none if omitted) | `options` |
| `confirm` | `true` or `false` | `true` or `false` | |

A question with no `default` is required (a `multiselect` may select nothing). `when` asks it only when earlier answers match (see [Conditions](#conditions)).

### Answering

- **In a terminal**, jig asks each question on stderr. Pick options by number (`2`, or `1,3` for a multiselect) or by name; press Enter for the default. A wrong answer is asked again with the reason.
- **`--set key=value`** (repeatable) answers a question up front, so it is not asked. A multiselect takes `--set features=auth,blog`, a confirm `true`/`false`/`yes`/`no`. `--set` also overrides a version: `--set next=15.0.0`.
- **Without a terminal, or with `--json` or `--yes`,** jig never prompts. Every question takes its default, and if a required one has none, jig fails with `missing_answers`, listing every key still needed.

Every answer, `--set` value and default is checked against its type, options and pattern before anything is written. Answers can't hold newlines or other control characters.

### Variables

In the files listed in `render`, `{{key}}` is replaced by:

- `{{name}}`: the new directory's name
- each answer (a confirm as `true`/`false`, a multiselect comma-joined)
- each resolved version

Only the exact form `{{key}}` with a known key is replaced. Anything else (`{{ key }}`, `{{other}}`, Handlebars or Go templates) is left as it is.

**Quotes and JSON/TOML.** In `.json` and `.toml` files a value is escaped as the inside of a string, so an answer with a `"` or `\` can't close the string it is in. If such a file parsed before its variables were filled in, it must still parse afterwards, or jig stops before writing anything. Put placeholders inside quoted strings. A placeholder outside quotes (`"port": {{port}}`) is not protected by escaping, so constrain that answer with a `select`, a `confirm` or a `validate.pattern`.

### Conditions

`when` is a table of question keys and the values they must have. Every entry must match:

```toml
when = { database = "postgres" }               # a select or text answer
when = { docker = true }                       # a confirm
when = { database = ["postgres", "mysql"] }    # any of these
when = { features = "blog" }                   # a multiselect that includes "blog"
when = { database = "postgres", docker = true }
```

A question that was not asked (its own `when` failed) matches nothing. A question's `when` may only use earlier questions. jig checks that every value is one the question can actually have.

### Conditional files

```toml
[[files]]
path = "docker-compose.yml"   # a file
when = { docker = true }

[[files]]
path = "src/blog"             # a whole directory
when = { features = "blog" }
```

A path is skipped when its rule's `when` fails. Paths with no rule are always copied.

### Versions

```toml
[versions]
payload = { npm = "payload" }                 # tag defaults to "latest"
next = { npm = "next", tag = "canary" }
```

Each entry is resolved from the npm registry's dist-tags when the project is created, and becomes a variable (`{{payload}}`). jig uses `$npm_config_registry` if set, else `https://registry.npmjs.org`. `--set payload=3.0.0` skips the lookup. If the registry can't be reached, jig fails with `version_lookup` and suggests the `--set`.

### Steps

```toml
[[steps]]
run = ["pnpm", "generate:types"]

[[steps]]
run = ["pnpm", "run", "seed", "--db={{database}}", "{{features}}"]
when = { database = "postgres" }
```

Steps run in the new project, in order, after the dependency install and before the initial commit. Each is an argv list with no shell:

- Variables are filled in per argument, so an answer can never add an argument or run as code.
- The program (the first element) can't come from a variable.
- A multiselect standing alone as an argument becomes one argument per selected item (none when nothing was selected).

A step that uses an answer which wasn't asked is an error before anything is written. A failed step stops the remaining steps, skips the initial commit, keeps the files and exits 1 with `step_failed`. `--no-post` skips the install, the steps and the commit.

## Approval

The dependency install can run packages' lifecycle scripts, and steps run whatever they name. So before running anything from a remote source (`gh:`, a git URL) or an added profile, `jig create` shows the source, the commit, the install command and every step, and asks. It asks before writing any files.

- If you decline, the files are still created; the commands are skipped and listed.
- Without a terminal, it fails with `untrusted` unless you pass `--yes` (which approves).
- An approval is remembered as a fingerprint of the source, commit, install setting and steps. Any change to them asks again. Your answers are not part of it.
- Local directories and the built-in stacks need no approval.

See [trust.md](trust.md).

## Adding profiles

Add a profile once and `jig create` offers it by name, as if it were built in:

```bash
jig profile add gh:acme/site-profile     # one profile, or every profile a registry lists
jig profile add gh:acme/profiles alpha   # only these items of a registry
jig profile add ./my-profile --as mine   # a directory in a git repo, under another name
jig profile ls                           # name, commit, source, description
jig profile show mine                    # source, commit, questions, versions, commands
jig profile update [name]                # move to the source's newest commit, showing what changed
jig profile rm mine
jig create mine my-site                  # or `jig create` alone to pick from a list
```

A source is anything `jig create` takes: `gh:owner/repo[/subdir][#ref]`, a git URL (`#ref`, `//subdir`) or a local directory. A local directory must be inside a git repo, because jig pins a commit. Only committed files are added. Credentials in a source URL (`https://user:token@…`) are used for that one fetch and never stored or printed; for a private repo, set up a git credential helper so `update` can fetch it later.

- **Pinned.** `add` records the source and the exact commit, and keeps a copy of the profile's files under `~/.local/share/jig/profiles/<name>/` (`$JIG_DATA_DIR`). `jig create` always uses that copy, so the same profile gives the same project until you update it.
- **Updates show their changes first.** `update` fetches the source's ref again. For each profile that moved, it lists the files added, removed and changed, and the install setting and steps if they changed, then asks before moving the pin. Without a terminal it needs `--yes`. `--dry-run` only shows.
- **Names never clash silently.** `add` refuses a name already used by an added profile, a built-in stack or a `templates.sources` entry (`name_taken`); `--as` picks another. If a `templates.sources` name added later matches a profile, `jig create <name>` refuses to guess until one is renamed.
- **Approval.** An added profile's commands are approved like any remote template's (see [Approval](#approval)), keyed by the profile's name. Updating it to a new commit asks again. `rm` deletes the copy, the record and the approval.

`jig create` with no arguments, in a terminal, lists added profiles, then `templates.sources` names, then built-in stacks.

## Publishing

### One profile

Put `jig-template.toml` at the root of a repo (or a subdirectory) and give it a `name` and `description`. People add it with `jig profile add gh:you/repo` (or `gh:you/repo/path`), or use it once with `jig create gh:you/repo my-app`.

### A registry

To publish several items from one repo, put a `jig-registry.toml` at its root (or at the subdirectory people will add):

```toml
version = 1
name = "acme"
description = "Acme's project profiles"

[[items]]
type = "profile"
name = "site"
path = "profiles/site"        # a directory with its own jig-template.toml
description = "Marketing site"

[[items]]
type = "profile"
name = "api"
path = "profiles/api"
```

| Item key | Meaning |
|----------|---------|
| `type` | What the item is: `profile` here, `provider` for a shared provider. Other types are reserved: a jig that doesn't know one skips it when adding everything, and refuses it (`unsupported_item_type`) when asked for it by name. |
| `name` | Letters, digits, `-` and `_`, unique per type. The name it is added under. |
| `description` | One line, shown by `jig profile ls` and the picker. |
| `path` | Profiles: the item's directory, relative to the index, without `..`. It can't leave the repo, even through a symlink. |
| `kind`, `ops` | Providers: their kind and their op table, added with `jig provider add` (see [providers.md](providers.md#3-install-a-shared-provider)). |

`jig profile add gh:acme/profiles` adds every profile; `jig profile add gh:acme/profiles site` adds one. The schema is [`schema/registry.schema.json`](../schema/registry.schema.json).

### Releasing changes

Users stay on the commit they added until they run `jig profile update`, which shows them what changed. Tag releases (`#v1`) if you want people to pin a line of releases. Any change to the install setting or the steps means everyone approves the profile's commands again, and so does any new commit.

Custom template providers (`--provider`) fill the directory themselves, so manifests don't apply to them.
