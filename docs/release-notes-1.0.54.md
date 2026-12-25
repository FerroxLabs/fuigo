# Fuigo 1.0.54 release notes

Fuigo by Murage 1.0.54 is mostly a reliability and speed release. It makes the sandbox start faster and hold better,
keeps your own edits safe when you reject or undo the agent's, shows pictures as small thumbnails you click to grow, and
fixes a long list of faults. A few behaviours change; they are listed first.

## Changes to know about

- **Sandbox users: close older Fuigo windows first.** Before you use the `strict` or `minimal` sandbox, close Fuigo
  windows that still run a version before 1.0.54.
- **Under `strict` and `minimal`, commands can no longer create new files at the top of `~/.fuigo`.** If a program
  outside Fuigo replaces or moves a file that is read-denied, new commands are blocked until you restart Fuigo; hooks
  keep running.
- **Driven sessions stay off other dashboards.** Sessions that another application or editor runs through Fuigo, and
  headless runs, no longer appear on other Fuigo dashboards or open a local socket unless you turn on
  `dashboard_registry` or the application opts in to session messages. Opting in to messages does not list them.
- **Messages between sessions need a sender Fuigo can verify.** An unattended session refuses a message from a sender it
  cannot verify, and the sender must have opted in too.
- **Untrusting a folder also stops your own hooks in the other open sessions of that folder,** until you trust it again.
- **Administrator pins win over the environment.** A `requirements.toml` or `managed_config.toml` you made by hand in the
  Fuigo home keeps applying.
- **Output of a direct MCP call is capped at 20 KB.** The full text is saved to a file named in the result, and is never
  overwritten. A `PostToolUse` hook sees the capped text. Pictures over about 7.8 MB, more than five pictures in one
  result, and inline PDFs do not reach the client application.
- **The MCP server list sent to client applications hides environment values and secrets in URLs.** A definition that
  holds a hidden value is refused when a client tries to save it back.
- **A goal whose budget ends on its last answer now exits with the budget code.**
- **Refusals from Flux Router end sooner outside the terminal UI.** When a coded refusal asks for more than 90 seconds of
  waiting in a row, the turn ends with its code instead of staying silent.
- **`fuigo update --check` says "Couldn't check" and exits 0** when the registry cannot be reached.
- **On a network home folder, a computer whose name is longer than 24 characters** starts its per-computer Fuigo
  databases afresh once.

## Sandbox

- **Starting is much faster when many files are read-denied.** With 300 such files a start went from 531 to 284 ms, with
  2,800 files from 29.5 to 11.1 s. Above about 2,900 files the sandbox still cannot start.
- **Stopping Fuigo stops it.** A signal sent to a sandboxed Fuigo (`-p`, the terminal UI or `agent serve`) now ends the
  program inside the sandbox too; before, it went on running.
- **A subagent that could not get its own worktree says so.** Under `strict` and `minimal`, or outside a git repository,
  it works in the shared folder, and its result now starts with that.
- **`agent serve` works under `strict` and `minimal`:** worktree lists and database commands, hooks, resume and restore.
- **`strict` and `minimal` start with a git or GnuPG home folder,** and a sign-in renewed in one window stays valid in the
  others.
- **Known limit:** under `read-only`, `fuigo -w` fails for some folder layouts.

## Edits, rewind and worktrees

- **Reject keeps your lines.** Rejecting an agent's change in VS Code undoes only the agent's lines. When you, a formatter,
  a hook or a command changed the same place, Fuigo asks first. An edit made through a symbolic link cannot be rejected,
  and an untracked non-text file cannot be restored.
- **`/rewind` restores more exactly.** It sees a file created in a folder of ignored files (`bar/*` with `!bar/keep.rs`),
  gives back an executable bit, keeps the git index, and fails with a message instead of doing nothing. A temporary file
  that vanished can still show as "Not restored". Passes are faster when little changed (100,000 files, nothing changed:
  380 to 81 ms).
- **Applying a worktree is byte for byte,** compared with the state the worktree started from. It reports conflicts instead
  of replacing uncommitted work, and saves what it replaces first.
- **Copied patches are exact,** also for CRLF files and a missing newline at the end. Edit details over 256 KiB are left
  out for that edit.
- **`apply_patch` keeps every change** when a patch moves files or names the same path twice.

## Pictures

- **Pictures start small and grow when you click them,** in Kitty, Ghostty and WezTerm. This covers MCP results, pasted
  images and local images that an answer links or the agent opens, also over SSH.
- **ChatGPT models now see the image files they open.** Before, they got the raw file as unreadable text. PDFs reach them as
  text.
- **Text right after a picture in a tool result no longer loses its first word,** and the picture stays intact.

## Models and providers

- **The model you choose is kept** when you switch model or effort and when a session starts or resumes, also with a
  deployment key and a Flux key but no sign-in.
- **Claude models get only the settings they accept.** On Opus and Sonnet 4.6, extra-high effort is sent as high; Opus 4.5
  now gets an effort; older models no longer get settings they reject.
- **A cut reply is not taken as complete.** Streams end on their final event, and a reply cut in the middle is retried or
  reported. Clients that declare `fuigo/partialCost` are told when a turn has a cut model call. In the terminal
  UI and in headless output, the cost of a reply that was cut and then retried still shows as complete.
- **`/login` has a row to remove a saved key:** "Sign out of Flux", or "Remove saved key" when Fuigo uses another API
  address.
- **Fewer tokens:** the session title refresh reuses the prompt cache, and tool search results are sent compactly.

## MCP, hooks and workflows

- **A restarted tool server that refuses the old session** is reconnected, and the call is sent once more. A call the
  server may already have run is never sent again.
- **Hooks:** notification hooks run; a hook no longer waits for a background child that holds its output open, and an
  "allow" from output that did not finish still asks you. `SubagentStart` hooks can add context.
- **`--no-subagents` and `--no-plan` work with any agent,** in `-p` and in the terminal UI. With a shared leader and your
  own agent file they still have no effect.
- **`/goal status` and the goal's budget count what the goal really spent,** subagents included. Image, memory and web
  search calls are not counted yet.
- **A client that stops reading** is disconnected at 512 MiB of waiting data, so it no longer fills memory.

## Speed

- **Code index:** started in a subfolder, it no longer reads every file again (3,938 files: 6 to 9.5 s before, about
  0.06 s now). There is no code navigation when the repository is your home folder.
- **Terminal UI:** typing in a long prompt (1.69 to 0.04 ms a frame), refreshing a search (12.9 to 0.7 ms) and starting in
  tmux (16.2 to 4.4 ms per query).
- **Large pictures and web pages no longer hold up the session** while they are converted.
- **Leaving Fuigo waits at most 2 seconds, not 5,** for a usage-reporting server that does not answer.
- Session search, worktree cleanup and start-up indexing are faster too.

## Fixes

- **Search** keeps its results and says which files were skipped; one unreadable folder no longer fails a search.
  Read-denied files stay out of path hints and language server results. Search and language servers follow the shell
  environment policy.
- **Pasting** a block that ends in a backslash keeps the backslash when you press Enter.
- **After a reconnect,** permission cards that can no longer be answered go away and your draft comes back.
- **Phone pairing** no longer fails when you enter the code early (up to 30 seconds).
- **Folders whose names are not valid text (Linux)** can be opened. They are kept apart, are never trusted, and existing
  memory is not moved to them.
- **Updates for pnpm, yarn, bun and volta installs:** `auto_update = false` is honoured at start, a failed check is tried
  again after an hour, `fuigo agent` no longer waits for the check, minimal mode shows the update command, and Yarn is
  recognised on Windows.
- **Status line:** in a folder you have not trusted, your script runs from your home folder.
- **Rendering:** long formulas and long streamed code lines no longer slow the screen; a long code line shows plain until
  it ends.
- **Workspace server:** reading a whole file over 4 MiB is refused (ask for a range), a bad search pattern is an error,
  `--upload-queue-enabled false` works, two windows can renew a sign-in at the same moment, credentials no longer show
  in its logs, and a second daemon needs its own `--diag-socket`.
- **The PDF reader is updated.** It finds text in more documents, reads only the visible part of a cropped page, and draws
  very large pages at a lower resolution.
- **Web search** waits up to 300 seconds for an answer.
- **Hardening.** Several changes close gaps in how Fuigo treats folders it has not been told to trust, saved credentials
  and the files the sandbox protects. We recommend updating.

## For people who embed Fuigo

- **Folder trust per turn.** The `session/prompt` response carries `projectTrusted` in its `_meta` on turns that ran the
  model, and so does the reply of `_fuigo/hooks/list`. Treat a missing value as not trusted.
- **`fuigo/partialCost`** is a client capability for turns with a cut model call. Both are in the agent mode guide.

## VS Code extension 0.1.1

The extension is released on its own tag. Reject keeps your own changes, there are new commands to fix problems, resolve
merge conflicts and review the session's changes, and a reviewed edit is saved only into the exact file its diff showed.
See the extension's own changelog for the full list.
