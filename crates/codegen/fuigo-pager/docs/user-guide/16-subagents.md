# Subagents and Personas

Subagents are independent child sessions that handle tasks in parallel. Each subagent has its own context window, so the main agent can delegate work (research, implementation, testing, and code review) without consuming its own context. A subagent reports a summary back to the parent when it finishes.

Subagents are enabled by default.

---

## Agents vs Personas

Agents and personas both customize behavior, but they operate at different levels:

| | **Agents** | **Personas** |
|---|---|---|
| **What they configure** | The whole session: model, tools, prompt mode, system prompt | A behavioral overlay added to a subagent's prompt |
| **Scope** | Primary session or subagent | Subagents only |
| **How you set them** | At startup, or with agent definitions (`.md` files in `.fuigo/agents/` or `~/.fuigo/agents/`) | In `config.toml` (`[subagents.personas]`) or `.toml` files under `.fuigo/personas/`; applied during subagent resolution |
| **What they control** | Model, tool availability, prompt body, skills | Tone, output format, task focus, and input/output contracts |
| **Who edits them** | You -- create, delete, or toggle them in the agents modal or by editing files | You -- define custom personas in config or files; bundled personas are read-only |
| **Examples** | `fuigo-build`, `explore`, `plan` | `researcher`, `concise` |

An agent defines the session itself. A persona shapes how a subagent behaves within a session. A subagent always runs as an agent type (for example, `general-purpose`), and resolution can layer a persona on top.

Manage both in the agents modal. Open it with `/config-agents` (alias `/agents`), or open the Personas tab directly with `/personas`. The modal has two tabs: **Agents** and **Personas**.

---

## Disabling Subagents

Disable subagents with an environment variable or the config file:

```bash
export FUIGO_SUBAGENTS=0              # Environment variable
```

```toml
# ~/.fuigo/config.toml
[subagents]
enabled = false
```

---

## How Subagents Work

When the main agent identifies work to delegate, it calls the `spawn_subagent` tool to start a child session. The child runs with:

- Its own context window, independent of the parent
- A toolset determined by its agent type and optional capability mode
- Optional persona instructions applied during resolution

The parent receives the child's output -- usually a summary -- when the child finishes.

---

## Built-in Agent Types

The `spawn_subagent` tool accepts a `subagent_type` parameter that selects the child's role:

| Type              | Description                                          |
| ----------------- | ---------------------------------------------------- |
| `general-purpose` | Default type. Full-capability agent for any task.    |
| `explore`         | Research agent. Searches, reads, greps, and runs shell commands, but does not edit files. Use it for codebase investigation. |
| `plan`            | Planning agent. Explores the codebase and produces a structured implementation plan; does not edit files. |

Project- or user-defined agents can add new types, but never replace a built-in agent: a file whose name or frontmatter `name` is a built-in agent name (these three, or a top-level profile such as `codex` or `fuigo-build`) is ignored. Project agents (`.fuigo/agents/`, `.claude/agents/`) load only in a folder you trust, and plugin agents are callable only from a plugin you trust (an untrusted plugin's agents still list in `/agents`). An agent name must be a single plain name; a path, `..`, a separator or a drive prefix is refused.

---

## Personas

A persona is a named behavioral overlay. Its instructions are injected into the subagent's conversation as a `<system-reminder>`, which shapes tone, output format, and task focus without changing the subagent's agent type, model, or tools.

Define personas in `config.toml` or in `.toml` files:

```toml
[subagents.personas.researcher]
instructions = "You are a thorough researcher. Always cite specific file paths."
description = "Deep investigator."
```

Fuigo discovers file-based personas from these locations, in priority order:

- `.fuigo/personas/*.toml` (project)
- `~/.fuigo/personas/*.toml` (user)
- The bundled personas directory (lowest priority)

Each file defines one persona, and the file name (without the extension) becomes the persona name. Inline `config.toml` personas take precedence over files. Only `.toml` files are discovered.

Manage personas in the Personas tab of the agents modal (`/personas`). Bundled personas are read-only; personas you define are editable.

> **Note:** Fuigo applies personas through subagent resolution and roles, not through a `spawn_subagent` parameter. The main agent does not pass a persona name when it spawns a child.

### Persona Fields

| Field               | Description                                                          |
| ------------------- | ------------------------------------------------------------------- |
| `instructions`      | Inline instruction text applied as the persona layer.               |
| `instructions_file` | Path to an instruction file, loaded at spawn time and merged after `instructions`. |
| `description`       | Short summary shown in the persona catalog. Falls back to the first paragraph of `instructions`. |
| `inputs` / `outputs`| Declared input and output contract (see below).                     |
| `model`             | Model override applied when the persona is used.                    |
| `reasoning_effort`  | Reasoning effort applied when the persona is used.                  |
| `default_isolation` | Default isolation mode (`none` or `worktree`).                      |

### Input/Output Contracts

A persona can declare the inputs it expects and the outputs it produces. The parent agent reads these to know what context to supply and what artifacts to expect. This lets you chain personas, so one persona's output file becomes the next persona's input:

```toml
[[subagents.personas.reviewer.inputs]]
name = "review_file"
io_type = "file"
required = true
description = "Path to the code under review"

[[subagents.personas.reviewer.outputs]]
name = "summary_file"
io_type = "file"
required = false
description = "Path to write review notes"
```

Each field has a `name`, an `io_type` (defaults to `file`), a `required` flag, and a `description`.

### Persona Resolution

When a persona applies, Fuigo resolves the effective model and reasoning effort in this order, highest priority first:

1. Explicit spawn-time override
2. Role default
3. Persona default
4. Parent session

Isolation follows the same order for the first three steps but defaults to `none` (no worktree) rather than inheriting from the parent session.

If a persona is requested but cannot be resolved -- it is not found, has no instructions, or its `instructions_file` is unreadable -- the spawn fails.

---

## Spawning Subagents

The main agent calls the `spawn_subagent` tool. Its parameters:

| Parameter         | Description                                                       |
| ----------------- | ---------------------------------------------------------------- |
| `prompt`          | The full task prompt for the subagent.                           |
| `description`     | A short label for the task (3-5 words).                          |
| `subagent_type`   | The agent type to launch. Defaults to `general-purpose`.         |
| `background`       | Run the subagent in the background and return immediately with a subagent ID. Defaults to `false`. |
| `isolation`       | `none` (shared workspace, the default) or `worktree` (isolated git worktree). |
| `resume_from`     | Continue a completed subagent's conversation. Pass its subagent ID. |
| `cwd`             | Working directory for the subagent. Mutually exclusive with `isolation: worktree`; ignored when `resume_from` is set (the resumed child inherits its source's directory). |

When you run a subagent in the background, retrieve its result later with `get_command_or_subagent_output`.

---

## Capability Modes

Capability mode is not a spawn argument. A child's tools come from its **agent type** and any **role / definition default**. `general-purpose` is unrestricted (`all`). The built-in `explore` and `plan` types are `read-only`.

| Mode         | Read | Write | Execute | Description                                  |
| ------------ | ---- | ----- | ------- | -------------------------------------------- |
| `read-only`  | Yes  | No    | No      | Read, search, and inspect (also web search and LSP); no file edits or shell. |
| `read-write` | Yes  | Yes   | No      | Read, plus create, edit, delete, and move files. No shell. |
| `execute`    | Yes  | Yes   | Yes     | Read, plus run shell commands and background tasks. It can create and overwrite whole files, but has no tool to edit part of a file. |
| `all`        | Yes  | Yes   | Yes     | Unrestricted tool access. Default for `general-purpose`. |

A `read-only` subagent has no tool that edits files, runs commands, or generates images or video. This holds in every permission mode, when it is resumed, and after a model switch. A subagent that may start its own subagents passes its limit on: a child never gets more than the agent that started it.

A `read-only` agent whose file sets `memory:` can still write its own notes. Its editing tools work only inside its memory folder.

The memory folder is named after the agent. An agent with `memory:` whose `name` contains `/`, `\` or `:` still runs, but without notes, and Fuigo shows a notice.

The built-in `explore` and `plan` can also call the MCP tools of the session's servers, for example to read documentation. A capability mode does not know what an MCP tool does: one that changes something asks first like any other MCP call, or runs without a question when the session always approves. Other `read-only` agents have no MCP tools.

---

## Context Inheritance

### resume_from

The `resume_from` parameter lets a new subagent continue where a completed subagent left off, which is useful for multi-stage workflows:

1. Spawn a research subagent to investigate a problem.
2. Spawn a second subagent with `resume_from` set to the first subagent's ID, so it picks up with the full research context.

The new subagent inherits the source's transcript, tool state, and model; its system prompt and tools are re-rendered from the current agent definition. The source must be completed (not running), belong to the current session, and use the same agent type.

### MCP inheritance

Subagents inherit the parent session’s **already-connected** MCP servers by default. That includes local stdio/HTTP servers and plugin-sourced agents (for example `my-plugin:reviewer`). The child discovers and calls those tools with `search_tool` / `use_tool` the same way the parent does.

Control inheritance with agent frontmatter `mcpInheritance`:

| Value | Effect |
| ----- | ------ |
| `all` (default if omitted) | Inherit every parent-connected MCP server |
| `none` | Inherit no parent MCP servers |
| `named: [server, …]` | Inherit only the listed server names |
| `except: [server, …]` | Inherit all parent servers except the listed names |

Example:

```yaml
---
name: research-only
description: Read MCP tools but not internal connectors
tools: search_tool, use_tool, Read
mcpInheritance:
  except:
    - internal-tools
---
```

**Plugin agents** inherit parent MCP the same way. For security they still cannot:

- Declare their own `mcpServers` in agent frontmatter (ignored with a warning)
- Declare hooks in agent frontmatter
- Set `permissionMode: bypassPermissions`

Plugin-bundled MCP servers (plugin `.mcp.json`) still attach to the **parent/session** after the plugin is trusted — they are not a child-only frontmatter declaration. See [Plugins](09-plugins.md) and [MCP Servers](07-mcp-servers.md).

---

## Isolation: Worktree Mode

For tasks that modify files, run a subagent in an isolated git worktree with `isolation: worktree`. This keeps the child's edits from conflicting with the parent's:

- The subagent works in its own copy of the working tree.
- Its changes stay isolated from the parent until you merge them.
- The subagent's result includes the worktree path.
- If the worktree can't be made (the folder is not in a git repository, or the `strict` or `minimal` sandbox is on, which can't write `~/.fuigo/worktrees`), the subagent works in the shared folder and its result starts by saying so.

Fuigo manages worktrees through the `fuigo/git/worktree/*` extension methods, including an apply operation that merges changes back into the main working directory.

The apply operation (`fuigo/git/worktree/apply`, mode `overwrite` or `merge`) answers with a `status`:

- `success`: every change was applied; `files` lists them. Submodule pointers and changes to a file's mode alone are
  not applied.
- `conflicts`: main changed a file the worktree also changed. Those files are listed in `conflicts` and left as they
  are in main. In `overwrite` mode this happens only for a worktree with no record of what it started from (one
  made by an older version, by plain `git worktree add`, or by Fuigo from a worktree that has no record itself).
  `merge` also reports a conflict for any file with uncommitted changes in main that the worktree changed
  differently.
- `failed`: some files could not be read, written or deleted. They are listed in `failed` with the error; `files`
  were applied and `conflicts` left alone.

Before apply replaces or deletes a file in main that differs from main's last commit, it saves the old content in the
repository, under a ref in `refs/fuigo/apply-saved/`, and lists the file in `saved`: run the entry's `restore` command
(`git cat-file blob <id>`) in the main checkout to print the old content, with `> <file>` to write it to a file. Windows
PowerShell 5 re-encodes redirected output, so redirect in `cmd`. If it cannot be saved, the file is left alone and
listed in `failed`. A file stored through a filter program such as Git LFS never matches what git stores, so `merge`
reports a conflict for it and `overwrite` saves the whole file each time it replaces it.

`git push --mirror` pushes the saved refs with everything else. List them with
`git for-each-ref refs/fuigo/apply-saved` and delete one with `git update-ref -d <ref>`.

A conflict side (`base`, `ours`, `theirs`) is `null` when the file is absent on that side, or when it is not text: then
`binary` is `true`. `base` is also `null` when the worktree started from an uncommitted copy of main's file. A client must not show `failed` or `conflicts` as success, and must not read a `null` side as a
delete when `binary` is set. Files main edited after the worktree was made, and that the worktree left alone, are never
touched. Symlinks are applied as symlinks. A file whose path in main passes through a symlinked folder, and a
symlink that leads outside the main checkout, are not applied: they are listed in `failed`. Each symlink is checked by
itself, when it is applied, so two of them together can still lead outside; apply never writes through one. A folder
that the worktree replaced with a file or a symlink is listed in `failed` too, and the files main has in it stay. A worktree applies only to the
repository that registered it (for a standalone clone, the one Fuigo made it from); any other is refused, and so is a
main repository that is bare.

---

## Configuration

### Per-Type Toggles and Model Overrides

Disable specific agent types, or route them to a different model:

```toml
[subagents.toggle]
explore = true                       # default -- omit to keep enabled
plan = false                         # disable the plan subagent

[subagents.models]
explore = "grok-4.6"                 # route explore to a specific model
```

Per-type model overrides apply for any parent. Without an override, a subagent inherits the parent's model. If that model is unavailable, the subagent stops and tells the parent which model to replace. If only the agent's own file names a model that is unavailable or excluded by `allowed_models`, the subagent runs on the parent's model and a notice says so.

### Locking Subagents to the Parent Model

The `task` tool normally offers the agent a `model` argument, and its description lists the model names it may pick when you explicitly ask for one. To keep every subagent on the parent's model, set:

```toml
[features]
subagent_model_inheritance = true    # or FUIGO_SUBAGENT_MODEL_INHERITANCE=1
```

With it on, the `task` tool has no `model` argument and no model list, and a call that passes a model anyway is refused before any subagent starts. The setting is read when a session starts, so a change applies to the next session. Per-type `[subagents.models]` overrides and persona models that you configured yourself still apply.

### Custom Roles and Personas

Define custom roles with their own capability and model defaults:

```toml
[subagents.roles.researcher]
description = "Deep research agent"
default_capability_mode = "read-only"
model = "grok-4.6"
prompt_file = ".fuigo/prompts/researcher.md"
```

Define custom personas with behavioral instructions:

```toml
[subagents.personas.concise]
instructions = "Be concise. No filler words."
# instructions_file = ".fuigo/personas/concise.md"  # or load from a file
```

Fuigo also discovers roles from `.fuigo/roles/*.toml` and personas from `.fuigo/personas/*.toml`. Inline `config.toml` definitions take precedence over files.

---

## The Tasks Pane (TUI)

Fuigo shows running and finished work in side panes on the agent screen:

- Press `Ctrl+G` to toggle the tasks pane, which lists active and completed subagents and background commands with their status.
- Press `Ctrl+T` to toggle the separate todo pane.

To view the available agent types and personas, open the command palette with `Ctrl+P` and choose **Manage Agents** (`/config-agents`).

Subagents appear at the top of the tasks pane in their own collapsible "Subagents" group.

The pane also lists the session's goal (group "Goal") and the sessions forked from this one that are still open (group "Forks"). Press `x` on the goal to pause it (while the agent is working it stops the turn, which pauses the goal), or on a fork to close its tab. A fork whose turn is running is stopped first; a fork with an unsent draft asks for a second `x`.

---

## Viewing Subagents in the TUI

Subagents appear in several places in the interactive TUI:

### Scrollback (parent conversation history)

When a subagent is spawned, a compact lifecycle block is added to the *parent's* scrollback:

- `Subagent running: "do the thing" (Implementer · grok-4.6) · Thinking`
- Or for background subagents: `Subagent started: "..."`

While running, the block shows a live activity suffix (e.g. "Running: cargo test", "Compacting", "Retrying (2/3)") pulled from the child's turn tracker. The bullet animates (or is colored) according to state.

Press **Enter** (or Ctrl-F) on the block to open the subagent's full transcript.

For blocking subagents the single entry updates its bullet color when the child finishes. For background ones, a follow-up `Subagent completed/failed/cancelled in Xs: "..."` block is appended.

### Tasks pane (Ctrl+G)

As noted above — grouped under "Subagents", with spinners, elapsed times, and quick access to kill or inspect.

### Fullscreen framed view (the child transcript)

When you open a subagent (from a scrollback block or the tasks pane), the parent view is replaced by a bordered frame containing the child's full transcript:

- Title bar inside the frame: status icon (spinner / ✓ / ✗), label + bold description + model, optional "resumed"/"forked" badge, live activity · elapsed time, and [✗] close button.
- The child's own scrollback, thinking, tool calls, and (limited) prompt area render inside the frame.
- Subagent views are largely observational — you generally cannot send new top-level prompts directly to them the way you can a parent session.

Use `q`, `Esc`, or click the close button to pop back to the parent view. The parent's scrollback continues to show the subagent's status.

---

## Depth Limits

By default only the top-level session spawns subagents: `subagents.max_depth` (env `FUIGO_SUBAGENTS_MAX_DEPTH`) defaults to `1`, and a first-level subagent gets no `task` tool. The top-level session is depth 0 and each child is its parent's depth plus one; a child keeps the `task` tool only while its depth is below `max_depth`.

- `max_depth = 1` (the default): no nesting.
- `max_depth = 2` or more: nesting is on, and a first-level subagent may spawn its own subagents. Each nested spawn carries its real depth, so `max_depth` bounds every level.
- Values below 1 are clamped to 1, so the top-level session can always spawn. An explicit `1` is kept at every tier (env, `config.toml`, remote settings).

A subagent at depth 1 or deeper may make at most `subagents.max_spawns_per_agent` spawns over its life (env `FUIGO_SUBAGENTS_MAX_SPAWNS`, default `8`); the next one fails with a message saying the budget is spent. The top-level session and scheduled-loop children are not capped, so the budget never applies at the default `max_depth = 1`.

Subagents started by a workflow never get the `task` tool, whatever `max_depth` says: the workflow's own agent budget governs them. A scheduled-loop child runs at depth 0 and keeps it, as a top-level session does.

---

## When to Use Subagents

**Good use cases:**

- Researching a codebase while the parent continues other work
- Running tests in parallel while the parent implements changes
- Reviewing generated changes before you commit them
- Delegating independent tasks that do not depend on each other

**When not to use:**

- Simple tasks that the parent can handle directly
- Tasks that require tight back-and-forth with the user, since a subagent runs autonomously and isn't suited to interactive exchanges
- Tasks where the context setup cost exceeds the parallelism benefit
