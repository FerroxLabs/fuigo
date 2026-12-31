# Session Management

Fuigo saves every conversation to disk automatically. Whether you work in the TUI, in headless mode, or over agent stdio, Fuigo records the exchange as a session. You can resume, rewind, or compact it. This document describes how to manage sessions.

---

## What Sessions Are

A session is a persistent conversation with full history. It includes:

- All user prompts and agent responses
- Tool calls and their results
- TODO/task list state
- Rewind points for undoing later turns
- Token usage and turn counts
- Subagent sessions (when enabled)

Sessions are identified by a unique session ID (a UUIDv7 when Fuigo generates it; a client may supply its own ID with `-s`) and stored on disk under `~/.fuigo/sessions/`. Set `FUIGO_HOME` to override the base directory; when it is unset, Fuigo uses `~/.fuigo`.

---

## Storage Layout

Fuigo stores each session in its own directory, grouped by working directory. It URL-encodes the working directory to name the group. When the encoded name exceeds 255 bytes, it instead uses a slug plus a hash and records the original path in a `.cwd` file inside the group.

```
~/.fuigo/sessions/<encoded-cwd>/<session-id>/
  summary.json            # metadata: summary/title, timestamps, model ID, message counts
  updates.jsonl           # ACP session update stream (conversation + tool calls)
  chat_history.jsonl      # raw chat messages sent to the model
  plan.json               # TODO/task list state
  rewind_points.jsonl     # rewind points for /rewind undo
  signals.json            # session signals (token usage, tool/turn counters)
  feedback.jsonl          # user feedback and ratings
  compaction_checkpoints/ # saved state from compaction (manual or auto)
  subagents/              # per-subagent metadata (meta.json); the child sessions live in the normal sessions tree
```

`summary.json` is the index entry. It records the session summary and generated title, the model ID, the creation and update timestamps, the message counts, and a parent session reference for forked or restored sessions. It also records the latest last-turn summary and session recap so listing surfaces can show them. A waiting turn summary survives a token refresh when Fuigo can verify that the login, endpoint and model are unchanged. `updates.jsonl` is the authoritative conversation log that drives `/resume` and session restore. Per-turn token and cost totals are available through `fuigo usage`.

### Session titles

The session title shown in the dashboard and `/resume` is generated automatically from the conversation. The prompt border shows a title only after a manual `/rename`, alongside the `Stashed` caption when a draft is stashed. By default Fuigo titles the session from your first prompt and may update it once if a short opening message is followed by a more detailed task. A manual `/rename` always wins: once you rename a session, automatic generation never overrides it. Use `/rename --auto` to hand the title back to automatic generation.

---

## Starting and Ending Sessions

### New Session

The TUI creates a new session each time you launch. To explicitly start fresh mid-session:

```
/new
```

This clears the current context and begins a new conversation. Alias: `/clear`.

### Exit

End the session and quit Fuigo:

```
/quit
```

Alias: `/exit`. To leave the current session but stay in Fuigo, use `/home` to return to the welcome screen.

### Delete the current session

```
/delete
```

Confirms (the prompt starts on Cancel, so `Enter` keeps the session; press `1` to delete), then permanently removes the session history. Returns to the welcome screen, or to the dashboard when you opened the session from the dashboard. From `/resume` or the welcome session list, press `d` then `y`. On the [Agent Dashboard](23-dashboard.md), `Ctrl+X` twice (or hover `[✗]`) permanently deletes.

---

## Resuming Sessions

### From the TUI

Use the `/resume` command to browse and resume previous sessions:

```
/resume
```

This opens a session picker that lists recent sessions for the current workspace. Select a session to resume it. The command takes no arguments.

The terminal replays saved history in order as the session opens. If Fuigo cannot read the full history, the session shows a notice.

Typing in the picker filters the list by title and also searches your conversation content as you type; content matches appear under an "Extended search results" heading. Press `Ctrl+/` to search immediately without the brief pause.

For the live top-level sessions in this pager (parent and forks) — switch, rename, peek, dispatch, or close — use the [Agent Dashboard](23-dashboard.md): `/dashboard` (aliases `/sessions`, `/agents-dashboard`) or `Ctrl+\`.

If opening a session fails while you have unsent input, the failed tab keeps the draft and the held messages with their attachments. A single held message can return to an empty composer. If `--chat` refuses a restored Build session, queued messages and any open queue edit stay in that tab. A picture still being read from the clipboard also keeps a failed tab open. Other held messages stay as separate rows in the prompt queue. You can inspect them there, or press `Esc` with an empty composer to take back the last message.

### From the Command Line

Resume a specific session by ID or title:

```bash
fuigo --resume <session-id-or-title>
```

A value that is not a session ID is matched against session titles for the current directory, ignoring letter case (a simple lowercase comparison) — handy after `/rename`. If several sessions share the title, a single manually renamed session wins over auto-generated duplicates; otherwise the command errors and lists the matching IDs. UUID-shaped values are always treated as session IDs, never titles. Scripts should prefer IDs.

Run `fuigo --resume` without a value to resume the most recent session for the current directory.

### From the Welcome Screen

When you launch `fuigo`, the welcome screen lists recent sessions for the current directory. Select one to resume it.

---

## Forking and Renaming Sessions

### Fork

Branch the current session into a peer agent that starts from a copy of the conversation:

```
/fork [--worktree|--no-worktree] [directive]
```

Pass an optional `directive` to set the new session's first prompt. Use `--worktree` or `--no-worktree` to choose whether the fork runs in a new git worktree; omit both to be asked each time. The `--at <turn>` flag is not supported in this version.

Files for attached images in the original session's `assets/` folder are copied into the fork when its history references them. Those copies are available after you delete the original session, including when you fork into a worktree.

A fork carries the session title, current plan, and Plan mode. A whole-session fork also carries the recap. When an ACP host forks at an earlier prompt, the child starts with no recap and gets the transcript and checkpoints through that prompt. It also gets the Markdown archive through that point. Older archive segments without a clear position are kept as text, with pictures copied only when the retained history names them.

### Rename

Rename the current session's title:

```
/rename <title>
/rename --auto
```

Alias: `/title`. `/rename --auto` clears a manual title and re-enables auto-titling.

---

## The /rewind Command

`/rewind` (alias `/undo`) rewinds to an earlier turn, dropping later turns. The confirm step offers conversation and files (the default), conversation only, or files only. Files are restored from Fuigo's checkpoints, which cover edits made by its file tools and, in a git folder, changes made by shell commands, MCP tools and subagents (see below). Changes you made outside Fuigo are not tracked. If you changed a file since Fuigo's last change to it, the file is listed and left alone unless you choose to overwrite it. The result lists the files that were restored and deleted, and those left as they are.

```
/rewind
/undo
```

When you run `/rewind` or `/undo` (or press **Esc Esc** within 800ms while idle with an empty prompt and conversation messages), Fuigo:

1. Shows a list of rewind points (one per user prompt, including image-only prompts)
2. Lets you select which point to rewind to
3. Truncates the conversation history to that point

When Fuigo rebuilds conversation history across a compaction, it keeps image-only prompts and preserves the order of text and images within each prompt. Inline GIFs that were converted for the model are converted again when rebuilding the conversation.

When **Confirm before rewind** is on (default in `/settings`), every pick asks for confirmation (Yes, conversation and files / conversation only / files only / Yes, and don't ask again / No). **Yes, and don't ask again** turns that setting off. With the setting off, picks run immediately. **Conversation only** truncates the history and leaves every file as it is.

When files changed since Fuigo's last change to them, the rewind stops before changing anything and lists them, one row per file. Each row starts as **keep**; move to a row and press **Space** (or **Enter**) to switch it to **overwrite**. Then choose:

- **Restore the rest, keep the marked files** (the default): restores everything else and leaves each file marked **keep** as it is (listed under **Not restored**).
- **Overwrite all N**: restores every listed file too.
- **Conversation only**: rewinds the conversation and leaves every file as it is.
- **Cancel**: changes nothing.

The result lists the files restored, the files deleted and the files not restored. When Fuigo saved a copy of what it replaced or deleted, the result ends with "Undo with `u` in /rewind. The conversation stays rewound."

An edit you make to a file while a command or subagent is running, to the same file it changes, counts as part of that turn: the rewind reverts it without asking, and undoing the rewind (`u`) brings it back.

### Undoing a rewind

Open `/rewind` and press **u** (shown in the picker title when there is something to undo). Fuigo first shows what the undo writes back and what it leaves; press **Enter** to run it or **Esc** to back out. Undo puts back the files the last rewind replaced or deleted; it does not bring back the conversation, which stays rewound. Each **u** undoes one rewind, newest first.

Undo never overwrites: a file that changed after the rewind is left as it is, and the copy Fuigo saved goes beside it under a new name (for example `notes.md.fuigo-undo-1`), never over an existing file. A file the rewind restored without a saved copy (listed in the result) cannot be brought back by undo. When undo cannot put a file back (a read-only folder, a full disk), it names the file and the reason, and the undo stays available, so you can press **u** again. Undo waits until a running turn has finished.

### Shell changes

Shell snapshots are off by default; turn them on as described at the end of this section. With them on, in a trusted git folder, Fuigo takes a snapshot of the files in the current folder just before each group of tool calls that runs a command (after you answer any permission prompt), and another when that group ends. A file you save while the model replies or while Fuigo waits for you is in no snapshot, so `/rewind` leaves it; a file you save while a command runs is restored with the command's changes, and undo (`u`) brings it back. `/rewind` with files puts back what commands changed, byte for byte (line endings, binary files, the executable bit and symbolic links included). Snapshots are kept inside the session folder; Fuigo never writes your `.git` folder, index, HEAD or refs.

- The picker shows `+N shell changes` on a turn whose commands changed files, and **Shell changes unknown** on a turn that ran a command Fuigo could not snapshot.
- A file that changed between two of a turn's commands, or between a command and a file tool's edit, is listed as a conflict before you confirm.
- When a turn you undo has unknown changes, the confirm step says so and why: those files stay as they are.
- A file whose earlier state Fuigo could not read (for example one below a folder that is now a symbolic link, or inside a nested repository) is listed as a conflict before you confirm and is never deleted or overwritten. `/rewind` never deletes a file that already existed when the turn started.
- `/rewind` never writes through a symbolic link a command made: a file a command replaced with a link (or that sits below one) stays as it is and is listed under **Not restored**. So does a file a command turned into a folder that holds files.
- A command that rewrites a file in place after a file tool edited it (the same file, for example `echo text > file`) does not stop the restore: in a turn Fuigo has no snapshot of, `/rewind` writes the file tool's earlier content back over the command's change, as before. A command that replaces the file with a new one (for example `sed -i`) in such a turn leaves it under **Not restored**, unless the new file holds exactly what the file tool wrote (for example after `git stash && git stash pop`). In a turn Fuigo has a snapshot of, a file a command replaced (for example `git checkout` or `sed -i`), with other bytes or the same ones, is restored, unless it is now a symbolic link or below one, or the snapshot could not read it at the start or end of that turn (then it is left and listed under **Not restored**).
- On Windows, and when your editor writes the files for Fuigo (an ACP client with file access), Fuigo cannot tell whether a file is still the one its tool left there: `/rewind` restores file-tool edits as earlier versions did, without that check, and lists them under **Identity not checked**. Edits recorded by an earlier version are listed there too, and so is a file whose disk now reports another device number (after a remount or a reboot) but is otherwise the same file.
- When a file a file tool edited or deleted is missing at rewind time, `/rewind` creates it again with its earlier content, unless the file or a folder on its path inside the current folder is now a symbolic link; then it is listed under **Not restored**.
- When a command renames a file, `/rewind` puts the old name back and leaves the file under its new name, listed under **Not restored**, because that file existed before the turn. (On Linux with musl, and on Android, Fuigo cannot read a file's creation time, so the copy under the new name is removed instead; its content is back under the old name.)
- When a turn ends while a background task is still running, its changes are unknown. When a turn's snapshot cannot be read, the rewind does not start and nothing changes.
- The result adds a **Not restored** list (with the reason for each file) and says when a command moved HEAD. Fuigo restores files only; it never moves HEAD or changes the index.

Shell snapshots never cover: ignored files (for example `node_modules/`, build output, `.env*`), secret-looking files, in any letter case (`.env*`, `.envrc`, `*.pem`, `*.key`, `*.p12`, `*.pfx`, `*.jks`, `*.keystore`, `*.kdbx`, `*.ppk`, `id_rsa*`, `id_dsa*`, `id_ecdsa*`, `id_ed25519*`, `.netrc`, `.npmrc`, `.pypirc`, `.pgpass`, `.git-credentials`, `credentials.json`, `auth.json`), files over 16 MiB, Git LFS or encrypted (`filter`) files, submodules and nested repositories, files outside the current folder, and side effects outside the files (network calls, databases, pushes). Edits made by Fuigo's file tools are restored as before, in ignored and secret-looking files too, while the file is still the one the tool left there. A folder that is not a git repository, a folder you have not trusted, and a session whose files are on another machine take no snapshots.

Changes another program made in the same folder during the turn (an editor, another session) are undone with the turn. When a command moves a file Fuigo did not save (for example an ignored one) onto a name it did save, `/rewind` puts back the saved name's earlier content, but the moved file does not come back under its old name. When, in one turn, a command creates a file, a file tool edits it and a command deletes it, `/rewind` writes back the file as the command first wrote it; the confirm step lists it as deleted externally. If a snapshot takes longer than 3 seconds twice, snapshots turn off for the session.

Shell snapshots are off by default, because a rewind also undoes what other programs changed in the folder while a command ran. To turn them on, set `features.rewind_shell_snapshots = true` in your config, or `FUIGO_REWIND_SHELL_SNAPSHOTS=1`. With them off, the picker marks a turn that ran a command **Shell changes unknown** (shell snapshots are off), and `/rewind` leaves what commands changed as it is.

---

## The /compact Command

`/compact` compresses the conversation history to save context window space. Use it in long sessions where early messages are no longer relevant.

```
/compact
/compact [context]
```

The optional `context` argument lets you provide additional instructions about what to preserve during compaction.

While a manual compaction is queued or running, a second `/compact` typed in the prompt box stays there with its instructions. You can submit it again after the first compaction finishes.

### Auto-Compact

Fuigo automatically compacts the conversation when the context window approaches its limit. You will see a notification when auto-compact triggers. The `context_window` setting on your model configuration controls when this threshold is reached.

---

## The /session-info Command

View details about the current session:

```
/session-info
```

This shows:

- Session title (when set)
- Shell version
- Auth method (OAuth vs API key; API-key sessions also suggest `fuigo login`)
- Session ID
- Working directory
- Model (with a model hash for coding models)
- API backend and sandbox profile (when set)
- Context window usage (used and total tokens, with the percentage used)

On the Session info tab, click a value to copy it, or drag to select a range (same highlight as the tool viewer). `c` copies the session ID and `y` copies the whole block. Copy uses the same clipboard route as the rest of Fuigo, including `fuigo wrap`.

---

## Headless Session Management

In headless mode, you manage sessions through command-line flags:

```bash
# New session each time (default)
fuigo -p "Hello"

# Resume an existing session by ID or title (errors if it does not exist)
fuigo -p "Continue where we left off" -r <session-id-or-title>

# Continue the most recent session in the current directory
fuigo -p "What were we doing?" -c
```

In headless mode, resume an existing session with `-r`/`--resume`, which errors if the session does not exist, or continue the most recent session in the current directory with `-c`/`--continue`. A non-ID value is matched against session titles for the current directory, ignoring letter case (a sole manually renamed match wins among duplicates; remaining duplicates error with their IDs; UUID-shaped values always take the ID path) — scripts should pass the session ID from JSON output (see below) to `-r`.

Use `-s`/`--session-id` only to **create** a new session with a **UUID** (errors if the value is not a UUID, or if that ID already has a session under the target session directory). It does **not** resume an existing session — that was the old hidden upsert behavior; use `-r`/`-c` instead. Combine `-s` with `-r`/`-c` only when also passing `--fork-session` (forks history into a new ID; optional `-s` names the child UUID). This matches Claude Code’s anti-overwrite model (client preflight under the write cwd; sequential use is reliable, concurrent same-ID is best-effort).

For a one-shot run that should leave no trace in the session store, pass `--no-session-persistence`: nothing is written under `~/.fuigo/sessions` (no session folder, prompt history line or search index entry), so the run cannot be resumed and does not show up in `/resume` or session search. Hooks still run. The flag cannot be combined with `-r`/`-c`, and it applies to headless runs only; an interactive session prints a warning and is saved as usual.

To read the session ID back, request JSON output:

```bash
fuigo -p "Hello" --output-format json | jq -r '.sessionId'
```

---

## Agent stdio Session Management

When building with ACP, sessions are managed via protocol methods:

```typescript
// Create new session
const { sessionId } = await connection.request("session/new", {
  cwd: "/path/to/project",
  mcpServers: [],
});

// Load existing session
await connection.request("session/load", {
  sessionId: "existing-session-id",
  cwd: "/path/to/project",
  mcpServers: [],
});
```

The agent persists all session updates automatically. Clients can reconnect and load previous sessions by ID.

---

## The fuigo sessions Subcommand

List or search sessions from the command line. `fuigo sessions` requires a subcommand:

```bash
# List recent sessions for the current directory
fuigo sessions list

# Limit the number of results (default 20)
fuigo sessions list --limit 50

# Search sessions by keyword (matches titles and prompts)
fuigo sessions search "rate limit"
```

`fuigo sessions list` shows sessions for the current working directory, grouped by worktree label. Each row lists the session ID, the creation and update dates, the source status, and the summary. `fuigo sessions search` combines a local SQLite index with remote results.

---

## The fuigo usage Subcommand

Print persisted token and cost usage for a session. Use this instead of reading session files:

```bash
# Session totals plus every recorded turn
fuigo usage <session-id>

# One turn
fuigo usage <session-id> 3
```

Output is JSON with `sessionId`, `updatedAt`, `session`, and `turns`. A specific turn uses the same envelope with one element in `turns`. Session totals cover the whole conversation, including history inherited by resume or fork. `costUsdTicks` is 10¹⁰ ticks per USD (divide by `1e10` for dollars). A missing turn number is an error. Interactive credit and billing stay on `/usage` in the TUI.

---

## Worktree Sessions

When working with subagents or session forks, Fuigo can create isolated git worktrees per session. Each worktree gets its own copy of the working directory, so file changes in one session do not affect another.

Worktree sessions are managed internally through the `fuigo/git/worktree/*` extension methods. Key operations:

- **Create**: Create a new worktree for an isolated session
- **Apply**: Merge worktree changes back into the main working directory
- **Remove**: Clean up a worktree when the session is done

Resume a session in a fresh worktree with `fuigo -w -r <session-id>`.

`fuigo worktree create [NAME] [--ref REF]` makes the same worktree as `fuigo -w` without starting a session and prints only its directory on stdout, so `cd "$(fuigo worktree create)"` works. Without `--ref` the worktree is HEAD plus your uncommitted changes; with it, a clean checkout of that branch, tag or commit.

### Checking Disk Usage

`fuigo du` (alias: `fuigo disk-usage`) reports what the fuigo home (`~/.fuigo`) uses on disk. It lists each top-level directory, largest first, then each worktree with its size, type, age, label, and path. Worktrees the registry does not track appear as `untracked`. Pass `--json` for the same report as machine-readable output.

```text
Disk usage for ~/.fuigo
    412.3 GB  worktrees
      1.2 GB  sessions
    412.0 MB  (top-level files)
    413.9 GB  total
  Worktree clones share storage with their source, so the total can exceed real disk use.

Worktrees
        SIZE  TYPE                AGE        LABEL  PATH
    380.0 GB  session             12d ago    my-fix ~/.fuigo/worktrees/fuigo/worktree-abc
     32.3 GB  untracked (session) 40d ago           ~/.fuigo/worktrees/fuigo/worktree-old

To reclaim space, run `fuigo worktree gc --max-age 7d --dry-run`, then the same command without `--dry-run`. Without `--max-age`, gc expires nothing, and it keeps a worktree whose work it cannot find elsewhere, naming each one.
Untracked rows are not in the registry, so gc never visits them. Remove one with `fuigo worktree rm --dry-run <path>`, then without `--dry-run`.
```

`AGE` is the value `fuigo worktree gc` measures: time since the worktree was last accessed, or since it was created when that is more recent. Session and agent activity update it; a shell or editor left open in the directory does not. An untracked worktree has no registry entry, so its age comes from the newest file underneath it. On Windows, removing an untracked worktree needs `--force`, because Fuigo cannot tell whether a program is using it.

Sizes are physical block counts on Unix and logical file sizes elsewhere, matching what `fuigo worktree show` reports. A worktree clone shares storage with its source and each copy counts in full, so the total can exceed both `du -sh` and the space actually in use. When the total exceeds the used space on the volume, the report says so. `--json` carries the same figures as `volume_capacity_bytes` and `volume_available_bytes`.

The report measures a single filesystem, the one holding the fuigo home. A directory on any other filesystem stays out of the total and is counted in `other_filesystem_dirs`, and its worktree rows show `-` for size (`null` in `--json`). A top-level symlink to a directory, such as a relocated `worktrees`, is counted in `unfollowed_dir_symlinks`; its target stays out of the total, though the rows below it are still sized. Directories and entries the report could not read are counted in `unreadable_dirs` and `unstatable_entries`. Run `RUST_LOG=debug fuigo du` to name each one.

Every worktree row in `--json` also carries `created_at`, `last_accessed_at`, and `last_modified_at` in unix seconds, plus `repo_name` and `git_ref`. Registry fields are `null` for untracked rows. `git_ref` is the branch recorded when the worktree was registered, not the branch checked out now.

When the registry is unavailable, every row appears as `untracked` and the report names the reason. The `--json` `registry` field carries the same value: `read`, `absent`, `busy`, `unopenable`, or `corrupt`. A `busy` registry is held by another process, so retry. An `unopenable` one has a permission or I/O problem, so check the file. A `corrupt` one is the only case that calls for deletion: remove the file the report names, then run `fuigo worktree db rebuild`.

To reclaim space, run `fuigo worktree gc --max-age 7d`, which removes tracked worktrees older than the age you give. Without `--max-age`, gc expires nothing, and it visits only worktrees the registry tracks. Remove an untracked worktree with `fuigo worktree rm <path>`. Both commands take `--dry-run` and report what they would do: gc counts the worktrees it would remove, and `rm` names the path.

On Windows, `fuigo worktree rm` checks for locked files in both the checkout and its Git registration before deleting either, even with `--force`. If a file blocks removal, the command reports the path and exits with an error after trying the other worktrees, so close the file and retry that worktree.

Each run judges as many worktrees as it can in about a minute, because the same pass runs on a timer beside your session and reading a whole working tree is not free. Anything it did not reach is counted as `Not judged this pass` and waits for the next run, so on a machine with a lot to reclaim, run gc again until that number is zero.

Before removing an expired worktree, gc checks whether the removal would destroy work: uncommitted, untracked or ignored files, a commit no surviving ref holds, or state kept only in that worktree's git directory. A worktree it cannot check is kept as well. The report counts kept worktrees and names the reason, separately from the ones a live process held back. `--force` does not skip the check, and `fuigo worktree rm` does not apply it: it removes the path you name.

Ignored files count as work, with one exception: a directory the repository's own ignore rules exclude and that either carries a tool's cache tag or is named like one of its output directories (`target`, `node_modules`, `.venv`, and the rest). A name alone is never enough, so a hand-written `build/` nobody excluded still keeps the worktree.

A commit that only a worktree's own reflog names, which is what a `reset --hard` or an amend leaves behind, gets a lasting name under `refs/fuigo/reclaimed/<worktree>/<commit>` in the repository the worktree came from. Git counts a reflog as reachability when it prunes, so without that name removing the worktree is what would make the commit unreachable. Recover one with `git log refs/fuigo/reclaimed/` and `git branch <name> <commit>`.

Those names do not accumulate. Each gc pass drops the ones that no longer hold anything: the commit is reachable from a real ref now, or it is more than 30 days old. The report counts them as `names_collected`.

---

## Session Storage Details

### Persistence Format

Fuigo stores the conversation as newline-delimited JSON (JSONL). Each line in `updates.jsonl` is a self-contained ACP session update event. This format supports:

- Incremental writes (append-only during a session)
- Efficient streaming reads (for session restore)
- Easy debugging (each line is valid JSON)

The smaller state files -- `summary.json`, `plan.json`, and `signals.json` -- are plain JSON rather than JSONL. JSONL is the source of truth for session content; `fuigo sessions search` additionally maintains a local SQLite FTS5 index over session titles and prompts for fast keyword search.

### Session Metadata

`summary.json` records, among other fields:

- `info` -- the session ID and working directory
- `session_summary` and `generated_title` -- the session summary and its model-generated title
- `title_is_manual` -- true when the title was set by a manual `/rename` (so automatic generation leaves it alone)
- `created_at` and `updated_at` -- creation and last-update timestamps
- `num_messages` and `num_chat_messages` -- update and chat-message counts
- `current_model_id` -- the model in use
- `parent_session_id` -- the source session for a fork or restore
- `agent_name` -- the agent definition active when the session was last saved
- `last_turn_summary` -- the latest saved one-line summary. By default the terminal requests it for an open session when a dashboard row has room for it or you expand the session card. Switching accounts, providers or models cancels a pending summary, even while the session is parked.
- `last_recap` -- a bounded preview of the latest session recap

### Disk Usage

Session history (`updates.jsonl`, `chat_history.jsonl`) dominates disk usage in long sessions. Use `/compact` to reduce history size.

---

## Tips

- Use `/new` to start fresh when your current context is no longer relevant.
- Use `/compact` proactively in long sessions to keep the context window effective.
- Use `/rewind` to undo mistakes; it rewinds to an earlier turn and, by default, restores the files Fuigo edited after it (you are asked first about files you changed yourself).
- In headless mode, capture the `sessionId` from JSON output and pass it to `-r` to build multi-step automations that maintain context.
- Check `/session-info` to see how much of your context window has been used.
- `fuigo doctor --report --zip` saves the report and a redacted trace of one session: the most recently updated session in the current folder. To bundle a different session, run it from that session's folder. The ZIP goes under `~/.fuigo/diagnostics/`, is readable only by you, and nothing is uploaded.

## Choosing a recent session or starting a fork

Use `fuigo --resume=-1` to select the same local session as `fuigo --continue`. Use `fuigo -r -2` for the second most recent session in this folder, and so on. The count starts at 1 and skips hidden sessions and unused, untitled sessions. Interactive runs skip headless sessions. With `-p`, both kinds count. If the number is out of range, Fuigo reports how many sessions are available.

If `--continue` skips unreadable session summaries, Fuigo warns once and opens the most recent usable session. If none is usable, the error tells you that some summaries were unreadable.

Run `fuigo --resume=-2 --fork-session` to work on a copy of the second most recent session. On its own, `fuigo --fork-session` starts a fresh session with no copied history. Add `--session-id <uuid>` to choose the new session’s ID.
