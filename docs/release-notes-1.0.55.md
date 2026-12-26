# Fuigo 1.0.55 release notes

Fuigo by Murage 1.0.55 makes Reject safer for your own edits, adds previews of local pictures, lets ChatGPT models read
pictures and PDFs properly, and brings many smaller fixes to updating, Windows, goals and warnings. Two defaults change;
they are listed first.

## Changes to know about

- **Only terminal sessions are listed on `/dashboard` by default.** Sessions that an app drives, and headless runs, are
  listed only when you set `features.dashboard_registry = true`.
- **The pinned GPT-5 route through Flux Router now uses a 272,000 token context window,** the most that
  model accepts. It was wrongly set to 922,000. Long sessions on it compact earlier.
- **Settings pinned by an administrator** now also win over environment variables, and lifting a pin takes effect without
  a restart.
- **Reject takes back only what the AI changed.** A reject no longer reverts edits you made in the same file, before,
  between or after the AI's writes. When Fuigo cannot tell which lines are yours, it leaves the file alone and says why.
  A reject that cannot be done names the files instead of reporting success, and the VS Code extension lists every file
  that was refused.
- **A goal's budget counts what was really spent.** `/goal status`, the goal panel and the headless exit now show the
  total the budget is checked against, child agents counted once. The limit itself has not moved.
- **Claude models get only the thinking settings they accept,** and `/effort` is no longer offered on Claude models that
  cannot think.

## Pictures and files

- **ChatGPT models read pictures and PDFs properly.** Reading an image file gives the model the picture and reading a
  PDF gives it the text, as with the other models.
- **Previews of local pictures.** In Kitty, Ghostty and WezTerm, a picture file that an answer links, or that a read
  opens, shows as a preview under the answer or the read row (png, jpg, gif and webp inside your workspace or a
  temporary folder). Ghostty over SSH is recognised too. Other terminals and tmux keep the link.
- **Reading PDFs is more dependable.**

## Models and providers

- **Flux limits and refusals are handled by the code Flux sends.** Refusals that waiting cannot fix are not repeated,
  and refusals that clear by themselves can wait the time Flux states.
- **A model list loads with your key** also when a deployment key is set.
- **Tool servers can be added to a session that started with none,** and **open sessions follow a replaced API key.**
- **Tool servers are ready sooner.** In interactive sessions, each server's tools can be used as soon as it answers,
  without waiting for the slowest one.

## Files, undo and folders

- **Undo of shell changes** (`features.rewind_shell_snapshots`, still off by default) is cheaper on large folders, a
  failed undo keeps its record and names each file with the reason, and a retry writes nothing twice.
- **Moves and renames are safer.** A rename that only changes the case of a name now works on Windows, and a failed
  one says where the file is now.
- **Merging a parallel worktree keeps your uncommitted files:** a file you changed is reported as a conflict and left
  alone.
- **Folder trust follows you across sessions.** When you stop trusting a folder, your other open sessions stop its hooks
  too. Apps that embed Fuigo are told per turn whether the folder was trusted.
- **Faster on large projects:** the code index no longer reparses every file on each start, and searching a long
  conversation, searching past sessions and working with many denied files do less work.

## Updating and install

- **Safer updates and installs** with `fuigo update` and the npm launcher. The npm launcher also works from a read-only
  project folder.
- **Other package managers.** pnpm, yarn, bun and Volta installs are told about new releases and shown their own update
  command; `cli.auto_update = false` is honoured, and a failed update check never holds up a headless run.
- **The README lists only the install routes that work today.**

## Warnings and commands

- **Failed and refused steps say why.** When an edit, folder listing, search, web fetch or web search fails or is
  refused, the terminal shows the reason in the step's header.
- **Every start-up warning is shown,** including hooks that failed to load, `--allow` or `--deny` rules that do not
  parse, permission rules that can never match, and settings that could not be read.
- **New command names.** `/side` is another name for `/btw`. `fuigo inspect` lists the hooks a session skips for want of
  folder trust.
- **Workflows are more reliable:** restoring saved runs keeps the newest ones, and saving on Windows keeps existing
  files.

## VS Code extension

- **Extension 0.1.1.** Reject keeps your own changes, and there are new commands **Fix with Fuigo**, **Resolve merge
  conflicts** and **Review session changes**. A file with unsaved changes is never saved for you.

## Fixes

- Many smaller reliability fixes in sessions, Windows paths and the terminal display.
