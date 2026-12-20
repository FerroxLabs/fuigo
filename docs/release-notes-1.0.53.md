# Fuigo 1.0.53 release notes

Fuigo by Murage 1.0.53 is the biggest release since 1.0.50. It adds remote control from your phone, voice, scheduled
tasks, sharing of MCP servers between sessions, a rewind that also undoes what shell commands changed, new model and
provider set-up commands, and a long list of fixes. A few defaults change; they are listed first.

## Changes to know about

- **Sessions on one machine can message each other, and every dashboard sees them, by default.** Named sessions of the
  same user on one computer list each other and send messages, and `/dashboard` shows live sessions of other Fuigo
  windows, with peek and stop. Nothing leaves the machine. Turn it off with `peer_messaging = false` under `[features]`
  (or `FUIGO_PEER_MESSAGING=0`); `dashboard_registry = false` hides a process from other dashboards. A repository's own
  config file cannot turn either on.
- **Long sessions compact earlier.** Automatic compaction now has a cap of 400,000 tokens for interactive sessions
  (`session.auto_compact_max_tokens`; 0 turns it off). A session of 200,000 tokens or more that has been idle for five
  minutes is summarised in the background, so the next prompt does not send it cold. A prompt never waits for it, and it
  never runs in headless, non-interactive or subagent sessions (`features.idle_compaction = false` turns it off).
- **A subagent's text is no longer part of the main answer in headless runs.** In `plain`, `json`, `stream-json` and
  `acp` output the answer is always the main agent's. A script that read subagent text from stdout needs the new
  per-format table in the headless guide.
- **Protected files always ask.** No mode (always-approve, accept-edits, an allow rule, or the Auto mode fast path)
  changes a hook folder, `~/.ssh`, a shell start-up file, `/etc` or an agent settings file without asking first. A delete
  aimed at `/`, your home folder or a folder directly in it asks even when the workspace holds it.
- **Bare `fuigo install` is a plain update; `fuigo install X` and `fuigo update X` mean `fuigo update --version X`.**
- **Approvals need a deliberate key press.** An approval must be a fresh key press or click made after the card has been
  on screen for a moment and after you stopped typing; a held key, an earlier key press or a key with a modifier never
  approves. Choosing a reject row and `Ctrl+C` are never held.
- **Hardening.** Several smaller changes close gaps in how Fuigo treats paths, keys, folders and network settings. They
  only ever add a question or a refusal; none makes a rule broader. Details are in the Permissions and safety guide.
- **A custom model row that names a bundled model and reports no size now gets a 200000-token window.** Set
  `context_window` on the row to keep a larger one.
- **Model context windows now match the provider's input limits.** The GPT-5.6 models and the pinned GPT-5 and fast
  Flux routes use 922,000 tokens, the Flux reasoning route 500,000 and the Flux auto route 129,024, which compacts at 75%.
  Long sessions compact at the right point instead of too late or too early.
- **Messages from other sessions wait while a plan is reviewed or carried out.** A queued message does not join a plan
  that is running or one waiting for your approval; it runs after.

## Remote control from your phone

- **Pair a phone with a computer and drive its Fuigo sessions from the phone.** `/remote` (or `/rc`) in the terminal
  pairs a phone and lists, revokes, turns off and turns on devices; the phone follows your sessions and answers one
  request at a time.
- **It is off by default.** Turn it on with `remote_control = true` under `[features]`; a requirements policy can keep
  it off. Only an interactive session with a Murage sign-in and a paired phone connects. `fuigo remote status`,
  `fuigo remote devices`, `fuigo remote login` and `fuigo remote logout` manage it. See the Remote Control from a Phone
  guide and the Phone remote control section of the configuration reference.
- **Phone notifications.** Once you turn on notifications in Murage Remote on the phone, this computer notifies it when
  a session asks for an approval, a plan review or MCP input, asks a question, or is paused by a usage limit, and, with
  the default `push = "needs_input_and_done"`, when a turn that ran 2 minutes or longer ends. Nothing is sent while you
  have typed in the terminal in the last minute or while Murage Remote is open on that phone; a request still waiting
  is sent shortly after. Each request is notified once, and the notification goes away when you answer it.
  Notifications are encrypted so that only the phone can read them, and never carry a prompt, a command, a diff or
  transcript text. `push_preview = false` leaves the machine label and session title out of them, and `push = "off"`
  sends none.
- **After you sign this computer in again, turn notifications on once more on the phone.** A fresh opt-in is needed
  there.

## Voice

- **Dictation and spoken replies.** Press Ctrl+Space or F8 to dictate a prompt; `/voice talk` turns spoken conversation
  on and off (spoken replies need a paid Flux plan). Dictated text never runs as a command or shell line by itself, also
  after undo, history recall, queue edit or rewind. Point `[voice] local_stt_url` at a local transcription server such
  as whisper.cpp to dictate without sending audio anywhere. Fuigo stores no audio.

## Scheduled tasks and background work

- **`/loop` takes cron and file triggers.** `/loop cron "0 9 * * 1-5" <prompt>` runs in local time; `on_files` globs run a
  task when matching files change (at most once a minute, only in a trusted folder). `/loop list`, `pause`, `resume`
  and `run` manage tasks, and the tasks pane has `p`, `r` and `x` on a scheduled row. Each fire runs in a background
  subagent unless the task sets `foreground: true`. New recurring tasks expire after 30 days.
- **The tasks pane also lists your goal and the forks of the session** that are still open.
- **Scheduled-task file triggers are judged by when the change was seen,** so a task no longer fires on its own writes.

## Sessions, rewind and forks

- **`/rewind` also undoes what shell commands changed.** In a trusted git folder Fuigo snapshots the current folder at
  the start of each turn (and at the end when a command ran). The rewind offers conversation and files, conversation
  only, or files only; the picker shows `+N shell changes` and says when a turn's changes are unknown. A file it cannot
  safely restore is listed under **Not restored**, never overwritten. Ignored, secret-looking, very large and
  nested-repository files are never snapshotted. Set `features.rewind_shell_snapshots = false` to turn it off.
- **Forks and resume.** `fuigo --resume=-1` picks the same session as `--continue`, `-r -2` the second most recent one in
  the folder, and `--fork-session` works on a copy (with `--session-id` to name it). Unreadable session summaries are
  reported instead of silently hiding sessions.
- **Side questions stay open as tabs** and come back after a restart; a question asked while the connection is down is
  sent once after it comes back.
- **Dashboard.** The Agent Dashboard lists live sessions of other windows, refreshes every two seconds, shows unread
  marks, and filters as you type. A session open in another window is never deleted from here.

## Review and ship

- **`/review` grades every finding** Important, Pre-existing or Nit, says whether it is verified or likely, reads
  `REVIEW.md` files from the changed files' folders, and reviews a whole branch since it left the default branch. Use
  `--diff-file <path>` to review a saved diff in CI. `/ship` fixes every verified Important finding.
- **A GitHub Action reviews pull requests** (`FerroxLabs/fuigo/github-action/review`).
- **Plan review.** Leaving plan mode asks which permission mode to continue in. `t` approves, clears the context and
  implements in a new session that starts with the plan, your edits and comments; prompts you queued come back to the
  prompt box first. With the plan tools turned off the model cannot enter or leave plan mode, and Shift+Tab still can.
- **`/second-opinion <question>` and `/best-of-n <task>`** ask another model, or run up to four candidates and a judge.
  The guide lists their cost and the disk space each attempt takes.

## Models, providers and sign-in

- **`/models` refreshes the model list live, `/presets` saves up to ten model, effort and permission-mode presets,** and
  `/auto-mode-setup` guides Auto mode. Settings saves now update only the keys that changed and keep your comments and
  key order.
- **`/provider` adds and edits providers, lists their models, and sets up gateways, Vertex AI and Amazon Bedrock.**
- **Credentials for one launch.** `--api-key-file` and `--auth-token-file` (or `-` for stdin) supply a key or token for one
  run, kept in memory and out of `auth.json` and child environments.
- **A local Flux forwarder** (`flux_forwarder`, loopback only), **the system proxy** (`network.use_system_proxy`,
  `NODE_EXTRA_CA_CERTS`), **a prompt-cache lifetime per model** (`model.<id>.prompt_cache_ttl`) and OpenRouter
  attribution are new. The provider's prompt cache also keeps working in long sessions.
- **When a usage limit pauses a workflow,** it resumes by itself after the reset, or switches to `limits.failover_model`
  on another provider; a paused workflow survives a restart.
- **A session uses the model it was started with,** also on a cold start, and summary requests fit the window.

## MCP

- **MCP tool images show as thumbnails** under their tool call in Kitty, Ghostty and WezTerm, saved as PNG in the
  session's `images/` folder. Other terminals show text.
- **Share a local server between sessions.** With `share = true` on a server in your own config, sessions on one machine
  use one process of it. It is off by default and ignored in project and managed configs.
- **A tool cache and start on first use.** `lazy = true` starts a local server on its first call from a cached tool list,
  and `mcp.lazy_start` does it for all. After three failed automatic restarts, the next call retries a cached server
  unless you disabled it.
- **`fuigo mcp list-tools` and `fuigo mcp login`** start a server and list its tools with arguments, or sign in to an HTTP
  or SSE server, from the shell. Headers can come from a command.
- **`/untrust` stops the folder's MCP servers and hooks in every session of this Fuigo process,** child agents included.
  Idle servers stay off, and child agents drop the stopped servers' tools before their next request.

## Hooks, skills and plugins

- **New hook events:** `PostToolBatch`, `CwdChanged`, `FileChanged`, and `WorktreeCreate` and `WorktreeRemove` (with
  verified folder ownership). **Prompt and agent hook handlers** make one model call, or run a small read-only agent;
  both are billed like any call and run only when configured. `onFailure` picks block or continue.
- **Skills take arguments and can run forked or in the background,** with per-skill context costs. Rule files take
  frontmatter. Plugins can be checked against `engines` ranges and installed from git.
- **Subagents.** Read-only subagents cannot write, in every mode and after a model switch. Nesting is off by default
  (`subagents.max_depth = 1`), with a spawn budget per agent when you turn it on.
- **Notes and settings from another coding tool can be imported,** and `fuigo about` and `fuigo doctor --report --zip`
  give a redacted report to send with a bug.

## Terminal and interface

- **Diff view, approval card and narrow terminals** are redrawn; the approval card shows why Auto mode sent a call to you
  (`Ctrl+F`). Keyboard line selection in the scrollback copies only what is shown, never hidden text.
- **Program Status Protocol.** Ghostty, WezTerm and iTerm2 3.6 or later learn whether Fuigo is working, waiting or done.
- **Image paste through `fuigo wrap`** works over SSH, including inside tmux.
- **Terminal start-up, the switch to `/minimal` and sign-in order are smoother,** and pasted images are written in the
  background.

## For people who embed Fuigo

- **ACP.** `fuigo/postTurnDisplay` tells Fuigo a client shows per-turn summaries and titles; `session/new` does not wait for
  model lists; a `PreModelSwitch` hook can refuse `session/set_model`. A guide section covers the spawn arguments,
  credentials and registry sign-in.
- The 1.0.53 terminal no longer uses `currentModelId` from `models/update`; that field is the process default for new
  sessions. Use the session's `currentModelId`.
- **VS Code extension.** The extension ships with this release.
- **Packages.** Homebrew, Scoop and WinGet install commands are in the README, and a release builds the exact files a
  checked trial run built.

## Fixes

- **MCP, hooks and scheduled work:** writes to the tool cache and approvals no longer hold up a session; a file change
  made while a background task's own child still runs is passed on with the next fire; stopping a turn removes a
  queued `/compact` and says so.
- **Tool batches:** a reminder that arrives during a batch waits until every call has its result, and a batch that fails
  to start gives each call its own error.
- **Folder trust** is judged where it is used, and an unreadable trust store is read again at every use with one notice.
- **Tests and timing:** many tests that failed now and then were fixed at their cause. Sessions no longer wait for each
  other to write the log, and the turn snapshot starts git without forking the whole process.
- **Credentials:** a command-line credential prints as `<redacted>` in debug output.
