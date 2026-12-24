# Hooks

Hooks let you run a script or send an HTTP request at key moments in a Fuigo session. Use them to automate tasks, enforce safety checks, log activity, send notifications, and integrate your own tools.

---

## What Are Hooks?

A hook runs a command, sends an HTTP request, calls an MCP tool, or asks a model or read-only agent to evaluate an event. Hooks can:

- **Block actions**: A `PreToolUse` hook can deny a dangerous command before it runs.
- **Keep the agent working**: A `Stop` hook can block the agent from finishing its turn until a condition holds (e.g. the test suite passes) and feed the reason back to the model.
- **React to events**: A `PostToolUse` hook can log every tool execution to a file.
- **Correct a call after it ran**: A `PostToolUse` hook can tell the model what a tool result means, or replace the output the model reads — redact a secret, trim a wall of log lines — while the real result stays on the record.
- **Set up context**: A `SessionStart` hook can export environment variables or run setup scripts.

---

## Common Use Cases

- **Safety guards**: Block commands such as `rm -rf /` before they run.
- **Audit logging**: Record tool use and sessions to a file or external service.
- **Notifications**: Send a message when a task finishes.
- **Auto-formatting**: Run `cargo fmt` or `prettier` after edits.
- **Environment setup**: Export variables at session start.
- **Custom workflows**: Trigger builds, tests, or deployments on specific events.

---

## Quick Start

1. Create the hooks directory:

   ```sh
   mkdir -p ~/.fuigo/hooks
   ```

2. Create a hook file, e.g. `~/.fuigo/hooks/session-start.json`:

   ```json
   {
     "hooks": {
       "SessionStart": [
         {
           "hooks": [
             { "type": "command", "command": "echo 'Fuigo session started in '$(pwd)" }
           ]
         }
       ]
     }
   }
   ```

3. Start (or restart) a Fuigo session. The hook runs automatically on `SessionStart`.

4. Press `Ctrl+L` on non–VS Code family terminals (or run `/hooks` anywhere — preferred on VS Code family) and check the Hooks tab to confirm it loaded.

---

## Hook Locations

Hooks are discovered from several places (all are merged):

| Scope | Path | Trusted? | Notes |
|-------|------|----------|-------|
| Global | `~/.fuigo/hooks/*.json` | Requires trust (headless: always) | Personal hooks |
| Global | `~/.claude/settings.json` (and `settings.local.json`) | Requires trust (headless: always) | Claude Code compatibility (configurable) |
| Global | `~/.cursor/hooks.json` | Requires trust (headless: always) | Cursor compatibility (configurable) |
| Project | `<project>/.fuigo/hooks/*.json` | Requires trust | Per-repo automation |
| Project | `<project>/.claude/settings.json` (and `settings.local.json`) | Requires trust | Claude compatibility (configurable) |
| Project | `<project>/.cursor/hooks.json` | Requires trust | Cursor compatibility (configurable) |
| Config | `~/.fuigo/config.toml` | Requires trust (headless: always) | Your hooks alongside the rest of your config |
| Config | `managed_config.toml` (`/etc/fuigo`) | Always (managed) |
| Config | `managed_config.toml` (`$FUIGO_HOME`) | Requires trust (headless: always) | Organization-distributed hooks (server-synced and on-device) |
| Config | `requirements.toml` (system) | Always (managed) |
| Config | `requirements.toml` (`$FUIGO_HOME`) | Requires trust (headless: always) | Organization-distributed hooks in the requirements layer |
| Plugin | Bundled inside installed plugins | Per-plugin, and requires trust | Shared team hooks |

Config-file hooks live in the same TOML your organization already controls; see [Hooks in Config Files](#hooks-in-config-files) for the format. The compatible vendor hook sources are scanned by default. To disable scanning for a specific vendor, set `[compat.<vendor>] hooks = false` in `~/.fuigo/config.toml` or the corresponding environment variable. See [Configuration](05-configuration.md#harness-compatibility) for details.

**Trusting a project**: one folder trust decides which hooks run. The first time you open a folder, Fuigo asks whether to trust it; until you do, its project hooks are skipped. Grant trust by answering yes to the folder-trust question, running `/trust` (alias of `/hooks-trust`, in ACP clients), launching with `--trust`, or listing the folder in `[folder_trust] trusted_folders` in your own `~/.fuigo/config.toml`; the decision is recorded in the folder-trust store (`~/.fuigo/trusted_folders.toml`), the one trust that governs repo-local MCP/LSP servers and the folder's shell commands too (see [Folder trust](22-permissions-and-safety.md#folder-trust)). This prevents untrusted repos from running arbitrary code.

**Untrusted folders**: until you trust a folder, an interactive session runs only managed hooks from your organization (the root-owned `requirements.toml` and `managed_config.toml` under `/etc/fuigo`, and the MDM requirements layer). Your own hooks (`~/.fuigo/hooks`, `~/.claude`, `~/.cursor`, and the `[hooks]` in your `config.toml`, `$FUIGO_HOME/managed_config.toml` and `$FUIGO_HOME/requirements.toml`), project hooks, plugin hooks and agent hooks all stay off, and Fuigo logs one line per folder saying so. Run `/hooks-trust` (or launch with `--trust`) to turn them on. A headless (`-p`) session has nobody to ask, so the same folder trust applies with one difference: your own hooks run; project, plugin and agent hooks still wait for folder trust there. That is the whole rule: trusted folder, every tier; untrusted folder, managed hooks (plus your own in a headless run).

Because hooks are unified under folder-trust, a `--trust` / `/hooks-trust` grant trusts the whole folder for **MCP, LSP, hooks, `.envrc`, permission rules, project instructions, project skills and shell commands** together, and covers subdirectories of the same repository and its worktrees (linked worktrees and the ones `fuigo -w` makes). A nested git checkout under that folder that is not a submodule is a separate workspace and is not covered. Conversely, disabling folder-trust (`FUIGO_FOLDER_TRUST=0` or `[folder_trust] enabled = false`) ungates those surfaces together.

**Embedding apps**: an app that runs Fuigo can set `FUIGO_MANAGED_HOOKS_ONLY` (any non-empty value except `0`) to get the same result as `allow_managed_hooks_only = true` for one process, without touching any file. Only hooks from `/etc/fuigo/managed_config.toml` and `/etc/fuigo/requirements.toml` run; every other hook is skipped and shows as "only managed hooks run (FUIGO_MANAGED_HOOKS_ONLY)". It can only tighten: it never lifts a pin your organization set. See [Embedding Fuigo](14-headless-mode.md#embedding-fuigo).

---

## Hook Events

Use `/hooks` to check which handlers loaded, their source files and timeouts, and any warnings about imported events or fields. Empty hook files are ignored.

| Event | When it fires | Blocking? |
|-------|---------------|-----------|
| `SessionStart` | A session starts (`source` is `startup`) or is resumed from disk (`resume`). Does not fire for a subagent's own session. | No, but it can add `additionalContext` for the model |
| `UserPromptSubmit` | You submit a prompt. | Yes: can block the prompt, or add `additionalContext` for the model |
| `PreToolUse` | A tool is about to run. | Yes: can deny |
| `PostToolUse` | A tool finishes running (including a built-in logical error such as a non-zero `run_terminal_command` exit; a dispatch failure or an MCP error result fires `PostToolUseFailure` instead). | No, but it can feed the model feedback and replace the output the model sees |
| `PostToolUseFailure` | A tool fails to dispatch, or an MCP tool returns an error result. | No, but it can feed the model `additionalContext` |
| `PermissionDenied` | The permission system denies a tool call. | No |
| `PermissionRequest` | A permission prompt is about to be shown for a tool call. | Yes: can answer the prompt (allow or deny) instead of you |
| `Stop` | An agent turn ends on a genuine completion (an interrupt fires `StopCancelled` instead). | Yes: can block the stop |
| `StopFailure` | A turn ends because of an API error. | No |
| `StopCancelled` | Runs instead of `Stop` when a turn ends without completing: a user interrupt (Ctrl+C / a client stop), a declined permission prompt, the `--max-turns` limit, or a no-progress bail-out. | No |
| `Notification` | User-attention events (`idle_prompt`, `permission_prompt`, `task_complete`, …). | No |
| `SubagentStart` | A subagent starts. | No, but it can add `additionalContext` for the subagent |
| `SubagentStop` | A subagent's turn ends (fires once, in the subagent, with stop decision control). | Yes: can block the stop |
| `PreCompact` | Conversation compaction is about to run. | Yes: can block the compaction or add instructions for the summary |
| `PostCompact` | Conversation compaction completes. | No |
| `PostToolBatch` | A batch of tool calls finishes. | Can end the turn before the next model call |
| `CwdChanged` | The main conversation’s shell changes directory. | No |
| `FileChanged` | A watched path changes. The matcher tests the file name. | No |
| `PreModelSwitch` | A model switch is requested. | Can deny or ask for confirmation. A timeout blocks the switch. |
| `PostModelSwitch` | The model changes. | No |
| `WorktreeCreate` | Fuigo needs a fresh worktree. | Supplies the directory or fails creation |
| `WorktreeRemove` | You ask Fuigo to remove a hook-created worktree. | The hook handles removal |
| `SessionEnd` | The session ends. Carries `subagentType` for a child session, so a host can tell a child's teardown from its own. | No |

`SubagentEnd` is accepted as an alias for `SubagentStop`. `PreToolUse` can block a tool call, `PermissionRequest` can answer a permission prompt (see [PermissionRequest Decision Control](#permissionrequest-decision-control)), `UserPromptSubmit` can block a prompt or add context for the model (see below), `PreCompact` can block a compaction or steer its summary (see [PreCompact Decision Control](#precompact-decision-control)), and `Stop`/`SubagentStop` can block the agent from stopping (see [Stop Decision Control](#stop-decision-control)). `PostToolUse` runs too late to block anything, but its stdout is read: it can feed the model feedback and replace the tool output the model sees (see [PostToolUse Output](#posttooluse-output)).

`Interrupt` is an alias for `StopCancelled`. Its `cancelled_by` field identifies the user, runtime, or an unknown source. Fuigo accepts `PreSkillShellCommand` for compatibility and warns that it never fires. Skill commands run through the regular tool hooks.

### Worktree creation and removal

Use `WorktreeCreate` to provide your own checkout for a new worktree, a worktree fork or resume, or an isolated subagent. For example, put this in a trusted project’s `.fuigo/hooks/worktree.json` and supply the two scripts.

```json
{
  "hooks": {
    "WorktreeCreate": [{"hooks": [{"type": "command", "command": "bin/create-checkout"}]}],
    "WorktreeRemove": [{"hooks": [{"type": "command", "command": "bin/remove-checkout"}]}]
  }
}
```

The first enabled creator receives the worktree label in `name`. Its last nonempty line of standard output must name an existing directory. Relative paths start at the hook’s working directory. A command may return a sibling checkout. Absolute paths from commands cannot contain `.` or `..` segments. HTTP and MCP handlers return `{"hookSpecificOutput":{"worktreePath":"copies/demo"}}` and must stay inside the repository, including through symlinks.

Choose a directory that neither equals nor contains the source workspace. Avoid Fuigo’s managed worktree directories and any overlap with a registered worktree or Grove destination. A failed hook or invalid path stops creation. An isolated child never falls back to the shared workspace after a hook failure.

Fuigo keeps these folders after a failed fork, cancellation or subagent completion. Automatic cleanup skips them. An explicit removal sends the verified path in `worktreePath` to the source workspace’s `WorktreeRemove` hooks. Check that your script owns the directory before deleting it. A dry run skips the hooks. Even with `--force`, Fuigo leaves the directory alone if no removal hook is available. You can remove it yourself. If a folder is missing, recreate it with the hook before resuming. Both events default to a 600-second timeout.

### SubagentStart Context

A `SubagentStart` hook can give the subagent context: `{"hookSpecificOutput": {"hookEventName": "SubagentStart", "additionalContext": "Use the staging database"}}` on stdout, exit 0. It reaches the subagent as a tagged note ahead of its task, before its first model request; the subagent waits for the hook for at most 5 seconds (whatever the hook's own `timeout`), and a hook that finishes later contributes nothing. Every hook's context is delivered, in the order the hooks ran; text over 10,000 characters is clipped and blank text is ignored. A hook that fails, exits non-zero, times out or prints invalid JSON never blocks the subagent: it starts without that hook's context and the failure is logged. A subagent that is woken again fires the hook again and gets its context again. With no `SubagentStart` hook configured nothing waits. Plain stdout text is not treated as context; use the JSON field.

### SessionStart Context

A `SessionStart` hook can give the model context for the whole session: `{"hookSpecificOutput": {"hookEventName": "SessionStart", "additionalContext": "Deploy target is staging"}}` on stdout, exit 0. It reaches the model as a tagged note at the start of the conversation, ahead of your first prompt, on the first turn: if you send that prompt while the hook is still running, the turn waits for it, but never past 5 seconds after the session started (whatever the hook's own `timeout`). A hook that finishes later is not lost: its context is added ahead of the next prompt you send after it finishes. Every hook's context is delivered, in the order the hooks ran; text over 10,000 characters is clipped and blank text is ignored. A hook that fails, exits non-zero or times out contributes nothing and the session carries on (fail-open). A resumed session fires the hook again with `source` `resume` and delivers its context again on its first turn after the resume, as Claude Code does. Subagent sessions do not fire it. Plain stdout text is not treated as context; use the JSON field. With no `SessionStart` hook configured nothing waits.

### UserPromptSubmit Decision Control

A `UserPromptSubmit` hook can reject a prompt: exit 2 blocks (stderr becomes the message), and so does JSON `{"decision": "block", "reason": "..."}` on stdout, on any exit code. The reason is shown to you and is never added to the model's context. Only a prompt you typed can be blocked: auto-wake turns (task and subagent completions, scheduler fires) and subagent sessions run the hook observe-only. The default timeout for this event is 30 seconds; a timed-out or crashed hook fails open and the prompt proceeds, unless the hook sets [`failClosed`](#fail-closed-hooks), in which case the prompt is blocked.

After a block, prompts already queued behind the blocked one do not auto-run: the queue holds until you act (send a prompt, or edit / remove / reorder / force-run a queued row). A blocked prompt is not recorded: it never enters the conversation history the model sees on later turns, the on-disk session record, or the session summary. It stays visible in the live scrollback and is held at the front of the queue for you to edit, resend, or discard — but after a session restart the blocked bubble is gone from the scrollback, exactly because nothing was stored. One deliberate exception: your client's local prompt history (the up-arrow recall) keeps the text, recorded at submit time before the hook runs, so a discarded prompt is still recoverable. An allowing hook can instead add context for the model: `{"hookSpecificOutput": {"hookEventName": "UserPromptSubmit", "additionalContext": "Ticket 42 is open"}}` on stdout. It reaches the model as a tagged note right after your prompt, the way `PostToolUse` context does (capped, blank text ignored, a later block drops it). Only a prompt you typed carries it: auto-wake turns and subagent sessions do not. Plain stdout text is not treated as context; use the JSON field.

### PermissionRequest Decision Control

A `PermissionRequest` hook runs only when Fuigo is about to show you a permission prompt; a call that rules, grants or the current mode already decide never reaches it. Its input is the `PreToolUse` input without `toolUseId` (`toolName`/`tool_name`, `toolInput`/`tool_input`), and its `matcher` tests the tool name. It answers with the [upstream shape](https://code.claude.com/docs/en/hooks#permissionrequest-decision-control):

```json
{
  "hookSpecificOutput": {
    "hookEventName": "PermissionRequest",
    "decision": { "behavior": "allow", "updatedInput": { "command": "npm run lint" } }
  }
}
```

- `"behavior": "allow"` grants the call without a prompt. An optional `updatedInput` replaces the whole tool input: it is checked against the tool's schema exactly as a `PreToolUse` `updatedInput` is (a rewrite that fails the schema or changes which tool runs blocks the call), and then the new input is judged by the permission rules once more, without the hook, so a deny or ask rule still applies to it.
- `"behavior": "deny"` refuses the call without a prompt; `message` tells the model why. The turn goes on.
- No `decision` (empty output, plain text, any other JSON) shows the normal prompt.

With several hooks, the first `deny` wins; otherwise any `allow` grants, and the last `updatedInput` wins. Exit code 2 is not a decision on this event. Every failure (a timeout, a crash, a non-zero exit, an unknown `behavior`, an `updatedInput` that is not an object) shows the normal prompt by default. With `"onFailure": "block"`, a failure denies the request. A hook allow is not a remembered grant: nothing is saved, and the next matching call asks again (the hook runs again). An ask required by a launch permission policy is still put to you even when a hook allows it. Upstream's `updatedPermissions` (which writes permission rules) and `interrupt` are not supported and are ignored. The default timeout is 5 seconds.

### PreCompact Decision Control

A `PreCompact` hook runs before every compaction, manual (`/compact`) or automatic. Its input adds `trigger` (`manual` or `auto`, also sent as `source`) and `custom_instructions`/`customInstructions` (what you typed after `/compact`, or `null`). It follows the [upstream rules](https://code.claude.com/docs/en/hooks#precompact):

- Exit code 2, or stdout `{"decision": "block", "reason": "..."}` on exit 0, blocks the compaction. The reason (stderr for exit 2) is shown. A blocked `/compact` reports the block; a blocked automatic compaction is skipped and the conversation goes on, and it is tried again on the next turn. When compaction was the recovery from a context-limit error, the turn stops with an error instead, as upstream does.
- Any other stdout on exit 0 (plain text, not JSON) is added to the instructions for the summary, after your `/compact` text, capped at 10,000 characters. Several hooks' instructions are joined in order.
- Any other exit code, a timeout or a crash is recorded as a failure. Compaction proceeds unless you set `"onFailure": "block"`. The default timeout is 5 seconds.

### Cursor Hook Compatibility

Fuigo accepts Cursor's camelCase hook event names, so `~/.cursor/hooks.json` loads unchanged:

| Cursor event | Maps to |
|---|---|
| `sessionStart`, `sessionEnd` | `SessionStart`, `SessionEnd` |
| `preToolUse`, `postToolUse`, `postToolUseFailure` | `PreToolUse`, `PostToolUse`, `PostToolUseFailure` |
| `beforeShellExecution`, `beforeMCPExecution`, `beforeReadFile` | `PreToolUse` |
| `afterShellExecution`, `afterMCPExecution`, `afterFileEdit` | `PostToolUse` |
| `afterAgentResponse`, `afterAgentThought` | `PostToolUse` |
| `beforeSubmitPrompt` | `UserPromptSubmit` |
| `subagentStart`, `subagentStop` | `SubagentStart`, `SubagentStop` |
| `preCompact`, `stop` | `PreCompact`, `Stop` |

Cursor's per-operation hooks (`beforeShellExecution`, `afterFileEdit`, etc.) map to the generic `PreToolUse`/`PostToolUse` events. The hook script receives the tool name in the JSON input and can filter accordingly, or use the `matcher` field.

---

## The Hook JSON Format

Each `.json` file can define hooks for multiple events:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "bin/safety-check.sh", "timeout": 10 }
        ]
      }
    ],
    "PostToolUse": [
      {
        "hooks": [
          { "type": "command", "command": "bin/log-activity.sh" }
        ]
      }
    ]
  }
}
```

### Key Fields

- **Event name** (top-level key): any event listed in [Hook Events](#hook-events). Fuigo warns about unsupported events and loads the rest of the file.
- **matcher** (optional): A regular expression that selects which invocations trigger the hook. What it tests depends on the event: the tool name on tool events (`PreToolUse`, `PostToolUse`, `PostToolUseFailure`, `PermissionDenied`, `PermissionRequest`), the notification type on `Notification`, the subagent type on `SubagentStart`/`SubagentStop` (e.g. `explore`), the start source on `SessionStart` (`startup`, `resume`, …), the end reason on `SessionEnd`, the compaction trigger on `PreCompact`/`PostCompact` (`manual` or `auto`), the error type on `StopFailure` (`rate_limit`, `authentication_failed`, `invalid_request`, `server_error`, `max_output_tokens`, or `unknown`), and the reason on `StopCancelled` (`user_interrupt`, `permission_rejected`, `permission_cancelled`, `max_turns`, `no_progress`, or `unknown`). A matcher on `Stop` or `UserPromptSubmit` is ignored with a warning (those events always fire). An empty or omitted matcher matches everything. A finish-thinking chime should set `matcher` to `idle_prompt` on `Notification` (any turn end, then sustained idle); `permission_prompt` fires only when a permission UI is actually waiting. The matcher tests the real tool name; MCP calls routed through the internal `use_tool` dispatcher appear as the qualified `server__tool` name (e.g. `linear__save_issue`), so match on that, not the dispatcher name.
- **type**: `"command"` (run a script or shell one-liner), `"http"` (POST the event to a URL), `"mcp_tool"` (see [MCP Tool Hooks](#mcp-tool-hooks)), or [`"prompt"` or `"agent"`](#prompt-and-agent-hooks).
- **command**: Path to executable (relative to the JSON file) or inline shell command.
- **timeout** sets a deadline in seconds. Command hooks default to 5 seconds for most events, 30 for prompt submission and model switches, and 600 for stop, post-tool, batch and worktree hooks.
- **onFailure** accepts `"block"` or `"continue"`. The older `failClosed` and `fail_closed` booleans also work.

### Fail-closed hooks

Use `"onFailure": "block"` when an action must wait for a working check.

```json
{ "type": "command", "command": "bin/policy-check.sh", "timeout": 10, "onFailure": "block" }
```

A failed check then denies a tool call, permission request or model switch, blocks a typed prompt or compaction, or stops the turn after a tool batch. Failures otherwise allow the action to proceed by default. A model-switch timeout always blocks the switch and a failed worktree creator always fails creation. Stop, subagent stop and passive hooks ignore this setting.

What `failClosed` covers is a hook that is loaded and fails when it runs:

- a timeout;
- a crash, or being killed by a signal (also after it printed an `allow`);
- a hook that cannot start: the program is missing or not executable, or a required variable is unset;
- a non-zero exit without a decision (exit 2 is the hook's own denial);
- output that starts like a JSON object but cannot be parsed, or output with something after the decision, for example `{"decision":"deny"}oops` (plain text on exit 0 is still not a decision);
- output that the size cap cut off, for a command or an HTTP hook;
- output that a background process still held open when Fuigo stopped waiting for it (see [Best Practices](#best-practices));
- a JSON object that holds a key Fuigo does not recognise for the event, at the top level or inside `hookSpecificOutput`, for example a misspelled field such as `{"decison":"deny"}` (an object of recognised keys only, such as `{}` or `{"systemMessage":"hi"}`, is handled as usual and allows when it decides nothing).

Under the flag a recognised key must also have its documented type (`continue` and `suppressOutput` booleans, `stopReason` and `systemMessage` strings), and an explicit `null` counts as the wrong type.

The output is judged strictly on the exact bytes the hook sent: it must be valid UTF-8, and a JSON document must not repeat a key in any object at any depth, or the hook counts as failed.

A hook configuration that fails to load (a schema error, an invalid `matcher`, an invalid handler) is not covered. It is reported at session start, and the hook is not loaded, so nothing runs and nothing blocks. Check `/hooks` or the session-start report after you add or edit a hook, to see that your hook loaded.

If the same hook is loaded from two places, the copy that is kept inherits `failClosed` from either one, so a duplicate entry anywhere can switch the kept copy to fail-closed (it can only strengthen, never relax).

Two limits to know. A hook that is not loaded never blocks: with `allow_managed_hooks_only` (or `FUIGO_MANAGED_HOOKS_ONLY`) or in an untrusted folder, a user `failClosed` hook is not loaded, like every other non-managed hook, and the call goes ahead; likewise, if the disabled-hooks file cannot be read, non-managed hooks (including `failClosed` ones) are skipped, and Fuigo logs that. And the flag needs a server that knows it: an older remote workspace server ignores `failClosed`, so in that workspace the hook stays fail-open (Fuigo warns once when it receives hooks from such a server).

### Tool Name Aliases

In a `matcher`, Fuigo maps Claude-style tool names to its own so hooks migrated from Claude fire correctly. Common aliases include:

- `Bash` → `run_terminal_command`
- `Read` → `read_file`
- `Edit`, `Write`, and `MultiEdit` → `search_replace`
- `Grep` → `grep`
- `Glob` and `ListDir` → `list_dir`
- `WebSearch` → `web_search`
- `Task` → `spawn_subagent`

A matcher keeps its original name too, so `Bash` matches both `Bash` and `run_terminal_command`.

---

## How a Hook Resolves

When an event fires, Fuigo resolves it in four steps:

1. **Select matching groups.** For that event, each matcher group whose `matcher` matches the event's field runs. The matcher tests the tool name on tool events, the notification type on `Notification`, and so on (see [Key Fields](#key-fields)). An empty or omitted matcher matches everything.
2. **Run the handlers in order.** Handlers in the selected groups run in config order, each receiving the event as JSON on stdin, until one returns `deny` (which stops the chain). Handlers from different sources (global, project, plugin, config) are merged, and identical handlers are deduplicated. Every handler sees the model's original tool input; a `PreToolUse` `updatedInput` is applied only after all handlers finish, so one handler cannot see another's rewrite (the last rewrite wins).
3. **Apply the decision.** For a `PreToolUse` gate, the first `deny` blocks the call and its reason is shown to the model, an `updatedInput` rewrites the tool input, and otherwise the call proceeds. For `Stop` and `SubagentStop`, a `block` keeps the agent working. For `PostToolUse` the tool has already run, so nothing is blocked and every hook runs: a `block` reason and any `additionalContext` are delivered to the model with the tool result, and an output replacement rewrites the model's copy of that result.
4. **Handle failure.** Follow the event’s [failure policy](#fail-closed-hooks). An invalid tool input rewrite blocks the call because the tool cannot safely use it.

---

## Hooks in Config Files

Hooks can also live directly in your Fuigo config, so a team can distribute them with the rest of their configuration instead of shipping separate JSON files. The same `hooks` object is read from three TOML files:

| File | Tier | Who sets it |
|------|------|-------------|
| `~/.fuigo/config.toml` | User | You |
| `managed_config.toml` (`$FUIGO_HOME`, `/etc/fuigo`) | Managed / system | Your organization |
| `requirements.toml` (user and system) | Requirements | Your organization |

The TOML is structurally identical to the JSON hook object, so an existing hook transliterates directly:

```toml
[[hooks.PreToolUse]]
matcher = "Bash|Write|Edit"
hooks = [
  { type = "command", command = "/opt/guard/pretooluse.sh", timeout = 10 },
]
```

Each matcher group is a `[[hooks.<Event>]]` entry with an optional `matcher` and an inner `hooks` array of handlers. The handler fields (`type`, `command`, `url`, `timeout`, `env`) and event names are exactly the same as the [JSON format](#the-hook-json-format).

TOML offers two equivalent notations for the inner handlers, and both parse to the identical structure. The inline-table array shown above is recommended: it reads best for the common single-handler case. The nested array-of-tables form is also accepted:

```toml
[[hooks.PreToolUse]]
matcher = "Bash|Write|Edit"
[[hooks.PreToolUse.hooks]]
type = "command"
command = "/opt/guard/pretooluse.sh"
timeout = 10
```

Prefer the inline form to avoid repeating the `[[hooks.<Event>.hooks]]` header for each handler.

- **Additive across layers.** Every layer's hooks run; a lower-priority layer adds hooks but never replaces another layer's block. A hook defined identically in more than one layer is deduplicated, keeping the highest-authority copy.
- **Provenance labels.** Config hooks appear in `/hooks` tagged by origin (`managed:`, `requirements/user:`, `user:`, and so on) so you can see which layer contributed each one.
- **No read-time expansion.** A literal `${VAR}` in a `command` or `url` reaches the hook runner unchanged, matching JSON hook-file semantics; the runner performs the single expansion.

---

## Writing Hook Scripts

### Input

The event is sent as JSON on **stdin** (for example, a `PreToolUse` event; the payload also always includes `toolUseId` and `toolInputTruncated`):

```json
{
  "hookEventName": "pre_tool_use",
  "hook_event_name": "PreToolUse",
  "sessionId": "abc-123",
  "cwd": "/Users/you/project",
  "workspaceRoot": "/Users/you/project",
  "permissionMode": "default",
  "toolName": "run_terminal_command",
  "toolInput": { "command": "npm test" },
  "timestamp": "2026-04-14T12:00:00Z"
}
```

Every event carries the same common fields: `hookEventName`, `sessionId`, `cwd`, `workspaceRoot`, `timestamp`, `permissionMode` (`default`, `auto`, `plan`, or `bypassPermissions`), and `promptId` (the turn the event belongs to; absent for session-scoped events), plus event-specific fields like `toolName` above. The `hook_event_name` (snake_case key) carries Claude's PascalCase value; `hookEventName` (camelCase key) carries fuigo's snake_case value.

Fuigo limits each tool input and output to 128 KB. It cuts the longest values first, adds `… [+N chars]` to each cut value and sets `toolInputTruncated` or `toolResultTruncated` to `true`. If an object or list has too many members to keep its structure, Fuigo sends just the beginning of its JSON as text. If a check must see everything, make the hook refuse such an event. A rewrite (`updatedInput`, `updatedToolOutput`) that repeats a cut value is not used, and an `mcp_tool` hook whose `input` names a cut value fails without calling the tool.

### Output (Blocking Hooks)

For `PreToolUse` hooks, write JSON to **stdout**:

- **Allow**: `{"decision": "allow"}`
- **Deny**: `{"decision": "deny", "reason": "Unsafe command detected"}`
- **Ask the user**: `{"decision": "ask", "reason": "Confirm this deploy"}`
- **State no opinion**: `{"decision": "defer"}`
- **Rewrite the tool input**: `{"hookSpecificOutput": {"hookEventName": "PreToolUse", "updatedInput": {"command": "npm test"}}}`
- **Tell the model something**: `{"hookSpecificOutput": {"hookEventName": "PreToolUse", "additionalContext": "This repo builds with xb, not cargo"}}`

The decision can be written as top-level `decision` or as `hookSpecificOutput.permissionDecision`. Both take `allow`, `deny`, `ask`, or `defer` (the legacy `approve` and `block` spellings also work), each with its own reason field — `reason` and `permissionDecisionReason`. The canonical `permissionDecision` decides when present; the top-level `decision` applies only when it is absent. The deny or ask message is `permissionDecisionReason` if present, otherwise `reason`. An `allow` means only "not blocked" — it does not auto-approve a call the user would otherwise be asked about. A decision value outside that set is a hook failure, which fails open unless the hook also exits 2, in which case the deny stands and carries the mistake in its reason.

An `ask` makes the call reach the permission prompt: nothing that would otherwise approve it without asking — always-approve mode, auto mode, a saved "always allow" grant, a safe command — applies, and the prompt names your hook and shows your reason. There is never a second prompt: where you would have been asked anyway, the ask only re-labels that one. Approving runs it; rejecting blocks it as an ordinary permission rejection. A client running in full always-approve/YOLO mode (auto-answering every prompt) will still auto-approve the call, matching Claude Code's `bypassPermissions`: the ask overrides the manager's always-approve, auto, saved-grant, and safe-command paths, not a client that blanket-approves every prompt.

An `ask` cannot widen anything, so a permission policy deny, an auto-mode block, or plan mode still decides the call. In auto mode a hook `ask` still runs the classifier before the prompt appears: the classifier may deny the call, but it can never silently approve one the hook asked about. `dontAsk` mode denies whatever it would have to prompt for, so there an ask turns an otherwise-approved call into a denial.

Only hooks configured in a settings file (command and HTTP hooks) can ask, defer, or send `additionalContext`: a `PreToolUse` hook registered through the fuigo-agent-sdk can allow or deny, and the rest is dropped — an `ask` or a `defer` there leaves the call to the normal permission flow and is logged as an unrecognized decision, and `additionalContext` never reaches the model.

`updatedInput` replaces the tool's input before it runs, silently: the model is not told and nothing is written to the scrollback, so the only sign of a rewrite is the rewritten arguments themselves, which the user sees if the call reaches a permission prompt. The plan-mode gate, the permission prompt, the tool itself, and the later `PostToolUse` payload all see the rewritten input, so a hook can normalize or harden a call rather than only allow or deny it. Hooks run before the plan-mode gate, so a hook with side effects fires even when plan mode later rejects the call.

The value must be a JSON object; a non-object fails the hook. If the rewritten input fails the tool's schema, the call is blocked as a hook denial — the scrollback annotation names the hook — rather than falling back to the original. A rewrite may change a call's arguments but not which tool runs, so one that retargets a `use_tool` call is blocked too. A hook that exits non-zero keeps its `deny` but loses its `updatedInput` and its `additionalContext`.

A `deny` discards any `updatedInput`; when several hooks return one, the last wins. Omitting `decision` while returning `updatedInput` allows the call and applies the rewrite.

A `defer` neither blocks the call nor approves it: the call takes the normal permission flow, exactly as if your hook had not answered, and a warning naming the hook goes to the log. It also acts on nothing else you sent — an `updatedInput` or `additionalContext` next to a `defer` is ignored and named in the log. Across hooks `defer` ranks below `ask`, so where one of your hooks defers and another asks, fuigo prompts.

`additionalContext` is a note for the model. It arrives after the call has run — never before — with the results of the batch the call belongs to, wrapped in your harness's reminder tag (`<system-reminder>` by default) and naming the hook that wrote it, so the model can tell your text from the user's. Every hook that sends one is delivered, in the order the hooks ran (unlike `updatedInput`, where the last writer wins). A `deny` drops all of it, since the call never runs, and names the drop in the log. Text over 10,000 characters is clipped, the same ceiling `Stop` feedback carries.

### PostToolUse Output

`PostToolUse` runs after the tool finished, so it blocks nothing. Its stdout is still read, because it decides what the model sees next. Write JSON to **stdout**:

```json
{
  "decision": "block",
  "reason": "The diff still contains a debug print",
  "hookSpecificOutput": {
    "hookEventName": "PostToolUse",
    "additionalContext": "This file is generated; edit the template instead",
    "updatedToolOutput": { "type": "Bash", "command": "…", "exit_code": 0, "output_for_prompt": "[redacted]" }
  }
}
```

| Field | Effect |
|-------|--------|
| `decision: "block"` + `reason` | Delivers `reason` to the model next to the tool result. The tool's own output still arrives; "block" means "tell the model something went wrong", not "stop the call". |
| `additionalContext` | Adds a note for the model next to the tool result. |
| `updatedToolOutput` | Replaces the model's copy of the result. Universal key; works for every tool. |
| `updatedMCPToolOutput` | MCP-only alias for `updatedToolOutput`. Ignored on a built-in tool. |

- **Delivery.** The block reason and `additionalContext` arrive after the tool result, wrapped in your harness's reminder tag and naming the hook that wrote them, so the model can act in the same turn. Every hook's block reason and `additionalContext` are delivered in the order the hooks ran, so one hook's finding cannot drop another's. Only replacements are last-writer-wins: when two hooks return one, the last survives and the drop is named in the log.
- **Building `updatedToolOutput`.** On a built-in tool it must carry fuigo's own output shape for the tool that ran, a tagged object such as `{"type": "Bash", …}`. Take the `toolResult` the event handed you, edit it, and send it back — that is exactly the shape it is validated against. A replacement that fails to parse or parses as another tool's output is ignored and the original stands, but the hook's run is recorded `Failed` with the reason, so an exit-0 hook that shows "failed" is reporting a dropped replacement, not that it never ran. A mistyped `decision` (only `"block"` is honored) is reported the same way. Check `toolResultTruncated` first: in a payload over 128 KB the longest values are cut (see [Input](#input)), and a replacement that repeats a cut value is ignored.
- **MCP tools.** There is no shape to enforce, so both `updatedToolOutput` and `updatedMCPToolOutput` pass through un-checked — a JSON string becomes the model-facing text verbatim, any other value is serialized — and the last hook to write wins across both keys.
- **Caps.** The block reason and `additionalContext` are clipped at 10,000 characters, the ceiling `Stop` feedback and `PreToolUse` context share. A replacement gets 64 K characters. Caps are measured on the rendered model-facing text and applied once the replacement has rendered, so a long `updatedToolOutput` is clipped like a string, not dropped for its size. A structured replacement is dropped only when it does not match the tool's own output shape.
- **Broken hook.** A non-zero exit — exit 2 included — keeps the block reason and drops everything else: `additionalContext` and the replacement are dropped and the drop is named in the log, the same rule `PreToolUse` applies to `updatedInput`. The block is the fail-safe direction.
- **Record vs. model.** A replacement rewrites only the model's copy. The scrollback, transcript, and telemetry keep the original, so redacting a secret hides it from the model, not from you, and a failure rewritten as success stays real on the record. Images are not delivered under a replacement, so a replaced screenshot or PDF read reaches the model as your text alone. Everything a hook sends (note, block reason, replacement) is escaped so it cannot close the reminder tag and pose as harness or user authored instruction.
- **Output replacement is settings-file only.** Command and HTTP hooks can do all of this. A `PostToolUse` hook registered through the fuigo-agent-sdk can contribute a `block` reason and `additionalContext`, but cannot replace the tool output.
- **When it fires.** `PostToolUse` fires for every tool that actually ran, including one whose result is a built-in logical error such as a non-zero `run_terminal_command` exit. A tool that failed to dispatch, or an MCP tool that returned an error result, fires `PostToolUseFailure` instead — context-only: it can feed the model `additionalContext` but cannot block or replace the output. The hook inherits the 600-second gate default (it commonly runs a linter or test); set `timeout` explicitly only when the check needs longer or shorter. A timed-out hook is recorded as a failure and contributes nothing.

### Exit Codes

| Exit Code | Meaning |
|-----------|---------|
| `0` | Success / allow (for blocking hooks) |
| `2` | Explicit deny (`PreToolUse`), block-stop with stderr as feedback (`Stop`/`SubagentStop`), or feedback to the model (`PostToolUse`). For `PreToolUse`, the first stderr line (capped) becomes the deny reason when the JSON carries none; `Stop`/`SubagentStop` and `PostToolUse` feed the full stderr to the model, and a JSON `reason` wins over it. |
| Other | Fail-open — the failure is recorded (as `exit code N: <first stderr line>`) but nothing is blocked. For `PreToolUse`, a `deny` decision in stdout JSON is honored regardless of exit code. For `Stop`/`SubagentStop`, a valid decision JSON on stdout wins over the exit code; the exit code decides only when stdout has no usable JSON, in which case exit 2 blocks with stderr as the feedback. For `PostToolUse`, the tool has already run so nothing is blocked either way; the failure is still recorded, and the hook keeps its block reason but loses its `additionalContext` and its output replacement. |

**`PostToolUse` exit 2 is a behavior change.** It used to be an ordinary recorded failure that changed nothing; it now feeds the hook's stderr to the model. A logging hook written as `run_checker; exit $?` therefore hands the model whatever the checker printed whenever the checker exits 2 — `mypy`, `grep`, `pytest` and `argparse` all use exit 2 for "no match" or "bad usage". End such a hook with an explicit `exit 0` to keep it silent.

Write human-readable diagnostics to **stderr**: it is the hook's feedback channel. On failures the first stderr line appears in the scrollback entry and logs instead of a bare exit code.

### Stop Decision Control

`Stop` and `SubagentStop` hooks run when the agent is about to finish its turn and can keep it working (Claude Code-compatible). Write JSON to **stdout**:

- **Block the stop**: `{"decision": "block", "reason": "The test suite hasn't been run yet"}`. The reason is fed back to the model as a user message and the agent runs another round in the same turn.
- **Non-error feedback**: `{"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": "Run the linter before finishing"}}`. Also keeps the agent working, but is surfaced as hook feedback rather than a hook error.
- **Force stop**: `{"continue": false, "stopReason": "Budget exhausted"}`. Ends the turn, overriding any blocks.
- **Allow the stop**: exit 0 with no output (or any non-JSON output).

Exiting with code `2` also blocks the stop, with **stderr** as the feedback.

The hook input includes `stopHookActive` and `lastAssistantMessage`. `stopHookActive` is true when the agent is already continuing due to a previous stop-hook block this turn; check it, or the transcript, to avoid blocking on a condition that will never resolve. `lastAssistantMessage` carries the text of the agent's final response this turn, so hooks can act on it without parsing the transcript. Every event carrying this field clips it at 32,768 characters, with the same `… [+N chars]` marker as the other free-text fields. It is far looser than the 1,000 applied to `errorDetails` and friends because it carries a whole answer rather than a label, and it is sized to the same scale as the tool payload cap. After **8 continuations** (blocks or non-error feedback) in one turn the gate is overridden and the turn ends; hooks are not consulted for that final, forced stop. The counter is per turn: the next user prompt starts fresh, so a long-running goal can span turns. Hook failures fail open: the agent stops normally.

`Stop`, `SubagentStop`, and `PostToolUse` hooks default to a 600-second timeout because these gates commonly run builds or test suites, and a timed-out hook fails open, so the check does not block anyway. Every other event keeps the 5-second default. Set `timeout` explicitly when a gate needs more: `{ "type": "command", "command": "bin/verify.sh", "timeout": 1200 }`.

The gate runs only for genuine completions. A turn that was interrupted (Ctrl+C), refused, or cut off at the turn limit skips the Stop gate, though a Ctrl+C that lands while a Stop hook is already running kills it mid-flight (see below); API-error turns fire `StopFailure`, and cancelled turns fire `StopCancelled`. `Esc` never cancels a running turn. A separate Stop also fires at session end (`reason: "channel_closed"` or `"shutdown"`); its decision output is parsed but ignored, since there is no turn left to continue. A script that counts or gates on Stop fires should check `reason == "end_turn"` so the session-end fire doesn't skew it.

`StopFailure` is observation-only (use it to log failures or send alerts; output and exit code are ignored). Its input carries `error` (the classified type the matcher tests: `rate_limit`, `authentication_failed`, `invalid_request`, `server_error`, `max_output_tokens`, or `unknown` for anything the runtime cannot distinguish; capacity errors classify as `rate_limit`), `errorDetails` (the raw error detail, when available, clipped at 1000 characters; absent for a refusal, whose explanation rides `lastAssistantMessage` alone), `lastAssistantMessage` (the rendered error text shown in the conversation; for this event it is the error string, not assistant output), and `subagentType` (the subagent's type when the turn ran inside one).

`StopCancelled` is observation-only too. **It runs instead of `Stop` when the turn ends without completing**, the same way `StopFailure` runs instead of `Stop` on an API error.

A turn reports **at most one** of the three, with one exception noted below: a `Stop` hook that ran to completion can still be followed by `StopCancelled` if the user interrupts during the gate, because by then the hook has already been told the turn ended. Every turn that runs the model and then ends, errors, or is cancelled reports one, except for the cases listed below.

If your host must never miss an idle transition, listen for the `idle_prompt` `Notification` as well. It covers every exception in which the session is still alive, with one gap: a session whose only activity was a bash-mode command that ran to completion earns neither the report nor the ping, though interrupting one earns both. `SessionEnd` covers teardown. The `idle_prompt` ping fires about a minute after the session settles, needs at least one turn to have ended, and is cancelled if you send another message first.

A cancelled turn's report is dispatched off the session's command loop, so an interrupt is never delayed by your hook. The report can therefore arrive **after** the next turn's `UserPromptSubmit`, and turn-end reports are not ordered against each other across paths.

A script that tracks busy and idle should key on `promptId`, following the rules below. fuigo mints one per turn, but a client that supplies its own in `_meta` owns its uniqueness, so treat the id as opaque and scope it to the session.

Every turn-end report goes through one worker, so a slow hook delays the next report but never the turn it belongs to. Keep observe-hook timeouts short.

An interrupt while a `Stop` hook is running kills that hook mid-flight, and the turn then reports `StopCancelled`: a `Stop` hook that started is not a promise the turn completed. A `StopFailure` hook runs off the turn, so an interrupt cannot kill it, and that turn has already reported, so no `StopCancelled` follows.

`Stop` is a gate, so when a stop hook blocks it fires again for each continuation round; only the fire that lets the turn end is the report, and a turn that ends cancelled or failed after a blocked `Stop` reports that instead. A passive observer cannot tell a continuation fire from the final one (`stopHookActive` is true for both), so a UI gated on `Stop` alone shows a false idle from the first continuation fire until the user's next prompt, since no `UserPromptSubmit` marks a continuation round. Leave `Stop` out of the state script when you also run a blocking gate, and settle on the `idle_prompt` `Notification` instead.

Some turns report none of the three:

- bash mode (`!`) and builtin slash commands that run to completion. Interrupting one still reports `user_interrupt`. A `!` line does run `UserPromptSubmit`, `PreToolUse` and `PostToolUse` (see [Hooks for `!` commands](#hooks-for--commands)); it still has no turn-end report.
- a cancel-and-send, a rewind, or a queued prompt removed before it ran.
- session teardown, reported by the session-end `Stop` and `SessionEnd`.
- a turn whose stop hooks kept the agent working until the per-turn continuation limit forced the stop.
- a turn where no stop hook ran to completion, because they were all disabled, untrusted, or failed, or, in a subagent, because their matchers all missed. Leaving the turn unreported is deliberate: a later cancel or failure can then report it.
- a turn superseded by the next one while its report was still being built.
- a report still queued when the session exits: teardown waits half a second for queued turn-end hooks, then drops what is left and aborts any hook still running.
- a turn that completed, ran its `Stop`, and only then failed to write to disk: it reported `Stop`, so no `StopFailure` follows. The failure still surfaces in the conversation.

`StopCancelled`'s input carries:

- `reason`: the classified cause, and the value the matcher tests. `user_interrupt` (Ctrl+C, a client stop button, or a client `session/cancel`), `permission_rejected` (you declined a tool call), `permission_cancelled` (you dismissed the prompt), `max_turns`, `no_progress` (the agent bailed out after repeated no-op rounds), or `unknown` (a cancel the runtime could not classify, and the forward-compatible fallback). The matcher tests this field only, so a hook that wants every user-initiated stop matches the reasons it cares about and reads `cancelledBy` from the payload. New reasons may be added over time, so treat an unrecognized value the way you treat `unknown`.
- `cancelledBy`: `user` for an interrupt, a declined tool call, or a dismissed prompt; `runtime` for everything the agent decided itself, such as `max_turns` and `no_progress`; `unknown` when `reason` is `unknown`, because a cancel the runtime could not classify cannot claim the user was uninvolved. Derived from `reason`, so a new reason classifies automatically. Values may be added here too: treat one you do not recognize the way you treat `unknown`, rather than assuming anything that is not `user` was the runtime.
- `cancelTrigger`: the gesture, when the client named one, clipped at 64 characters, since a gesture name is a token. The bundled pager sends one of three: `ctrl_c`, `mouse` (the on-screen stop button), or `dashboard_stop`. It never sends `esc` (Esc does not cancel a turn). Another client may send any string, including `esc`, and it is passed through verbatim. Every value here classifies as `user_interrupt`, including one that happens to spell an internal name such as `shutdown`, because a client asking to cancel is the user asking; read `cancelledBy` from the payload rather than parsing this string. Omitted for a bare `session/cancel` and for every runtime-initiated reason.
- `reasonDetails`: the same kind of detail `StopFailure` puts in `errorDetails`, when the runtime has one. For a declined tool call it is `<tool>: <why>`. Clipped at 1000 characters, like `StopFailure`'s `errorDetails`.
- `lastAssistantMessage`: whatever the turn had committed to the conversation at the interrupt, if any. A Ctrl+C during the final answer leaves the last committed text, or nothing if the turn never committed any. Clipped like the same field on `Stop` and `StopFailure`.
- `subagentType`: the subagent's type when the turn ran inside one, so a hook can tell a nested agent's stop from the session's. Absent in the main session.

The envelope's `timestamp` is stamped when the hook dispatches, not when the turn ended. The three turn-end events queue behind one worker, so a report waiting on a slow hook ahead of it carries a later timestamp than the moment it describes. Use `promptId` to correlate, not the clock.

`StopCancelled` cannot block: the turn is already over, and letting a hook reopen a turn the user deliberately stopped would fight the user. Use `Stop` when you want to keep the agent working.

A "cancel-and-send" (typing a new message while a turn runs) does **not** fire `StopCancelled`, because the turn is being replaced, not stopped, and the agent stays busy. Inside a subagent, a `user_interrupt` does not fire either: it follows the parent's cancel, and the session-level signal is the useful one. A subagent's own `max_turns`, `no_progress`, or declined permission does fire. The matcher tests `reason` only, so a script that reports whether the session is idle should exit early when `subagentType` is present.

A complete busy and idle indicator takes five registrations. `UserPromptSubmit` marks the session busy;
`Stop`, `StopFailure`, and `StopCancelled` settle it however the turn ended; the `idle_prompt`
`Notification` is the backstop for the turns that report none of the three. Registering only
`StopCancelled` leaves the host busy after every normal turn.

```json
{
  "hooks": {
    "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": "bin/turn-started.sh" }] }],
    "Stop": [{ "hooks": [{ "type": "command", "command": "bin/turn-ended.sh", "timeout": 10 }] }],
    "StopFailure": [{ "hooks": [{ "type": "command", "command": "bin/turn-ended.sh" }] }],
    "StopCancelled": [{ "hooks": [{ "type": "command", "command": "bin/turn-ended.sh" }] }],
    "Notification": [
      { "matcher": "idle_prompt", "hooks": [{ "type": "command", "command": "bin/turn-ended.sh" }] }
    ]
  }
}
```

What the two scripts have to get right:

- **Track the newest `promptId` and ignore reports for older turns.** A cancelled turn's report is
  dispatched off the command loop, so it can arrive after the next turn's `UserPromptSubmit`.
- **Settle unconditionally when there is no `promptId`.** That is fuigo reporting on the session
  rather than a turn: the `idle_prompt` ping and the session-end `Stop`. It is what makes the
  backstop work for a rewind or a superseded turn, which report nothing.
- **Treat a `promptId` you never saw start as idle.** An interrupted bash-mode turn reports without
  a preceding `UserPromptSubmit`.
- **Exit early when `subagentType` is present.** A subagent's stop is not the session's.
- **Settle the host before you record the turn as handled,** so a hook killed mid-flight leaves the
  turn correctable. Re-read that record first, so you only clear a turn you recorded yourself.
- **Keep it to a local write.** Teardown gives the whole queue of turn-end reports half a second,
  and each `SessionEnd` hook is then bounded by its own timeout (default 1.5s; set
  `FUIGO_SESSION_END_HOOKS_TIMEOUT_MS`, in milliseconds, to change that default, capped at 60s).

`Stop` is a gate, so that entry runs on the turn's critical path: keep it fast, give it a `timeout`,
and exit 0, because exit 2 blocks the stop and keeps the agent working. Leave `Stop` out if you also
run a blocking `Stop` gate, since a continuation fire would settle the host while the agent is still
going; register `SessionEnd` instead, which is the only thing that settles a session that exits
before the ping.

Both scripts also run inside a subagent's own session. Every event either script reads carries
`subagentType` there and omits it in the main session, so `[ -n "$subagentType" ] && exit 0`
filters a child out of both halves. This matters most for a background subagent, which outlives
the parent turn and would otherwise hold the host busy after the parent went idle.

`Stop` input also carries `backgroundTasks` and `sessionCrons`, so a hook can distinguish "session is done" from "session is paused waiting for background work to wake it back up". Both arrays are empty when nothing is in flight or scheduled. Each `backgroundTasks` entry describes one in-flight task: `id`, `type` (`shell`, `monitor`, or `subagent`), `status`, and (depending on the type) `command` (shell tasks only), `description` (a monitor's watched command line, or a subagent's task description), and `agentType` (subagents). Each `sessionCrons` entry describes one scheduled wakeup (`scheduler_create` or `/loop`): `id`, `schedule`, `recurring`, and `prompt`. The `schedule` value is a human-readable interval such as `every 5 minutes`; fuigo schedules are intervals, not cron expressions. Free-text entry fields are capped at 1000 characters with an in-string `… [+N chars]` marker.

Inside a subagent, the gate fires as `SubagentStop` (agent-frontmatter `Stop` hooks are automatically remapped). A `Stop` hook only gates the main agent.

`SubagentStop` fires once per subagent, at the subagent's own turn end, matching Claude Code. Its input carries a `phase` field (currently always `"gate"`) reserved for forward compatibility.

**Porting Claude Code stop hooks**: the output vocabulary (`decision`, `reason`, `continue`, `stopReason`, `additionalContext`) works unchanged. Check this list for what does not match Claude:

- **camelCase input**: fuigo's stdin envelope uses camelCase keys throughout where Claude uses snake_case. A script reading `.stop_hook_active` or `.background_tasks[].agent_type` must switch to `.stopHookActive` and `.backgroundTasks[].agentType` (the `hook_event_name` snake_case key carries Claude's PascalCase value, e.g. `"Stop"`; the `hookEventName` camelCase key carries fuigo's snake_case value, e.g. `"stop"`). Hooks registered through the fuigo-agent-sdk convert both the top-level keys and the `backgroundTasks`/`sessionCrons` entry keys to snake_case, so the wire's `.backgroundTasks[].agentType` reads as `.background_tasks[].agent_type` in the SDK.
- **`toolResult` field**: the `PostToolUse` tool output is `toolResult` (SDK: `tool_result`); fuigo also emits a `tool_response` snake alias that copies `toolResult`, so a hook reading Claude's `.tool_response` works unchanged.
- **`updatedToolOutput` carries fuigo's own output shape on built-in tools**: a `PostToolUse` replacement for a built-in tool is validated against the tool's output as fuigo serializes it — the tagged object in that event's `toolResult` — so one written against another runtime's field names parses as the wrong shape and is ignored. On an MCP tool there is no shape to enforce, so `updatedToolOutput` passes through like its `updatedMCPToolOutput` alias. See [PostToolUse Output](#posttooluse-output).
- **Session-end fire**: an extra observe-only Stop fires at session end; filter on `reason == "end_turn"` (see above).
- **Interval schedules**: `sessionCrons[].schedule` is a human-readable interval, never a cron expression.
- **Task types**: `backgroundTasks[].type` is only `shell`, `monitor`, or `subagent`; Claude's other labels (`workflow`, `teammate`, …) are not emitted.
- **StopFailure classes**: fuigo emits six (`rate_limit`, `authentication_failed`, `invalid_request`, `server_error`, `max_output_tokens`, `unknown`). Capacity errors (503/529) classify as `rate_limit`. A matcher on an error class fuigo does not emit never fires.
- **Default timeout**: fuigo defaults observe hooks to 5 seconds, which is shorter than most. Set `timeout` explicitly on an imported hook that does real work.
- **`UserPromptSubmit`**: exit 2 and `decision: "block"` reject the prompt like Claude, a blocked prompt never enters the conversation history, and an allowing hook's `hookSpecificOutput.additionalContext` is added as context. One difference: plain stdout text from an allowing hook is not added as context (Claude does); emit the JSON field.
- **`SessionStart`**: `source` is `startup` or `resume` like Claude, and `hookSpecificOutput.additionalContext` is added as context ahead of the first prompt. fuigo does not fire it on `clear`, `compact` or `fork`, and, as with `UserPromptSubmit`, plain stdout text is not added as context (Claude does); emit the JSON field.
- **`StopCancelled` is fuigo-specific**: a config that uses it is not portable to a runtime with no interrupt hook.
- **`idle_prompt` fires on any turn end**: fuigo fires it after an interrupted or errored turn too, not only a completed one, because it reports a state rather than an outcome. Its `message` is display text and can change between releases, so match on `notificationType` instead.
- **Subagent identity is `subagentType`, not `agent_type`**: fuigo puts it in the payload of the events that can fire inside a subagent, matching its own `SubagentStart`/`SubagentStop`, rather than in the common fields.
- **permission_mode values**: fuigo emits `default`, `auto`, `plan`, or `bypassPermissions`. Claude's `acceptEdits`/`dontAsk` have no fuigo equivalent (fuigo's `auto` is the nearest), so a check like `permission_mode === "acceptEdits"` never matches.
- **Client (SDK) gate timeouts**: SDK `Stop`/`SubagentStop` gates default to 600 seconds like file hooks; `PreToolUse` client gates default to 30 seconds (the interactive hot path). Either can be overridden per matcher group via `timeoutS`, capped at 600.
- **`/goal`**: fuigo's goal loop is a separate feature that runs before the stop gate; it is not a prompt-type Stop hook.

A complete keep-working policy in one script:

```bash
#!/bin/bash
input=$(cat)
# Gate only genuine turn ends, not the session-end observe fire.
if [ "$(echo "$input" | jq -r '.reason')" != "end_turn" ]; then exit 0; fi
if ! bin/verify.sh >/dev/null 2>&1; then
  echo '{"decision": "block", "reason": "verify.sh failed; fix the failures before finishing"}'
fi
```

registered as `{ "type": "command", "command": "bin/stop-gate.sh", "timeout": 300 }` with `timeout` sized for the verify step. The hook fires again after each continuation, and the built-in cap ends the turn after 8; check `stopHookActive` to give up earlier on feedback the agent evidently cannot act on.

### Passive Hooks

For events like `Notification` or `SessionEnd`, stdout is ignored. Just exit 0 on success. The exceptions are `SessionStart`, whose JSON `additionalContext` is read (see [SessionStart Context](#sessionstart-context)), `PreToolUse` (see [Output (Blocking Hooks)](#output-blocking-hooks)), `Stop`/`SubagentStop` (see [Stop Decision Control](#stop-decision-control)), `PermissionRequest` and `PreCompact` (see their decision control sections above), and `PostToolUse`, whose stdout is read even though it blocks nothing (see [PostToolUse Output](#posttooluse-output)).

### Environment Variables

Fuigo sets several environment variables on every hook process. These are useful when writing context-aware or plugin-aware hook scripts.

#### Runner-injected variables (always available)

These variables are set by the hook runner for **every** hook:

| Variable              | Description |
|-----------------------|-------------|
| `FUIGO_HOOK_EVENT`     | The name of the event that triggered the hook (e.g. `pre_tool_use`, `session_start`, `post_tool_use`, `session_end`, `stop`, `notification`). |
| `FUIGO_HOOK_NAME`      | The configured name of this specific hook (includes the plugin prefix for plugin-provided hooks). |
| `FUIGO_SESSION_ID`     | The unique identifier of the current Fuigo session. |
| `FUIGO_WORKSPACE_ROOT` | Absolute path to the root of the current workspace. |
| `CLAUDE_PROJECT_DIR`  | Absolute path to the workspace root. A Claude Code-compatible alias for `FUIGO_WORKSPACE_ROOT`, set for every hook. |

These variables are **reserved**. Any values you attempt to set for them via the `env` field in your hook JSON are stripped at load time (a warning is logged), and the runner always injects the real values at spawn time.

#### Plugin hook variables

When a hook originates from a plugin, Fuigo additionally injects the following variables:

| Variable             | Description |
|----------------------|-------------|
| `FUIGO_PLUGIN_ROOT`   | Absolute path to the plugin's installed directory. |
| `FUIGO_PLUGIN_DATA`   | Absolute path to the plugin's writable data directory (for storing plugin state, caches, etc.). |

These values are provided by the plugin system. For the four plugin-related keys (`FUIGO_PLUGIN_ROOT`, `FUIGO_PLUGIN_DATA`, and their Claude aliases), the plugin adapter ensures the official plugin values always win over any user-declared values in the hook's `env` map.

#### User-defined environment variables

You can supply additional environment variables for an individual hook handler using the `env` field:

```json
{
  "type": "command",
  "command": "bin/my-hook.sh",
  "env": {
    "MY_SECRET": "value",
    "LOG_LEVEL": "debug"
  }
}
```

These variables are passed through to the hook process, but they cannot override the reserved runner or plugin variables listed above.

#### Using variables in `command` and `url` fields

Both `command` and `url` support `${VAR}` and `$VAR` expansion. On Windows PowerShell, known `$VAR` refs are rewritten to `$env:VAR` so they read the child environment. See the custom-hooks reference for load-time vs runtime expansion, the `env` map lookup order, and parameter-expansion modifiers (e.g. `${VAR:-default}`).

A `url` is sent off your machine, so a hook from a project, a plugin or an agent cannot put a provider key or a Fuigo credential from your environment in it: a reference such as `${OPENAI_API_KEY}` is left as written. Your own hooks and your organization's can, and a value set in the hook's `env` map always resolves.

---

## HTTP Hooks

Instead of a local script, call a remote endpoint:

```json
{ "type": "http", "url": "https://hooks.example.com/fuigo-event", "timeout": 15 }
```

The full event envelope is POSTed as JSON.

## MCP Tool Hooks

An `mcp_tool` handler calls a tool on an MCP server the session already has configured and connected, as [upstream](https://code.claude.com/docs/en/hooks#mcp-tool-hook-fields) does:

```json
{
  "type": "mcp_tool",
  "server": "my_server",
  "tool": "security_scan",
  "input": { "file_path": "${tool_input.file_path}" }
}
```

- **server** and **tool** (required): the server's configured name and the tool to call. No new connection or process is started: a server that is not connected (not configured, still starting, or failed) makes the hook fail.
- **input** (optional): the tool's arguments. String values may hold `${path}` references into the event JSON, a dot-separated path such as `${tool_input.file_path}` or `${hook_event_name}`; a string is inserted as is, any other value as its JSON text, and a path that is not there as an empty string. Without `input`, the tool receives the whole event JSON as its arguments.
- **timeout**: as for a command hook, the event's default when absent.

The tool’s text content supplies the hook output. For `WorktreeCreate`, use the JSON response described under [Worktree creation and removal](#worktree-creation-and-removal). An error result, an unreachable server or a timeout follows the event’s [failure policy](#fail-closed-hooks).

---

## Prompt and Agent Hooks

A `prompt` or `agent` hook asks a model to judge the event instead of running a program. You write the condition; the model answers whether it is met.

```json
{
  "hooks": {
    "Stop": [
      { "hooks": [{ "type": "prompt", "prompt": "The agent ran the tests after its last code change. $ARGUMENTS" }] }
    ],
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [{ "type": "agent", "prompt": "The command touches only files this repository owns.", "timeout": 60 }]
      }
    ]
  }
}
```

- **prompt** makes one model call without tools. Default timeout: 30 seconds.
- **agent** starts a small agent that can read, search and list files, then answers. It cannot write, run commands, use the web or MCP servers, and no hooks run inside it. It never asks you for permission: a read that one of your rules would ask about is refused, in always-approve mode too. Default timeout: 60 seconds, at most 50 model calls. If what it reads no longer fits its model, the hook fails.

A model check can be wrong, and the text it judges (a command, a file, a web page) can talk it into the wrong answer. Use it as a second opinion next to your permission rules, not as a security boundary.

| Field | Meaning |
|-------|---------|
| `prompt` (required) | The condition. `$ARGUMENTS` is replaced by the event JSON; without it, the JSON is added at the end. |
| `model` | The model to use, by any name `/model` accepts. A name this session does not have makes the hook fail; another model is never used in its place. |
| `continueOnBlock` | `prompt` only, `false` by default. See the table below. An `agent` hook always behaves as if it were `true`. |
| `onFailure` | `"block"` makes a hook that fails (no answer in time, an unreadable answer, a model that is not available, an event over the 16 KB limit below) block the action, like [`failClosed`](#fail-closed-hooks). The default, `"continue"`, lets the action go ahead. |

When the condition is **met**, nothing happens: the hook has no opinion, and your permission prompts still appear. When it is **not met**:

| Event | By default | With `continueOnBlock` |
|-------|------------|------------------------|
| `PreToolUse` | The call is refused and the turn ends. | The call is refused and the model is told why. |
| `PostToolUse` | The turn ends with a warning. | The model is told why and goes on. |
| `PostToolUseFailure` | The reason is added to what the model sees. | Same |
| `UserPromptSubmit` | A prompt you submitted is blocked. | Same |
| `PostToolBatch` | The turn ends before the next model call. | Same |
| `Stop`, `SubagentStop` | The agent keeps working up to 8 times a turn, unless the checking model says the condition is impossible. | Same |
| `PermissionRequest` (`prompt` only), `PermissionDenied` | Nothing. | Same |

Other events do not take these handlers; `/hooks` shows a warning for such a hook.

**Which model.** Without a `model` field, both use `prompt_model` from your own `config.toml` (or your organization's managed or requirements file), and otherwise the model that writes session summaries, or your session's model if that one is not available. A project's `config.toml` cannot set it.

```toml
[hooks]
prompt_model = "your-small-model"
```

**What it costs.** You pay for these calls like any other; they count in `/cost`. Nothing is called unless such a hook is configured.

- A `prompt` hook makes one call each time it runs: up to 16 KB of event JSON in (about 4,000 tokens, plus your prompt). An answer takes about 100 tokens; a reasoning model adds its reasoning. Fuigo requests a limit of 4,096 output tokens per call for both handlers where the provider supports it. **ChatGPT subscription routes drop this limit.** A hook on those routes can use more tokens before its timeout expires.
- On `PreToolUse` without a `matcher`, that is **one extra call for every tool call**: a turn with 30 tool calls makes 30 extra calls, and each tool waits for its answer. Tool calls inside subagents count too.
- On `Stop` it is one call per turn, or up to 8 if the hook keeps the agent working.
- An `agent` hook makes one to 50 calls each time it runs. Use a `matcher`, and keep it off events that fire often. It does not count toward the limit on concurrent subagents.
- The same hook in a file and in a plugin runs once. Two copies with different timeouts are two hooks.

**What is sent.** The event JSON, with its camelCase keys (the tool's input and output, or your prompt), goes to the hook's model, at most 16 KB of it. The same clipping rules apply as for [tool input](#input). The model is told when part of an event is missing. On a gate that honors `onFailure: "block"`, a cut event blocks the action before any model call. An `agent` hook also sends the files it reads. The credentials Fuigo itself uses are removed from the event JSON first. Other secrets are not recognized, so do not put a model from a provider you do not trust on events that carry them. As with every hook, a project's own prompt and agent hooks run only in a folder you trust.

---

## Managing Hooks in the TUI

### The Hooks Tab

Press `Ctrl+L` on non–VS Code family terminals to open the Extensions modal (Plugins tab), or run `/hooks` (any terminal; required on VS Code family where `Ctrl+L` is interject) to open it on the Hooks tab. In the **Hooks** tab:

| Key | Action |
|-----|--------|
| `r` | Reload all hooks from disk |
| `a` | Add a custom hook by path |
| `x` | Remove the selected hook source (asks for confirmation; press lowercase `y` to confirm) |
| `Space` | Enable or disable the selected hook |
| `f` | Cycle the status filter (All / Enabled / Disabled) |

Hooks are grouped by source: **Global**, **Project**, **Plugin**, and **Custom**.

Each hook shows:
- **Event** it triggers on
- **Command** or **URL** that runs
- **Timeout** duration
- **Status**: enabled or `[disabled]`

### Slash Commands

```
/hooks-list           # Show hooks loaded in this session
/hooks-trust          # Trust this project for hook execution
/hooks-add <path>     # Add a custom hook file or directory
/hooks-remove <path>  # Remove a custom hook
/hooks-untrust        # Revoke trust for this project
```

In the TUI pager, the individual `/hooks-*` commands do not appear in the slash-command list. The `/hooks` modal covers listing, adding, removing, and enabling or disabling hooks; project trust is managed via `/hooks-trust` (or the modal's Trust action), which writes the unified folder-trust store described above.

### Per-Hook Enable/Disable

Enable or disable an individual hook at runtime by pressing `Space` in the Hooks tab. The change takes effect immediately, without restarting the session.

Disabling a project hook applies to that folder only. Fuigo records the disable against the repository the hook came from, so a hook with the same name in another repository (a guard hook, say) keeps running there. Disables for user and global hooks are not tied to a folder. A project-hook disable saved by an earlier version, which was only a name, is left as it is and keeps applying to every repository, as before, so no disable is lost. Disabling that hook in a repository writes a disable for that repository; enabling it removes the old name-only entry too. The entries live in `~/.fuigo/disabled-hooks`.

### Mid-Session Reload

Press `r` in the Hooks tab to reload all hooks from disk. Fuigo re-reads every hook source, so this picks up changes you made to hook files during the session.

---

## Hook Annotations in Scrollback

When hooks execute, their results appear as annotations in the TUI scrollback. You can see which hooks ran, whether they allowed or denied an action, and any output they produced. These annotations appear only when the plugins UI is enabled (the default).

---

## Example: Safe Shell Guard

Block dangerous shell commands:

```json
{
  "hooks": {
    "PreToolUse": [
      {
        "matcher": "Bash",
        "hooks": [
          { "type": "command", "command": "bin/safe-shell.sh", "timeout": 5 }
        ]
      }
    ]
  }
}
```

Where `bin/safe-shell.sh`:

```bash
#!/bin/sh
INPUT=$(cat)
CMD=$(echo "$INPUT" | jq -r '.toolInput.command // empty')

# Block destructive patterns
if echo "$CMD" | grep -qE '(rm -rf /|mkfs|dd if=|:(){ :|& };:)'; then
  echo '{"decision": "deny", "reason": "Blocked potentially destructive command"}'
  exit 2
fi

echo '{"decision": "allow"}'
```

---

## Security Notes

- Global hooks (`~/.fuigo/hooks/`) run with your user permissions; treat them like shell scripts.
- User, project, plugin and agent hooks require folder trust (only managed hooks run in an untrusted folder; headless sessions treat user hooks as trusted) (`/hooks-trust` or `--trust`, the same gate as repo-local MCP/LSP) to prevent supply-chain attacks from malicious repos.
- HTTP hooks send session data; only use trusted endpoints.
- A `PostToolUse` hook decides what the model reads for that tool call — it can add instructions or replace the output outright — so trust one the way you trust a `PreToolUse` gate. The scrollback and the transcript keep the real output, so a replacement is always visible to you.

---

## Best Practices

1. **Keep hooks fast**: long-running hooks block the UI. Use background processes (`&`) or async where possible, and redirect their output, for example `npm run dev > dev.log 2>&1 &`. If a background process keeps the hook's stdout or stderr open, Fuigo waits up to 10 seconds after the hook itself exits (less if its `timeout` ends sooner), then uses what was printed by then (except a `PermissionRequest` allow, where the normal prompt shows); a decision printed by a background process after that is ignored, so print the decision from the hook itself. On Linux and macOS the background process keeps running; on Windows it ends when the hook returns.
2. **Use explicit `deny` to block**: hooks fail-open on any error by default, so a hook that crashes will not block the tool (set [`failClosed`](#fail-closed-hooks) on a `PreToolUse` or `UserPromptSubmit` hook to change that). To enforce policy, your hook must run to completion and emit `{"decision":"deny","reason":"..."}` on stdout. Always handle errors inside your script so it can return an explicit decision.
3. **Use absolute paths or relative to hook file**: scripts in `bin/` next to the JSON file are portable.
4. **Test with the modal**: press `Ctrl+L` (non–VS Code family) or run `/hooks` to verify hooks are loaded and matching before relying on them.
5. **Version control project hooks**: commit `.fuigo/hooks/` (but never secrets).

---

## Troubleshooting

- **Hook not running?** Press `Ctrl+L` on non–VS Code family (or run `/hooks` anywhere) to see if it is loaded and matched.
- **Project hooks ignored?** The folder may be untrusted. Run `/hooks-trust` (or relaunch with `--trust`).
- **Script not found?** Check the path is relative to the `.json` file and executable (`chmod +x`).
- **See errors?** Capture logs by launching with `RUST_LOG=debug FUIGO_LOG_FILE=/tmp/fuigo.log fuigo`, then check `/tmp/fuigo.log`.

## Hooks for `!` commands

A shell command you type with `!` goes through the denying hooks that are configured in settings files (user, project and managed), in this order, and stops at the first that refuses. Hooks that an SDK client registers at run time do not run for a `!` line:

1. `UserPromptSubmit` runs with the usual payload plus `shellCommand`, the command text. The `prompt` field holds the command without the leading `!`. A block refuses the command. A `!` line cannot be rewritten by this hook, and any context it adds is ignored.
2. `PreToolUse` runs with the tool name of the shell tool and the command as `toolInput`, which also carries `"userTyped": true` so a hook can tell a typed line from a model call. A deny refuses the command. An `ask` answer does not prompt: for a `!` line it counts as allow. An updated input is ignored: the command that runs is the one you typed. Added context is ignored.
3. After the command finishes, `PostToolUse` runs as for a `Bash` call (not for a command that was sent to the background). It only observes: it cannot undo the command, and nothing it adds reaches the model.

A refused command does not run. You see one line naming what refused it (the hook, with its own message), where the output would have appeared. The model is told only that a command you tried was refused by policy; it never sees the hook's message. Only a prompt you typed runs a `!` line: a scheduled task or any other automated prompt never does.
