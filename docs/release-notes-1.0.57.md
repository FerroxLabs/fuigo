# Fuigo 1.0.57 release notes

Fuigo by Murage 1.0.57 can work in your desktop apps and in a clean browser when you turn it on, keeps sub-agents on the
model you chose, and brings many fixes to long conversations, reconnecting, memory and Windows.

## Changes to know about

- **Computer and browser control, off by default.** Turn it on with `/computer on`, then start a new session with `/new`.
  The desktop tools work in your open windows, in front, with the real pointer, so leave the mouse and keyboard alone
  while they run. The browser tools use a separate, clean profile. Fuigo asks before it downloads a driver and once per
  task before it starts. It asks again before a step that the AI declares as a send, payment, publication, share or
  deletion. A step that the AI does not declare, for example unsubscribing from a mailing list, goes through without
  that question. Please read
  [what to check first](../crates/codegen/fuigo-pager/docs/user-guide/31-computer-control.md) before you approve.
- **Passwords:** sign in yourself before you start, and keep password managers and sensitive windows out of view. Do not
  rely on Fuigo to detect a password field.
- **Windows may warn about the desktop driver.** The driver file for Windows is not signed. Fuigo checks it against the
  checksum that ships with Fuigo.
- **A sub-agent stops with an error when the model chosen for it is not available,** instead of quietly using another one.
- **A context size you set for a model applies everywhere.** It is capped at the model's known limit, with a warning.
- **`--tools` and `--disallowed-tools` also cover the computer and browser tools.**

## Long conversations and models

- **Summaries of very long conversations are more dependable.** A message that is too large on its own is named, with a way
  to get past it.
- **Limits say more:** when a provider states when a limit ends, Fuigo shows it.

## Sessions and memory

- **After a reconnect,** a waiting question is kept, and the approval mode shown is the one in use. In doubt it is Ask.
- **Dream** shows a one-time notice, and you accept or reject its suggested fixes one by one.
- **Memory** consolidation and reports stay inside the memory folder and replace only their own files.

## Windows and Linux

- **Windows:** safer removal of worktrees, UTF-8 and exit codes in PowerShell, faster command output, and a warning about
  hidden file extensions.
- **Linux sandbox:** a faster start with many denied files, and a clear warning when there are too many.
- **Linked settings files stay linked** when Fuigo saves them.

## Known limits

- Stop on macOS has not been verified yet.
- Desktop control on Linux needs a graphical session; Wayland may restrict it. On some virtual machines, Ubuntu's own
  screen server can crash while a program controls the pointer.
- Windows on ARM has no clean browser driver.
- Sorting many files by hand in File Explorer is slow and may not finish. Ask Fuigo to do that with a command instead.
- Let only one program control your screen at a time. Murage 1.0.28 and earlier versions don't
  check whether Fuigo is using it, and Fuigo can't tell when they are.
- On Windows, Fuigo can't see many right-click menus, for example in Notepad and LibreOffice. If one is open, the next step can
  land in the wrong place. Editing a spreadsheet by hand can be slow or may not finish; a command is quicker.

## Fixes

- Updated libraries and many smaller reliability fixes.
