# Changelog

## 0.1.1

- **Reject** now keeps your own changes to a file. When you changed it where the agent did, nothing is rejected and
  Fuigo asks before **Reject anyway** puts the whole file back (or deletes it, if the agent created it).
- New command **Fix with Fuigo** (also in the editor right-click menu): sends the problems at your cursor or selection,
  with the selected code, to Fuigo to fix.
- New command **Resolve merge conflicts**: asks Fuigo to resolve every file git lists as conflicted.
- New command **Review session changes**: opens the Edits view to review what Fuigo changed.
- Security: when you are asked to review an edit, Fuigo now holds every write the edit makes, including one to a
  different file than the diff showed (for example through `~`, a symlinked folder or a change of case). The diff title
  shows where the file really is, after following symlinked folders and `..`, and that is the file that gets saved.
- Security: Fuigo no longer writes through a symbolic link; it tells the agent to write to the link's target instead.
  A reviewed edit is saved only into the exact file the diff showed: if that file was replaced, swapped for a link or
  a pipe, created by something else, or typed into while the diff was open, the edit is not applied and Fuigo is told
  the file changed.
- On Windows, closing Fuigo now still ends the agent when `taskkill` fails.
- Fuigo never saves a file you have open. Accepting an edit to a file with unsaved changes puts the edit in the editor
  and leaves saving to you (Fuigo is told it is not saved yet); a file with no unsaved changes is written directly and
  the editor reloads it. Rejecting a tracked change in a file with unsaved changes asks you to save it first.
- A write that fails partway (for example on a full disk) now leaves the file as it was, instead of empty or cut short.
- Accepting a diff no longer overwrites changes you made to the file while the diff was open. Fuigo is told the file
  changed and reads it again.
- **Accept All** and **Reject All** now also settle edits that are waiting in a diff.
- Starting a new session clears the previous session's pending edits from the Edits view, and a turn still running
  in the old session no longer posts into the new chat.
- After you press Stop, an edit still waiting in a diff is dropped, so it no longer blocks the next message, and Fuigo
  is told the edit was not applied.
- Fuigo no longer tries to read or write pipes, devices or files over 64 MB through the editor.
- Choosing "Keep planning" on a plan approval now always sends you back to planning, even when you give no feedback.

## 0.1.0

First release.

- Security: IDE tools are auto-allowed (once) only for this window's own server, `fuigo.path` is a user-only
  setting, and the extension is off in untrusted workspaces.

- Chat panel driving `fuigo agent stdio` over ACP, with Markdown replies, tool calls, plan and mode picker.
- Session resume with `session/load` when the agent supports it.
- Native diff review for agent edits (Accept / Reject), with an Edits view.
- Native permission and plan-approval prompts.
- Read-only IDE tools for the agent (selection, open editors, diagnostics, workspace folders) and
  **Add Selection to Fuigo**.
- **Open in Terminal** fallback and a binary-not-found notice with the install command.
