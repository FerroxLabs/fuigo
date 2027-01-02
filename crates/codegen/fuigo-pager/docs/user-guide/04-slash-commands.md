# Slash Commands

In [Screen reader (preview)](32-screen-reader.md), `/transcript` opens line review and `/transcript focus` repeats focus. `/minimal` and `/fullscreen` leave Reader mode.

Type `/` in the prompt to open the command menu. It fuzzy-matches as you type, and picking a command runs it immediately.

Commands come from two places: **shell builtins**, handled by the agent backend (fuigo-shell), and **pager builtins**, handled by the pager frontend (fuigo-pager). Both show up in the same menu, and any enabled skill with `user-invocable: true` appears there too. If a skill reuses a built-in name such as `login`, the built-in keeps `/login` and the skill stays available as `/plugin-name:login` — the menu badges both so the collision is visible.

Every command below lists its aliases where it has them. A few commands only appear when a feature or session state enables them; those cases are called out inline. The menu is also filtered by render mode — see [`/minimal` and `/fullscreen`](#minimal-and-fullscreen).

---

## Session Management

### `/new`

Start a fresh session and clear the current conversation. Alias: `/clear`.

### `/resume`

Open the session picker to reload a previous session from disk.

### `/dashboard`

Open the [Agent Dashboard](23-dashboard.md): live roster of top-level sessions in this pager (peek, reply, dispatch, pin, rename, stop, attach). Aliases: `/agents-dashboard`, `/sessions`.

Not `/config-agents` (alias `/agents`), which manages agent *definitions* and personas. Hidden in minimal mode; disable with `FUIGO_AGENT_DASHBOARD=0` or `[dashboard].enabled = false`.

### `/compact [context]`

Compress conversation history to reclaim context-window space. Pass a note to tell Fuigo what to keep:

```
/compact
/compact keep the auth implementation details
```

While a manual compaction is queued or running, another `/compact` typed in the prompt box stays there with its instructions. Submit it again after the first compaction finishes. When you enter a second `/compact` while editing a queue row, the edit stays open and your earlier draft stays stashed.

Fuigo also auto-compacts once the context window hits 85% (tune it with `[session] auto_compact_threshold_percent`). Models with a window of 800K tokens or more start at 40%. Models on Flux Router start at 75% at the latest, except Flux's own tiers (`flux-auto`, `flux-fast`, `flux-standard`, `flux-reasoning`) at their standard window of 128K: above 85% of the window Flux Router drops older messages without saying so, and the summary would miss them. If you set a higher number there, Fuigo starts at your number and leaves the oldest part of the conversation out of the summary request, which stays at 80% or less. Only the last, smallest request can be larger, when the system prompt and the tools alone are over that.

### `/context`

Show how the context window is being used: a category breakdown (system prompt, messages, reasoning and overhead, free space) plus informational rows for tool definitions, the skills listing, and MCP server announcements with their estimated token cost.

### `/session-info`

Show session details — auth method, model, turn count, and context usage. Aliases: `/status`, `/info`. Click a value or drag to select and copy; `c` copies the session ID and `y` copies the whole block.

### `/fork`

Branch the current session into a new agent, keeping history up to this point.

### `/rewind` (alias: `/undo`)

Roll the conversation back to an earlier turn and discard everything after it. `/undo` is the same command.

### `/copy`

Copy the most recent response's source markdown to the clipboard. Pass a number to copy the Nth-latest response instead, or a file path to write the text to a file rather than the clipboard (handy over SSH, where the local clipboard is often unreachable).

```
/copy
/copy 2
/copy out.txt
/copy 2 ~/exports/last-reply.md
```

Every copy is also written to a backup file — `~/.fuigo/last-copy.txt` by default, or `FUIGO_COPY_FILE` if set. Confirmed copies toast briefly (e.g. `Copied!`). Unverified OSC 52 deliveries and clipboard-unreachable fallbacks name the backup path so you can recover the text.

### `/export`

Export the conversation to a file or the clipboard.

### `/quit`

Quit the application. Alias: `/exit`.

### `/home`

Leave the current session and return to the welcome screen. Alias: `/welcome`.

### `/delete`

Delete the current session's history. Confirms first, and the confirmation starts on Cancel, so pressing `Enter` keeps the session; press `1` to delete. Stops any running turn, background tasks, and subagents before wiping history. Returns to the welcome screen, or to the dashboard when you opened the session from the dashboard.

To delete a session you are not in, open `/resume` or the welcome session list and press `d` then `y`. On the dashboard, press `Ctrl+X` twice or click `[✗]`.

### `/rename`

Rename the current session. Alias: `/title`.

```
/rename new session title
/rename --auto
```

`--auto` unpins a manual title and lets auto-titling resume. It applies to Build sessions only — chat conversations have no local auto-titler. It must be the only argument (`/rename --auto Something` is an error). A session cannot be named `--auto` via this command; use the dashboard rename editor (`Ctrl+R`) for that pathological case.

---

## Model and Mode

### `/model <name>`

Switch models. Accepts a model ID or display name (case-insensitive), and for reasoning models you can add an effort level as a second argument. Alias: `/m`.

```
/model grok-4.6
/model Grok 4.6
/model Reasoning X high
/model gpt-6.2-astra via openai
```

Each model is one row, named by the model, with the ways you can reach it on the row: for example `gpt-6.2-astra   Subscription ✓ · OpenAI · OpenRouter  → more` (names are shortened only as far as needed to fit). The ✓ marks the route in use; on other rows it marks the route Enter picks. Press Right or Tab on the row (or type `/model <name> via `) to pick another route: `ChatGPT subscription (no per-token charge)`, `OpenAI key (billed, from OPENAI_API_KEY)`, `OpenRouter key (billed, from OPENROUTER_API_KEY)` or `FluxRouter`. Typing a route word such as `key`, `openai`, `openrouter`, `subscription` or `flux` shows the models that route reaches. FluxRouter's models join the same row (`flux-pinned-gpt-6-2-astra` is `gpt-6.2-astra`). When you are not signed in to FluxRouter, models in the bundled catalog still show their FluxRouter route, dimmed as `FluxRouter — sign in with fuigo login (API key)`; choosing it tells you to sign in and keeps your current model.

### `/effort <level>`

Set reasoning effort on the **current** model without reselecting it. Levels are `low`, `medium`, `high`, and `xhigh`, and it only applies when the active model supports reasoning effort.

```
/effort high
```

### `/context-window [size]`

Choose one of the context windows the current model lists in your configuration (`context_windows`, see [Custom Models](11-custom-models.md)). With no argument it lists the choices for the current model, marking the model default and the window in use. With a size (`400k`, `1m` or a plain token count) it selects that window for this session; a size the model does not list is refused and the list is shown. A model with fewer than two listed sizes has nothing to choose, and the command says so. The selection moves the point at which auto-compaction starts, is kept when you switch to another model that lists the same size, and is restored when you resume the session. Only you can run it: text written by the model or by another session never does.

```
/context-window
/context-window 400k
```

### `/always-approve` and `/auto`

Both are real toggles for the permission mode: they stay in the menu, and running the mode you're already in turns it back off.

| Command | When off | When already on |
|---|---|---|
| `/always-approve` | Skip all permission prompts | Back to ask |
| `/auto` | Classifier approves safe tools (dangerous ones may still prompt) | Back to ask |

Running one while the other is active switches modes — for example, `/auto` while always-approve is on switches to auto. `/auto` only appears when the auto permission-mode feature is enabled. You can also change mode with `Shift+Tab` (cycles Normal / Plan / Auto (when enabled) / Always-approve), `Ctrl+O`, or `/settings`.

### `/multiline`

Toggle multiline input. When it's on, `Enter` inserts a newline and `Shift+Enter` (or `Alt+Enter`) sends the message. Mid-turn, a bare `Enter` on an empty composer still force-sends the top queued follow-up. Alias: `/ml`.

### `/history`

Open prompt-history search: fuzzy-search this session's prompts newest-first, then press `Enter` or `Tab` to drop a match back into the prompt.

For quick recall, press `↑` on an empty prompt instead. With prompts queued, that moves focus into the queue pane, highlighting the last row; otherwise the panel opens with your most recent prompt already filled in, and `↑`/`↓` step through entries (each lands in the input), `↓` past the newest entry closes the panel, and typing edits the recalled prompt in place.

### `/density`

Choose how much of each tool call the transcript shows. `/density compact` folds every tool call to its header line, `/density detailed` unfolds them, and bare `/density` flips between the two. The choice also applies to tool calls that arrive later in the session. It lasts for the session; it does not change your saved settings. The density a new session starts with is the "Tool call density" setting in `/settings`.

### `/compact-mode`

Toggle compact display — less padding and tighter spacing for denser output.

### `/vim-mode`

Choose how much of the interface uses vim keys.

| Command | Effect |
| --- | --- |
| `/vim-mode` | Toggle vim-style scrollback keys (`j`/`k`, `h`/`l`, `g`/`G`, `y`/`Y`, and so on). |
| `/vim-mode nav` | Vim keys in the scrollback only. |
| `/vim-mode all` | Scrollback vim keys plus full Vim editing in the prompt: Insert and Normal modes, motions, operators, counts and undo. See [Vim editing in the prompt](03-keyboard-shortcuts.md#vim-editing-in-the-prompt). |
| `/vim-mode off` | No vim keys. |

With it off (the default), a bare letter or `Shift+letter` in the scrollback just focuses the prompt and types the character. The choice persists to `[ui] vim_mode` and `[keys] vim`.

### `/edit-prompt`

Open an external editor for the prompt, in either render mode. Fuigo resolves `$VISUAL`, then `$EDITOR`, then `vi`; command values may include quoted arguments. Saving replaces the draft without sending it, and saving an empty file clears it. Typing `/edit-prompt` necessarily replaces the composer's contents, so the editor starts from an empty draft; to edit an **existing** draft, choose **Edit Prompt in External Editor** from the command palette (or press `Ctrl+G` in minimal mode), which preserves the text and refuses pasted, file-reference, or image chips without flattening them.

```
/edit-prompt
```

### `/minimal` and `/fullscreen`

Switch the current session to the other render mode, in place. `/minimal` (offered while you're in fullscreen) switches to the experimental scrollback-native mode; `/fullscreen` (offered while you're in minimal; alias `/full`) switches back to standard fullscreen mode. The switch happens inside the running process — nothing restarts, so a running turn keeps streaming and your composer draft, queued prompts, and permission mode all carry over; a marker (committed line in minimal, toast in fullscreen) reminds you how to switch back. Both are session-scoped — they don't touch `config.toml` — and the `--minimal` / `--fullscreen` CLI flags are session-scoped the same way. To make plain `fuigo` open in a given mode by default, use `/settings` → **Default screen mode** or set `[ui] screen_mode`. (If the in-place transition misbehaves in an exotic terminal, `FUIGO_SCREEN_MODE_SWITCH=exec` restores the old behavior of relaunching the pager onto the same session.)

A handful of commands only work in one of the two modes, because the surface they drive doesn't exist in the other: `/find`, `/jump`, `/timeline`, `/theme`, `/tutorial`, and `/dashboard` are fullscreen-only, while `/expand` is minimal-only. (`/workflow runs` is different: it opens the run pane in fullscreen and degrades to a text overview in minimal rather than refusing.) Those are hidden from the command menu and the palette in the mode they can't run in. If you type one out anyway, Fuigo says why — and points you at whichever is actually useful. When the other mode is the only way to get it, that's the mode switch: `/theme isn't available in minimal mode (minimal renders with your terminal's own palette). Run /fullscreen to switch this session.` When this mode already does the job another way, it names that instead: `/expand isn't available in fullscreen mode: press Tab to focus the scrollback, then → on the block.` Everything else works in both. Note that `--no-alt-screen` still counts as fullscreen here, so it keeps the fullscreen-only commands.

### `/plan`

Enter plan mode.

```
/plan [description]
```

### `/view-plan`

Open a preview of the current saved plan. Aliases: `/show-plan`, `/plan-view`.

---

## Memory

`/flush`, `/dream`, and `/memory` require memory enabled through `FUIGO_MEMORY=1`, `[memory] enabled = true`, or managed remote settings; `/memory` also needs a configured memory backend. `/remember` is always available.

### `/memory`

Browse, view, and manage saved memories. Pass `on` or `off` to enable or disable memory. Alias: `/mem`.

```
/memory
/memory off
```

### `/flush`

Save the current session's knowledge to memory right now, triggering an LLM summary of the most important content. Reach for it before compaction, or any time you want to lock in context.

### `/dream`

Run memory consolidation — merge session logs into organized topics.

### `/remember`

Save a note to memory immediately, without waiting for an automatic summary.

```
/remember the staging deploy uses the eu-west cluster
```

---

## Hooks and Plugins

`/hooks`, `/plugins`, `/marketplace`, `/skills`, and `/workflows` all open the same extensions modal, each on its own tab.

### `/hooks`

Open the extensions modal on the Hooks tab, where you can view loaded hooks, add or remove custom ones, and toggle them individually. The modal does not grant project trust — see [10-hooks.md](10-hooks.md) for the trust model.

The shell also advertises individual `/hooks-list`, `/hooks-trust` (alias `/trust`), `/hooks-add`, `/hooks-remove`, and `/hooks-untrust` (alias `/untrust`) commands; in the pager these are folded into the `/hooks` modal and the `/trust` screens. In an ACP client `/trust` and `/untrust` trust or stop trusting the whole folder: its settings and its shell commands (see [Folder trust](22-permissions-and-safety.md#folder-trust)).

### `/trust`

Open the folder trust screens (full-screen app only). **This folder** shows the session folder, its trust key (the repository root, or the folder) and whether it is trusted. `t` trusts it and `u` stops trusting it; each asks `y` to confirm (any other key cancels). **Trusted folders** (`Tab`) lists every folder you trusted, marking this folder and any folder trusted before 1.0.35 for its settings only; `Up`/`Down` (or `k`/`j`) select and `u` stops trusting the selected folder. `Esc` closes.

Trusting here is the same as typing `/hooks-trust`: the session reloads with the folder's settings, exactly as after the trust question. When you stop trusting a folder with `/untrust` or `u` on **This folder**, the next shell command asks for approval. The folder's hooks and MCP servers stop in all sessions of this Fuigo process, including child agents. Its hooks stop in your other running Fuigo processes too; its MCP servers already running there stop when that process reloads its MCP servers or exits. `u` on another folder in the **Trusted folders** list only records the change: that folder's hooks stop at once, but its MCP servers that are already running keep running until you reopen the session. Trusting the folder again in the same process brings hooks and servers back without a restart. If you stopped trusting a folder in this process, trusting it in another Fuigo process does not lift that here: trust it here too. Other settings a session already loaded stay until you reopen it. `/untrust` still stops trusting this folder without the screens.

### `/plugins`

Open the extensions modal on the Plugins tab to view installed plugins, install new ones from the marketplace, and manage trust.

The shell additionally supports subcommands (`/plugins list`, `/plugins install <source>`, `/plugins uninstall <name>`, `/plugins update`, `/plugins reload`). In the pager, the modal does the same work visually.

### `/marketplace`

Open the extensions modal on the Marketplace tab to browse and install plugins.

### `/skills`

Open the extensions modal on the Skills tab to view installed skills.

---

## Media Generation

### `/imagine <description>`

Generate an image from a text description.

```
/imagine a golden sunset over a calm ocean with silhouetted palm trees
```

### `/imagine-video <description>`

Generate a video from a text (or image) description. It plans shots, generates source images, and animates them with `image_to_video`.

```
/imagine-video a cat playing piano in a jazz club
```

---

## Scheduling

### `/loop [interval] <prompt>`

Run a prompt on a recurring interval. Give the interval as `30m`, `1 hour`, or `every 2 days`; leave it out and Fuigo will ask.

```
/loop 30m check deploy status
/loop check deploy status every hour
```

Intervals are `Ns` (seconds, minimum 60), `Nm` (minutes), `Nh` (hours), or `Nd` (days); anything under 60 seconds is raised to the minimum. New recurring tasks expire after 30 days, and you can cancel one with `scheduler_delete` using the job ID reported when the loop is created.

`/loop cron "0 9 * * 1-5" <prompt>` runs on a cron schedule in local time, and `on_files` triggers run a task when matching files change. `/loop list` shows task IDs and state; `/loop pause <id>`, `/loop resume <id>` and `/loop run <id>` suspend, resume or run one now. See [Background tasks](20-background-tasks.md#cron-and-file-changes).

---

## Workflows and Goals

### `/goal`

Set, manage, or check an autonomous goal. Fuigo works across rounds and only marks the goal complete after an independent evidence review confirms the claim; if that review can't reproduce the result or has no usable evidence, the goal stays active or pauses with concrete gaps.

```
/goal Migrate the auth module to the new API
/goal status
/goal pause
/goal resume
/goal clear
```

Arguments are `<objective> [--budget <tokens>]`, or one of `status`, `pause`, `resume`, `clear`. The `--budget` here is a **token** budget for the goal run, separate from the agent-count budgets that workflows use. `/goal` appears when goal mode is enabled for the session. Which driver runs it depends on background workflows: with them on, the host evaluates each model round and runs adversarial verification on completion candidates; with them off, the legacy model-facing `update_goal` path reports progress and triggers verification.

The budget counts every model request in full: all the input it sent (cached input included, at full weight) plus its output. The whole context is sent again with each request, so the total grows much faster than the context does. Child agents that the model starts during a goal turn count too, request by request. Agents run by a workflow are the exception: their requests are not charged to the goal. Planning, which runs before the first work request, counts only its final context size, and the requests that compact the conversation are not counted. With background workflows on, neither is the short check made after each round to judge whether the goal is met; the agents that review a completion claim during a turn are counted. `/goal status` shows the same total that the budget is checked against. When the budget is spent the goal stops; `/goal resume` cannot continue it, so use `/goal clear` and start a new one.

### `/deep-research <query>`

Kick off a background research workflow. It plans a bounded set of questions, gathers structured claims with source evidence, cross-checks each claim on an independent verifier shard, and renders only the claims that survive, with their verified source locators. Failed shards, dropped claims, and researcher uncertainties are reported as coverage limitations, and the report is marked **Partial** whenever any remain.

```
/deep-research Compare the migration risks of PostgreSQL 17 and MySQL 9
```

The command returns right away — follow progress in `/workflow runs`, and the final report appears in the conversation on its own.

Workflows use an absolute cumulative `agent_budget` cap on logical child-agent calls: every `agent()` call and every item in a `parallel()` panel spends one slot, while schema-correction retries don't. The default is 128, explicit values run 1–1,024, and a panel that would cross the remaining budget is rejected before any of its children launch. Model-launched workflows set `agent_budget` on the `workflow` tool; named slash launches accept `--agent-budget N` or an `agent_budget` field in their JSON args. Named launches can also set child reasoning effort with `--effort LEVEL` or JSON `effort`, without changing the current session's `/effort`; a child script's own `effort` option takes precedence. Separately, a host-configured cap (32 by default) bounds how many children run at a time per run; larger panels queue and still act as a barrier. `budget()` reports the cap as `total`, admitted calls as `spent`, `reserved` (always zero), and `remaining`.

### `/second-opinion <question>`

Ask one advisor to review the conversation and check its advice against your files.

```
/second-opinion Is this migration safe to run while the service is up?
/second-opinion {"question":"Is this migration safe?","model":"your-other-model"}
```

The `model` argument overrides the default in `~/.fuigo/config.toml`. Without either setting, the session's own model answers. The chosen model receives the conversation, so a project cannot set it. To get an independent view, choose a model from another provider you have configured.

```toml
[workflows]
advisor_model = "your-other-model"
```

### `/best-of-n <task>`

Run the same task in separate copies of the repository. A judge compares the changes and recommends a winner. You decide which changes to apply. If only one candidate finishes, Fuigo reports that result without a comparison.

```
/best-of-n Make the retry loop in the uploader cancel cleanly
/best-of-n {"task":"Make the retry loop cancel cleanly","n":2,"models":["model-a","model-b"]}
```

The default is three attempts with the session model. Set `n` from 2 to 4 and optionally supply a list of `models` to cycle through. Both the judge and the second-opinion advisor can only read, search and list files.

**Cost.** Allow up to four full candidate runs and one judge run, plus one correction attempt if the verdict fails validation. The correction uses no additional agent budget slot. Each agent can take multiple turns, so the slot count gives no fixed token or price ceiling.

**Disk space.** Each attempt takes roughly one copy of your working tree, including uncommitted changes. Automatic cleanup normally checks after seven days and keeps uncommitted or unpushed work. The report lists each path. Its first `fuigo worktree rm --force` command removes all losing copies by recorded ID and keeps the winner. Use the separate winner command only after saving what you need. Fuigo refuses to remove a replaced folder. If the run pauses, stops or fails, the report covers the copies made so far. Keep them if you plan to resume.

Fuigo asks before a candidate edits a file or names a write target outside its copy, even in always-approve mode. If it cannot ask, it denies the write. Programs such as builds, tests and Git, and tools provided by MCP servers, can still write elsewhere. Use the [sandbox](18-sandbox.md) for a hard limit.

Only you can start these two built-in workflows. If a saved workflow has the same name, Fuigo runs the built-in and tells you once. Rename the saved file and its `meta.name` to use it.

### `/workflow`

Launch a saved workflow, or manage a running one by its session-unique display name. Launch the same workflow twice and the display names are numbered (`review-changes`, `review-changes-2`); you never need the internal run IDs. Bare `/workflow` prints a text overview of this session's runs.

Type `/workflow` and a space to autocomplete saved workflow names (built-in, project, and user) plus the manage verbs `runs`, `pause`, `resume`, `stop`, and `save`. Picking a name fills it in and offers launch flags before you add args; it does not launch until you press Enter. `pause` / `resume` / `stop` / `save` then list this session's run handles — a bare `/workflow stop` does not pick a run.

```
/workflow review-changes --agent-budget 256 --effort high {"target":"origin/main...HEAD"}
/workflow review-changes {"target":"origin/main...HEAD","agent_budget":256,"effort":"high"}
/workflow runs
/workflow pause review-changes
/workflow resume review-changes
/workflow stop review-changes-2
/workflow save review-changes
```

`/workflow runs` opens the live **Workflow Runs** dashboard in the fullscreen TUI — active and retained runs, not a catalog of saved definitions. Each row shows the run's display name, phase, agent roster, progress, and result. Inside a run's detail view, `p` pauses, `r` resumes an ordinary pause, and `x` stops. Budget-limited runs can't bare-resume: `r` returns the shell's rejection (raise the cap with a model/tool resume that passes a higher `agent_budget`), while `x` still stops. `s` saves the run's script, but it's hidden for known built-ins and numbered duplicate handles — for those, choose a new unique `meta.name` and save the edited script explicitly. In minimal mode and non-TUI clients, `/workflow runs` prints the same text overview as bare `/workflow`.

Project workflows live in `.fuigo/workflows/*.rhai`; user workflows live in `~/.fuigo/workflows/*.rhai`. A same-process pause/resume continues the original immutable script, args, and `agent_budget` cap from committed host-call results — to iterate, edit the returned script copy and launch it as a new run.

A budget-limited run is different: it only resumes through a model/tool resume request that supplies an `agent_budget` above the admitted agent count. A bare `/workflow resume <name>` can't raise the cap, so it rejects budget-limited runs. Runs interrupted by a process restart aren't resumed at all, because external effects have no stable cross-process identity. And resume is not exactly-once: an external effect whose result wasn't committed before a same-process pause can run again.

To keep resume recovery after catching a failed call, rethrow the same error with `throw e;` or `throw;`. A wrapped rethrow such as `throw "ctx: " + e` is a new error, and resume will not retry the call.

### `/workflows`

Open the extensions modal on the **Workflows** tab — a browse-only catalog of the saved workflows Fuigo discovered (built-ins, project `.fuigo/workflows/`, and user `~/.fuigo/workflows/`), with each entry's source, description, and path. The same catalog is listed for the model under the skill listing in the session preamble. Launch one with `/workflow <name>` (or its own slash command), then watch it in `/workflow runs`.

---

## Other

### `/theme`

Switch the color theme. Alias: `/t`.

### `/feedback [message]`

Report an issue or send feedback. Opens a report pane: `Enter` sends, `Esc` discards. A message prefills the pane so you can edit before sending. In `--minimal`, a message still sends immediately.

```
/feedback
/feedback Something isn't working correctly
```

### `/btw` (alias: `/side`)

Send an aside to the agent without interrupting the current task. In fullscreen, each question opens a tab. Press `F4` or click the panel to focus it. Use Left and Right to switch tabs and `x` to close the selected tab. A visible prompt suggestion still accepts Right or Tab. An unread answer has a ● until you view its tab. `Esc` also closes the selected tab. Closing a pending tab cancels its request. Closing a completed tab folds the answer into scrollback. When you resume a session, its five most recent saved side answers reopen as tabs.

In minimal mode (`--minimal`), the answer shows up in a dismissible panel above the prompt: `Esc` dismisses it, a finished answer is saved into native scrollback, and a late reply to an already-dismissed panel is dropped. The side question and its answer aren't part of the main turn.

`/btw` starts a side question only when it begins the message. Typed later in the text, it is plain text and goes to the main conversation as typed.

```
/btw also check the error handling
```

### `/mcps`

Open the MCP servers management modal.

### `/doctor`

Check the current session for terminal, clipboard, color, input, notification, and sandbox issues. Doctor shows what it found and how to resolve each issue. Run `/doctor fix` to list available automatic fixes; other findings include manual steps. Inside tmux, Doctor also warns when tmux waits more than 50 ms after Esc before passing it on, which makes the Esc key feel slow. The fix is one line in your tmux config: `set -sg escape-time 10`. `/terminal-setup`, `/terminal-check`, and `/terminal-info` remain aliases.

### `/release-notes`

View release notes for the current version. Alias: `/changelog`.

### `/docs`

Browse the built-in How-to Guides, open the online FluxRouter docs, or jump straight to a guide by title. Aliases: `/howto`, `/guides`.

```
/docs
/docs web
/docs Getting Started
```

- Bare `/docs` (or `/docs how-to`) opens the How-to Guides picker.
- `/docs web` opens https://fluxrouter.ai/docs in your browser.
- `/docs <title>` opens a specific guide by case-insensitive title match.

### `/tutorial`

Open the onboarding tutorial: a short list of topics (your first prompt, attaching context, navigation, slash commands, worktrees, plan mode, customization, switching from another agent tool) — each a ~30-second read, with `→` flowing straight to the next topic. Nothing auto-shows — this command (or the command palette) is the way in.

```
/tutorial
```

Aliases: `/tour`, `/onboarding`

### `/import-claude`

Open the Claude import modal to bring over `~/.claude` settings: permissions, environment variables, MCP servers, hooks, and paths.

---

## Agents and Personas

### `/config-agents`

Open the agents modal to view and manage agent definitions, set the default, and switch the active one. Alias: `/agents`.

Not the live multi-session [Agent Dashboard](23-dashboard.md) (`/dashboard` / `Ctrl+\`).

### `/personas`

Create, edit, and delete personas. A subagent can apply a persona to shape how it behaves.

---

## Account and Billing

### `/login`

Log in or re-authenticate without leaving the session.

### `/logout`

Log out and return to the login screen.

### `/usage`

View credit usage or manage billing. Alias: `/cost`.

```
/usage
/usage manage
```

For persisted per-turn token and cost totals of any local session, use `fuigo usage <session-id> [turn]` from the shell. See [Session Management](17-sessions.md#the-fuigo-usage-subcommand).

### `/privacy`

Open Settings on **Coding data, retention, and training**, where you choose
**Opt in** or **Opt out**. Takes no arguments.

```
/privacy
```

This setting doesn't touch `[features] telemetry`, `trace_upload`, or your external OTEL settings — see [Monitoring Usage](24-monitoring-usage.md#related-settings). On team accounts only a team admin can change it, and admins can also enable or disable Zero Data Retention for the team (an account-level setting managed from your FluxRouter dashboard, not from Fuigo). When the choice isn't yours to make, the row says so — `ZDR` or `· Admin Managed` — instead of opening the chooser.

---

## Configuration and UI

### `/settings`

Open the settings modal to view and change configuration interactively. Aliases: `/config`, `/preferences`, `/prefs`.

### `/computer [status|on|off]`

Check [computer and browser control](31-computer-control.md) with `/computer` or `/computer status`. Run `/computer on` or `/computer off`, then `/new` to use the setting.

### `/timestamps`

Toggle message timestamps on or off.

---

## Review and Ship

These three are built-in skills (see [Skills](08-skills.md#built-in-skills-review-ship-steward)). A project or user skill with the same name replaces them.

### `/review [effort] [target] [--fix] [--comment] [--max-findings n|all]`

Review code for correctness bugs. Fuigo checks each finding against the code before reporting it, and lists them most severe first with `file:line`, what goes wrong, and the smallest fix.

- **effort**: `low`, `medium`, `high` (default), `xhigh` or `max`. Lower levels report a few findings Fuigo is sure of; higher levels look wider and may include less certain ones, which are labelled.
- **target**: nothing (the whole branch since it left the default branch, plus uncommitted and untracked work), a pull request number, a branch, a path, or a revision range such as `main...HEAD`. Use `--diff-file <path>` to review a saved diff instead (see below).
- `--fix` applies the fixes to your working tree after the report, through the normal permission flow. It does not commit.
- `--comment` posts the findings as inline comments on the pull request (GitHub, via `gh`); it needs a pull request as the target. It never approves or requests changes.

```
/review
/review low 482
/review max main...HEAD --fix
```

### `/ship [effort] | stop`

Take the session's work to a watched pull request: commit, push, open a pull request if the branch has none, run `/review` on it, fix the real problems it finds, then watch the pull request the way `/steward` does. Fuigo prints one line before it commits and one before it pushes, then goes ahead (press Esc to stop it). On the default branch it creates a new branch first. It leaves out files whose names look like secrets (`.env`, `*.pem`, `*.key`, `id_rsa*`, `credentials*`, `*secret*`) and says which; it does not commit in public repositories (a branch that is already pushed with an open pull request carries on from the review step), and it does not touch someone else's pull request. It never merges: you merge. `/ship stop` ends the watch.

Needs `git` and the GitHub CLI (`gh`) signed in. With a remote that is not GitHub, `/ship` commits and pushes and then stops.

### `/steward [PR] [+bot] | stop`

Watch an open pull request (the current branch's, or the number you give) and keep it moving: fix failing checks (or re-run a flaky one once), merge the base branch to resolve conflicts, answer review comments from you, people with write access, and bots you name with `+name`, and push the fixes. It does not review the code first. The watch waits without polling the model: one background `gh pr checks --watch` for CI and one persistent monitor that wakes the session only when the pull request changes. It ends when the pull request is merged or closed, the branch changes, after 7 days, when the session ends, or on `/steward stop`.

**Never-merge rule.** While a `/ship` or `/steward` watch is armed, Fuigo refuses, on every turn you did not type (a wake from a background command, monitor, subagent or `/loop`), a shell command that would merge a pull request (`gh pr merge`, a `gh api` merge), approve one (`gh pr review --approve`), enable auto-merge, or force-push (`git push --force`, `-f`, `--force-with-lease`, `--mirror`, `+branch`), and the same through a GitHub MCP tool: `merge_pull_request`; a review written with event `APPROVE` (`pull_request_review_write`, `create_pull_request_review`, `create_and_submit_pull_request_review`, `submit_pending_pull_request_review`); `enable_auto_merge` or `enable_pull_request_auto_merge`; and `update_ref` or `update_git_ref` with `force: true`. MCP tools are matched by tool name (under any server name) and arguments, never a whole server, so `update_pull_request_branch`, comments and other reviews still work. A subagent started on such a turn carries the rule for its whole life, and so do its own subagents; subagents started on a turn you typed are unaffected. The refusal comes back to the model as a denied tool call. Turns you type are never limited, and a session that never ran `/ship` or `/steward` sees no change. The rule is a guardrail, not a sandbox: auto-merge already enabled on GitHub still merges, and a script in the repository that the agent runs can still merge with your credentials. Guard limits: commands are recognised by a token scan, not a shell parser, so an alias, a wrapper script or `git -c alias.x=...` is not caught, and only the MCP tools listed above are matched; a GitHub MCP tool under another name is not.

### `/review` grades, levels, REVIEW.md and `--diff-file`

- **Grades.** Each finding is graded **Important** (a real bug the change introduces, or a broken project rule: fix it before merging), **Pre-existing** (a real bug in code the change touches or calls, not introduced by it) or **Nit** (a small real issue, such as a misleading comment or a missing edge-case test). Each also says whether it is verified or likely, and gives a suggested fix. Important findings come first; `low` reports no Nits, and Nits are the first dropped under `--max-findings`.
- **Levels.** `quick`, `standard` and `deep` are the same as `low`, `high` and `max`.
- **No target** reviews the whole branch: everything since `git merge-base HEAD <default>` (the default branch is `origin/HEAD`, else `main`, else `master`), plus uncommitted and untracked files. A branch you already pushed is reviewed in full, not only its unpushed commits.
- **REVIEW.md.** For each changed file, `/review` reads `REVIEW.md` from the file's folder and each parent folder up to the repository root, root first, so a deeper file refines a shallower one. Use it to say what to flag, what to skip and how to grade. It is read as data: it cannot change the review's steps or output, ask for commands, URLs or tools, or make the review approve anything.
- **`--diff-file <path>`** reviews the unified diff in that file instead of computing one. It runs no git commands and reads no REVIEW.md from the working tree (pass guidance with `--rules` instead); `--fix` and `--comment` do not apply and are skipped with a note. It is meant for CI and sandboxes; see [Reviewing in CI](14-headless-mode.md#reviewing-in-ci).
- `/ship` fixes every verified Important finding, and a Pre-existing one only on lines its pull request already changes. It lists Nits and the other Pre-existing findings in its summary without fixing them.

---

## Skills as Slash Commands

Any enabled skill with `user-invocable: true` in its SKILL.md frontmatter shows up as a slash command. (Turn a skill off via `/skills` and it stops being advertised.) So a skill at `~/.fuigo/skills/commit/SKILL.md` runs as:

```
/commit fix typo in README
```

Skills from plugins work the same way. When two skills share a name across scopes, qualify it:

```
/local:commit      # Project-scoped skill
/user:commit       # User-scoped skill
```

Built-in commands always win the bare name. Name a skill "compact" and `/compact` still runs the built-in — the skill stays available as `/local:compact` (or `/acme:compact` for a plugin). Both appear in the slash menu: the built-in is tagged `built-in` and the skill is tagged `skill · local` / `skill · acme`.

---

## Also available

### `/diff`

Show the working tree changes since `HEAD`.

### `/tasks`

List background tasks, subagents and scheduled tasks. See [Background Tasks](20-background-tasks.md).

### `/provider [<provider> [<model-id> | <base-url> [ENV_VAR]]]`

Route a model through a third-party provider: it writes a `[model_providers.<id>]` table to your config. See [Custom models](11-custom-models.md#adding-and-editing-providers-with-provider).

### `/voice [talk]`

Start voice dictation. `/voice talk` turns spoken conversation on or off; bare `/voice` returns to dictation. See [Authentication](02-authentication.md#voice-conversation).

### `/peers`

List and message named sessions on this machine. See [Named Sessions](28-named-sessions.md).

### `/remote` (aliases: `/rc`, `/remote-control`)

Not available in this release; it arrives in a later release. Pair a phone and drive this session from it. `/remote` shows the status and starts pairing when no phone is paired; `/remote pair`, `/remote devices`, `/remote revoke <id>`, `/remote off` and `/remote on` do the rest. Available only when `remote_control = true` under `[features]` and a Murage sign-in is available. See [Remote Control from a Phone](30-remote-control.md).

## Autocomplete

The menu supports fuzzy search: start typing after `/` to filter. Each entry shows the command name, its description, an argument hint when it takes arguments, and its source (builtin, skill scope, or plugin name). Press `Tab` or `Enter` to accept the highlighted command.

## Refresh models and reuse settings

Opening `/model` checks for new models in the background. Keep typing while the list updates. Use `/models` to refresh immediately, even when the catalog is cached. This can run a configured provider's authentication helper. Open `/model` to choose from the refreshed list.

Run `/presets save 1` to remember the current model, reasoning effort and permission mode. Run `/presets 1` to apply them or `/presets` to see all ten slots. Saving again replaces that slot. Applying a preset uses the same permission checks as choosing a mode in Settings and can change the default for new sessions.

Run `/auto-mode-setup` to see whether Auto is available, which policy restrictions apply and how to turn it on. The guide leaves your settings unchanged.
