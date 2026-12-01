# Fuigo 1.0.50 release notes

## Security

- **`@file` mentions and pasted images now honour Read deny and ask rules.** Before this release, `@.env` inlined the
  file even with a `Read(.env)` deny rule, because a file you mentioned was read without a permission check. Mentions
  and pasted images now get the same check as the `read_file` tool. A file that a rule denies, or would ask about, is
  not attached, and a short notice says why. Your prompt is still sent.
  - This holds wherever images enter a turn: at turn start, sent mid-turn (Send Now or a queued message), and in a side
    question.
  - A restored image placeholder is checked against the path you pasted, that path's current target, and the file it
    pointed to when it was loaded. Retargeting a symlink therefore cannot attach a denied image.
- **`Bash(rm …)` deny and ask rules match `..` and symlinked working folders.** `rm ./x/../secret` used to slip past a
  `Bash(rm secret*)` deny, because the rule matched only the command text. Each `rm` operand is now also checked with
  `..` collapsed, from both the folder as written and its resolved real path, and alone as well as with the other
  operands. These checks can only add a deny or a question; they never make an allow rule broader.
  - A symlink named as the last part of the path is not followed, because `rm` removes the link itself. A trailing `/`
    does follow it.
  - Everyday deletes inside your project, such as `rm -rf build`, ask or are refused only where they were before.
  - Path rules such as `Edit(secret)` already matched `rm` operands fully normalised, and they still do.
  - Operands are also read the way the shell would: `~`, `~user`, `~+`, `~-`, `$HOME` and `$PWD` are expanded where bash
    expands them, quotes are removed, flags (`-f`, `-R`, `--`, clusters, long options) are told apart from files, and
    `/bin/rm` counts as `rm`. A rule written as an absolute path, such as `Bash(rm /home/me/proj/secret*)`, also matches
    `rm secret.txt` run inside that folder.
  - On case-insensitive disks (the macOS and Windows default) `rm SECRET` matches a `secret` rule, the same way
    `read_file` already resolves names.
  - There is no operand limit. These extra spellings get a fixed time and work budget per permission decision (250 ms
    and 32 MiB); a pathological command that exhausts it skips only the extra spellings, and your rules still match the
    command as written, as in 1.0.49. Home and user lookups, and the folder reads used for case matching, have their
    own short timeouts, so a hung network mount cannot stall the permission check.
  - A rule that covers a whole folder, such as `Bash(rm -rf ~/*)`, still only matches the command as written when you
    are working inside that folder, so everyday deletes there are not refused.
- **`@file` mentions follow your session approvals.** If you have approved reads for the session or turned on
  always-approve, an `@file` mention that a rule would ask about is attached, exactly where `read_file` would read it
  without asking. A configured PreToolUse hook still gets its say.
- **`@file` reads the file that was checked.** The file is opened before the permission check and the open handle is
  compared with the checked file afterwards, so swapping the path for a link in between attaches nothing. On Windows a
  cloud placeholder (such as an online-only OneDrive file) is read through its normal open, and a DFS link is no longer
  followed by an `@file` mention.
- **A deeply nested brace word no longer crashes Fuigo.** A command such as `echo {{{…}}}` nested thousands deep
  overflowed the stack while the permission check expanded it. Expansion depth is now capped, and anything past the cap
  asks instead of running.
- **jsonwebtoken 12** (with ed25519-dalek 3 and curve25519-dalek 5.1) replaces jsonwebtoken 10, which closes
  RUSTSEC-2026-0620. The advisory exception is removed from `deny.toml`.

## Fixes

- **Network:**
  - A provider that stops answering before it sends response headers no longer hangs the turn. The wait is bounded and
    reported once.
  - A Chat Completions stream that ends without its end marker is treated as truncated, not as a finished reply.
  - Gzip, brotli, zstd and deflate responses are decoded. Hash-checked downloads are never decoded, so their checksum
    still matches the bytes on disk.
- **A model that keeps replying with thinking only** gets one nudge on every resend, numbered so no resend repeats an
  earlier request. A backend with a fixed seed therefore no longer returns the same empty reply every time.
- **Resume:** one bad byte in a saved session no longer loses the transcript. The lines around it are replayed.
- **Subagents:** a subagent that reaches its turn limit returns a completed result and wakes its parent. With a
  structured-output schema, it returns a clear structured-output error.
- **Plan review:** once you start writing a note, `a` is typed as text, not taken as approve.
- **Telemetry:** any non-empty `DISABLE_TELEMETRY` or `DISABLE_ERROR_REPORTING` turns it off.
- **Scheduler:** an interval with a multibyte unit returns an `InvalidInterval` error instead of crashing.

## Release builds

- **Windows release builds are reproducible byte for byte**, as 1.0.49 described. Two clean builds of the same source
  now give identical x64 and arm64 executables. The remaining difference came from Windows short (8.3) path names
  embedded by a dependency's build. Release builds now keep the cargo home and temp folders on the build drive, with
  short names turned off, and a check fails the build if any short name appears in the binary.
- Test fixtures and fuzz inputs no longer contain vendor-token-shaped strings.

## Verification

- **Release gate** on the final source: lint (fmt, clippy `-D warnings`, lint ratchet, cargo-deny), the full
  workspace test suite with no network, and the PTY suite. The counts are on the GitHub release page.
- **CI checks** were replayed on the final source and all passed, as did the tests that drive the built binaries.
  Windows clippy is clean for the whole workspace.
- **Review:** the `rm` and `@file` changes went through ten rounds of independent review until every reviewer approved.
- **Canary:** the release binary ran the standard behaviour canary (plain reply, tool calls, restart, file read) against
  1.0.49 on the same rig; the results are on the GitHub release page.
- **`rm` rules compared against 1.0.49:** 4,200 cases (rule sets × commands × folders) were run on 1.0.49 and on
  1.0.50 with the same rules and folders. None is more permissive on 1.0.50; 471 are stricter, all from the new
  matching described above. The macOS case-insensitive cases were run on a Mac.
- **Windows reproducibility:** two clean builds from different commits with the same source, on both x64 and arm64,
  gave identical executables.
- Each fix has a test that fails without it and passes with it.
