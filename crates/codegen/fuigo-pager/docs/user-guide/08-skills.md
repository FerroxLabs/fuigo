# Skills

Skills are reusable prompt packages that extend Fuigo with task-specific instructions. They let you capture a repeatable procedure once, instead of re-explaining it each session. Project skills and commands load only in trusted folders; skills in `~/.fuigo/` always load (see [Folder Trust in Headless Runs](14-headless-mode.md#folder-trust-in-headless-runs)).

---

## What Are Skills?

A skill is a directory that contains a `SKILL.md` file. Its markdown body tells Fuigo how to handle a specific type of task: step-by-step instructions, conventions, and tool-usage patterns.

Use a skill for a repeatable procedure that's too specific for AGENTS.md but too long to retype. Fuigo activates a skill only when it applies to your current task.

---

## Skill Locations

Fuigo discovers skills from these directories, in priority order:

| Location | Scope | Priority | Notes |
|----------|-------|----------|-------|
| `./.fuigo/skills/`, `./.fuigo/commands/` | Local (CWD) | Highest | Current directory skills / legacy command markdown |
| `<repo_root>/.fuigo/skills/`, `…/commands/` | Repo | Medium | Shared across the repo |
| `~/.fuigo/skills/`, `~/.fuigo/commands/` | User | Lowest | Personal skills for all projects |
| `~/.claude/skills/`, `~/.claude/commands/` | User | Lowest | Claude Code compatibility (configurable) |
| `./.claude/skills/`, `./.claude/commands/` | Local / Repo | High | Project Claude skills and legacy custom slash commands |
| `~/.cursor/skills/` | User | Lowest | Cursor compatibility (configurable) |
| `./.cursor/skills/` | Local / Repo | High | Project Cursor skills (when cursor compat skills are enabled) |

Fuigo deduplicates skills by name -- a higher-priority location overrides a lower one. Fuigo also scans `.agents/skills/` (and `commands/`) at each tier (alongside `.fuigo/`) and walks every directory between your working directory and the repo root.

Project skills, commands and agents stay inside the project: under a project `.fuigo/`, `.agents/`, `.claude/` or `.cursor/` folder, a skill folder, `SKILL.md`, command or agent file that is a symlink to somewhere outside the folder that config folder belongs to is skipped, so a repository cannot link an arbitrary file on your machine into the prompt. Plugin skills are held to their plugin folder the same way (see [Plugins](09-plugins.md#trust-and-security)). Skills in your own folders (`~/.fuigo/`, `~/.claude/`, `~/.agents/`, `~/.cursor/`, `[skills] paths`) still follow symlinks wherever they point, since you put them there. A symlink loop is walked once. The folder is checked again on the file actually opened each time a skill is read, so a symlink swapped in after the skill was listed is refused; the same applies to a project's `AGENTS.md`, `CLAUDE.md` and `rules/` files, which must resolve inside the repository (or the folder you run in outside one), to project agent memory (`.fuigo/agent-memory/` and `.fuigo/agent-memory-local/`), to `.fuigo/tool-guidance.toml`, to `.cursor/rules/` files picked up when a file is read, to project subagent roles and personas (`.fuigo/roles/`, `.fuigo/personas/`) and the prompt files they name, and to project workflows (`.fuigo/workflows/`). A project agent-memory folder that is a symlink, or sits under one (from `.fuigo` down), is not used as memory at all, wherever the link points. Each project or plugin folder is resolved once, when it is found or the session starts, and stays the boundary: replacing the folder itself with a symlink later does not move it. On a system where Fuigo cannot ask the operating system where an opened file really is (a Unix other than Linux or macOS), project and plugin files are not read at all rather than read unchecked. Beyond those checks (which refuse a link that is already in place when a file is read), containment is not a defence against a program racing Fuigo's reads while it runs, such as swapping a folder for a link between the check and the read: that takes running something on your machine, which the folder trust gate governs (in an untrusted folder every shell command asks first).

Flat `*.md` files under a `commands/` directory become user-invocable slash commands (filename stem = command name), matching Claude Code's legacy custom-command layout.

Skill and command discovery does **not** use `.gitignore`. Paths under known skill roots (`.fuigo/`, `.agents/`, `.claude/`, `.cursor/`) always load when present on disk — teams often ignore `.claude/**` as local-only config while still expecting `/frontend`-style project commands to work. To hide a skill, use `[skills] ignore` in config (not repo ignore rules).

Fuigo scans the Claude, Cursor, and vendor-neutral `.agents/` skill directories by default. To stop scanning one, set its `skills` cell to `false` under `[compat.cursor]`, `[compat.claude]`, or `[compat.agents]` in `~/.fuigo/config.toml`, or set the `FUIGO_CURSOR_SKILLS_ENABLED`, `FUIGO_CLAUDE_SKILLS_ENABLED`, or `FUIGO_AGENTS_SKILLS_ENABLED` environment variable to `false`. See [Configuration](05-configuration.md#harness-compatibility) for details. Fuigo always filters out known vendor-shipped default skills (such as Cursor's `shell`, `canvas`, and `statusline`), regardless of these settings.

### Additional Skill Directories

Add directories, exclude paths, or disable individual skills via `[skills]` in `~/.fuigo/config.toml`:

```toml
[skills]
paths = ["~/my-team-skills"]          # Additional directories to scan
ignore = ["~/my-team-skills/wip"]     # Paths to exclude
disabled = ["wip-skill"]              # Skill names to keep listed but inactive
```

Each entry in `paths` is a `SKILL.md` file or a directory that Fuigo walks recursively. Both `paths` and `ignore` support `~` expansion.

Ignoring a symlink skips only that path. If the same skill is available through `~/.agents/skills` or another configured path, Fuigo still lists it once. Ignoring the real folder hides its skills even through symlinks.

`disabled` takes skill names. Disabled skills stay in the list but are excluded from the system prompt and cannot be invoked.

---

## Creating a Skill

### Directory Structure

Each skill lives in its own directory with a `SKILL.md` file:

```
~/.fuigo/skills/
  commit/
    SKILL.md
  review-pr/
    SKILL.md
  deploy/
    SKILL.md
```

### SKILL.md Format

A skill file has YAML frontmatter followed by markdown instructions:

```markdown
---
name: commit
description: Create well-formatted git commits following conventional commit standards. Use when the user wants to commit changes or asks for /commit.
---

# Git Commit Skill

Review staged changes and create a commit with a clear, conventional message.

## Steps

1. Run `git diff --staged` to see changes
2. Summarize what changed and why
3. Create commit message following conventional commits format
4. Run `git commit -m "..."` with the message
```

### Core Frontmatter Fields

| Field | Description |
|-------|-------------|
| `name` | Skill identifier. Use lowercase letters, digits, and hyphens, up to 64 characters. Fuigo normalizes spaces and underscores to hyphens. If you omit `name`, Fuigo uses the skill's directory name. |
| `description` | What the skill does and when to use it. Fuigo reads this to decide whether to invoke the skill. If you omit it, Fuigo uses the first paragraph of the body. |

Write a specific `description`. It determines when Fuigo invokes the skill automatically. Name the trigger phrases and use cases.

### Optional Frontmatter Fields

Multi-word frontmatter keys use kebab-case (single-word keys like `model` are written as-is).

| Field | Description |
|-------|-------------|
| `when-to-use` | Trigger phrases for automatic invocation, kept separate from `description`. |
| `allowed-tools` | Tools the skill uses, as a YAML list or a comma- or space-separated string. |
| `argument-hint` | Hint text shown in the slash-command autocomplete (for example, `commit message`). |
| `user-invocable` | Whether you can run the skill as a slash command. Defaults to `true`; set `false` to hide it from slash commands. (To stop the model from invoking a skill, set `disable-model-invocation` instead.) |
| `disable-model-invocation` | When `true`, only your slash command runs the skill -- the model cannot invoke it automatically. Defaults to `false`. |
| `context` | Set to `fork` to run the skill in a separate subagent. Skills run inline by default. |
| `agent` | Subagent type for a forked skill. Defaults to `general-purpose`. |
| `background` | Set to `true` for a forked skill to return a task ID as soon as the task registers. Defaults to `false`. |
| `model` | Model override for running the skill. |
| `effort` | Reasoning-effort override. |
| `license` | License identifier (for example, `Apache-2.0`). |
| `compatibility` | Environment requirements (for example, `Requires git, docker, jq`). |
| `metadata` | Arbitrary string key-value pairs. Fuigo promotes `metadata.author` and `metadata.short-description` for display. |

---

## Creating Skills with /create-skill

The `/create-skill` command walks you through building a new skill interactively. Fuigo asks what you want, drafts the files, and writes them to disk.

### How It Works

When you run `/create-skill`, Fuigo:

1. **Gathers requirements.** Fuigo asks for the skill name, the scope to save it under, and a description of the workflow you want to capture. Use a name with lowercase letters, digits, and hyphens (2–64 characters, starting and ending with a letter or digit).

2. **Drafts the description.** Fuigo writes a `description` that states what the skill does, the phrases that trigger it, and the slash command name. You approve or edit the draft before continuing.

3. **Creates the skill directory.** Fuigo creates the `<scope>/.fuigo/skills/<name>/` directory, plus `scripts/` or `references/` subdirectories when the skill needs them.

4. **Writes SKILL.md.** Fuigo writes the frontmatter (`name` and `description`) and a markdown body of instructions, along with any supporting files.

5. **Verifies and confirms.** Fuigo reads the file back, confirms it wrote correctly, and tells you how to run the skill.

### Choosing a Scope

Fuigo asks where to save the skill:

- **Project** (`<repo_root>/.fuigo/skills/<name>/`) -- available only in this repository and shareable with teammates through version control. Fuigo recommends this scope inside a git repository.
- **User** (`~/.fuigo/skills/<name>/`) -- available across all your projects.

To distribute a skill to a whole team or organization, package it in a plugin and publish it through a marketplace. See [Create your own marketplace](09-plugins.md#create-your-own-marketplace) and [Distribute across an organization](09-plugins.md#distribute-across-an-organization).

The new skill appears in the slash menu within a few seconds, because Fuigo reloads skills when files change on disk.

---

## Using Skills

### Run a Skill by Name

Each skill is a slash command named after the skill. Run one by typing its name:

```
/commit              # Runs the "commit" skill
/review-pr           # Runs the "review-pr" skill
```

By default, running a skill loads its instructions into the conversation and directs the model to follow them. To pass arguments, type them after the name:

```
/commit fix the build
```

To browse your skills, type `/` to open the slash-command menu. Fuigo lists every built-in command and skill and filters them as you type. To list skills from the command line instead, run `fuigo inspect` (see [Viewing Skill Details](#viewing-skill-details)).

### Pass arguments and run a skill in the background

In the skill body, `$ARGUMENTS` or `${ARGUMENTS}` expands to everything after the command name. Use `$ARGUMENTS[0]`, `${ARGUMENTS[0]}` or `$0` for the first whitespace-separated argument. Counting starts at zero. If the body has no argument placeholder, Fuigo appends the arguments at the end.

For example, save this as `.fuigo/skills/check-files/SKILL.md` and run `/check-files src docs`.

```markdown
---
name: check-files
description: Check that the docs match the code.
context: fork
agent: explore
background: true
---
Compare the code in `${ARGUMENTS[0]}` with the documentation in `${ARGUMENTS[1]}`.
Report any discrepancies.
```

The subagent receives the expanded instructions. Your conversation gets a background notice with the task ID. Omit `background` to wait for the result. The usual task permissions and nesting limits apply. User and model slash commands and OpenCode's `skill` tool (with optional `args`) can start a fork. Reading a skill file directly keeps the instructions inline.

### Qualified Names

When a skill's name collides with another skill or a built-in command, Fuigo keeps **both** invocable. The built-in keeps the bare name (`/login`, `/compact`, …). The skill is advertised under a qualified name prefixed by its scope -- `local:`, `repo:`, `user:`, or the plugin name:

```
/local:commit        # The "commit" skill from ./.fuigo/skills/
/user:commit         # The "commit" skill from ~/.fuigo/skills/
/acme:login          # A plugin skill named "login" (built-in /login is unchanged)
```

Typing `/login` in the slash menu shows both rows, with a right-aligned **built-in** or **skill · plugin-name** badge so you can tell them apart. Rename the skill (or its directory) if you want the bare `/name` for the skill instead.

`fuigo inspect` tags colliding skills with `[collides with /login → /acme:login]`.

### Automatic Invocation

Fuigo can invoke a skill on its own when it recognizes a relevant task. Fuigo matches your prompt against the skill's `description` and `when-to-use` fields, so write both to describe the triggering situation.

For example, if a skill's description says "Use when the user wants to commit changes," then saying "commit my changes" can trigger that skill automatically. To require an explicit slash command and prevent automatic invocation, set `disable-model-invocation: true` in the frontmatter.

---

## Viewing Skill Details

Run `/context` to see the estimated token cost of the skills listing and each visible skill's entry. The total includes shared listing text. If the listing runs out of space, the skill count still includes qualifying skills that did not fit. Only displayed entries get individual estimates. These rows describe the listing, separate from the cost of loading a skill body.

Run `fuigo inspect` to see every skill Fuigo discovers, along with the rest of your configuration:

```bash
fuigo inspect          # Human-readable summary
fuigo inspect --json   # Machine-readable report
```

In the human-readable output, the Skills section lists each skill's name and its source -- `project`, `user`, `bundled`, `config` (a `[skills].paths` entry), `server` (skills synced from the skill store in managed workspaces), or `plugin: <name>`. Fuigo tags any skill disabled via `[skills].disabled` or from a disabled vendor surface with `[disabled]`.

The report honors your `[skills]` config the same way a live session does: skills from `paths` are listed, skills under an `ignore` prefix are hidden, and skills named in `disabled` stay listed but tagged `[disabled]`.

The `--json` report includes the full detail for each skill: its `name`, `description`, `source` (with the path to the SKILL.md file), and `userInvocable` flag. Skills whose bare slash name is contested — by a built-in command or by another skill — also include `collidesWith` (the contested name) and `invocableAs` (the qualified command to type).

---

## Built-in Skills: review, ship, steward

Fuigo ships three skills inside the binary and writes them to `~/.fuigo/bundled/skills/` when a session starts: `review`, `ship` and `steward` ([Review and Ship](04-slash-commands.md#review-and-ship)). They are bundled skills, so a local, repo or user skill with the same name replaces them; put per-repository watch instructions in `.fuigo/skills/steward/SKILL.md` (or `.claude/skills/steward/SKILL.md`) to override `/steward` for that project. Fuigo rewrites the bundled copies when a new version changes them, so edit an override, not the bundled file. `ship` and `steward` set `disable-model-invocation: true`: only a line you type starts them.

---

## Bundled and Plugin Skills

Fuigo distributes platform skills separately from your personal skills. Bundled skills are cached under `~/.fuigo/bundled/skills/`; Fuigo never writes them into `~/.fuigo/skills/`. A same-named local, repo, or user skill overrides the bundled copy. `fuigo inspect` labels each definition by its actual source. (A plugin skill of the same name does not override a native skill; it stays available under its qualified `plugin:name` form.)

Skills can also come from plugins. When you install a plugin that includes skills, they appear alongside your user and project skills. `fuigo inspect` labels each plugin-provided skill with its source as `plugin: <name>`.

See the [Plugins guide](09-plugins.md) for more on installing plugins that provide skills.

---

## Discovery Budget

Skills are discovered when a session starts. The scan runs off the async runtime and is capped at
**5 seconds**; the result is cached for the life of the process and reused by later sessions whose
working directory, skills config and skill roots are unchanged. The cache checks every directory
the scan walks and every `SKILL.md` and command file it reads, at any depth and under every root
(project, user, `[skills].paths`, and injected server/bundled directories), so adding, removing,
renaming or editing a skill forces a fresh scan. `/skills reload` also drops the cache outright.

If the scan overruns its cap — a network-mounted or very large skills tree — the session starts
with whatever was already cached (nothing, the first time), and the reload path and the file
watcher fill the rest in shortly after. The scan that overran is not thrown away: it keeps running
and populates the cache for the next session, and sessions that start meanwhile wait on it instead
of launching a second scan of the same tree. Raise or lower the cap with
`FUIGO_SKILLS_DISCOVERY_TIMEOUT_MS` (milliseconds; unset or unparsable keeps the 5-second default).

## Best Practices

1. **Write specific descriptions.** The description drives automatic invocation. "Create git commits" is too vague; "Create well-formatted git commits following conventional commit standards. Use when the user wants to commit changes or asks for /commit." works better.

2. **Include concrete steps.** Skills work best when they give Fuigo a clear, ordered procedure to follow.

3. **Reference tools by name.** When a skill relies on specific tools (such as `run_terminal_command` or `search_replace`), name them so the model knows what to use.

4. **Keep skills focused.** Write one skill per workflow. A "deploy" skill and a "rollback" skill work better than a single "deploy-and-rollback" skill.

5. **Version-control project skills.** Commit `.fuigo/skills/` to your repository so the whole team benefits. User skills in `~/.fuigo/skills/` stay personal and unshared.

6. **Test by running it.** Invoke `/name` and confirm the skill works before you rely on automatic invocation.
