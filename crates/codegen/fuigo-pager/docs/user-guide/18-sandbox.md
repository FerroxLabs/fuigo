# Sandbox Mode

Sandbox mode restricts what the agent process and its spawned commands can access on your filesystem and network using OS-level kernel primitives (Landlock on Linux, Seatbelt on macOS). The kernel enforces these limits for the process lifetime.

Sandbox mode is off by default.

---

## Quick Start

```bash
# Run with workspace sandbox (read everywhere, write to CWD + temp dirs + ~/.fuigo/)
fuigo --sandbox workspace

# Read-only mode (read everywhere, write only to ~/.fuigo/ + temp dirs)
fuigo --sandbox read-only

# Restrict reads and child network, keeping launch-folder writes
fuigo --sandbox strict

# Strict reads, no launch-folder writes; state and temp remain writable
fuigo --sandbox minimal
```

---

## Built-in Profiles

| Profile               | FS Read                        | FS Write                                       | Child Network | Use Case                          |
| --------------------- | ------------------------------ | ---------------------------------------------- | ------------- | --------------------------------- |
| `off` (default)       | Unrestricted                   | Unrestricted                                   | Unrestricted  | No sandbox                        |
| `workspace`           | Everywhere                     | CWD + `~/.fuigo/` + `/tmp` + `/var/tmp`         | Allowed       | Normal development                |
| `devbox`              | Everywhere                     | All top-level dirs except `/data`              | Allowed       | Disposable dev VMs                |
| `read-only`           | Everywhere                     | `~/.fuigo/` + `/tmp` + `/var/tmp`               | Blocked¹      | Exploration, code review          |
| `strict`              | CWD + system paths + `~/.fuigo` | CWD + `~/.fuigo/sessions` + `/tmp` + `/var/tmp` | Blocked¹      | Untrusted code                    |
| `minimal`             | Same as `strict`               | `~/.fuigo/sessions` + temp, excluding CWD       | Blocked¹      | Review without launch-folder writes |

¹ Child-network blocking is enforced on **Linux only** (via seccomp). On macOS it is a no-op — these profiles do not restrict child-process network there.

To block specific files (e.g. `.env` or credential paths) on top of a profile, define a [custom profile](#custom-profiles) with a `deny` list — it is kernel-enforced (read + write/rename) and supports glob patterns like `**/*.pem`.

### Profile Details

**workspace** -- The recommended profile for everyday development. The agent can read any file on the system (for understanding dependencies, system libraries, etc.) but can only write to the current working directory, `~/.fuigo/`, and temp directories (`/tmp`, `/var/tmp`, plus the macOS temp dirs). Network access is allowed for tools like `web_search` and MCP servers.

**devbox** -- A reserved built-in profile for disposable development VMs. The agent can read everywhere and write to every top-level directory except `/data` and the virtual filesystems (`/proc`, `/sys`, `/dev`), including the home directory. Network access is allowed. `--sandbox devbox` runs the built-in profile, which shadows any `[profiles.devbox]` you define in `sandbox.toml`.

**read-only** -- Use when you want the agent to analyze code without modifying your project files. The agent can read everything but can only write to `~/.fuigo/` (needed for session persistence) and temp directories. Child-process network access is blocked on Linux (no-op on macOS).

**strict** -- Restricts reads for working with untrusted code. The agent can read the current working directory, essential system paths, and `~/.fuigo`. Writes are limited to CWD, `~/.fuigo/sessions`, and temp directories — not the whole `~/.fuigo` tree. Child-process network access is blocked on Linux (no-op on macOS).

**minimal** -- Uses the same read set and network policy as `strict`, but explicitly makes the launch folder read-only. Writes are limited to `~/.fuigo/sessions` (when session persistence is enabled), temp directories, and the existing runtime devices used for terminals and entropy. The strict read set includes existing system libraries and configuration paths (`/usr`, `/lib`, `/lib64`, `/bin`, `/sbin`, `/etc`, `/dev`, `/proc`, `/sys`, `/tmp`, `/run`, `/var`), plus `/System`, `/Library`, `/private`, and `~/Library` where present on macOS. Fuigo can still contact its API; child-network blocking remains Linux-only.

The launch-folder boundary takes precedence over writable ancestors such as `/tmp` and over custom `read_write` entries. Keep Fuigo state and writable scratch directories outside the launch folder: if they are inside it, they are read-only too. Fuigo warns at startup when its sessions directory resolves inside that boundary and continues starting. Temp permissions otherwise match `strict`: `/tmp`, `/var/tmp`, an existing `$TMPDIR`, and existing macOS `/private/tmp`, `/private/var/tmp`, `/private/var/folders` directories. Existing profiles retain their behavior; in particular, legacy `read-only` omits a workspace grant but does not subtract the workspace from overlapping temp grants.

Linux uses a final read-only bubblewrap mount plus Landlock, and verifies the mount before reporting successful sandbox application. macOS uses specific Seatbelt write-deny actions. Seatbelt generation is covered by tests on Linux; this addition still needs a live macOS enforcement run. Windows continues with its existing warning that sandboxing is unavailable (the sandbox is optional and off by default; for one, run Fuigo inside WSL2).

### Pairing with the outside-write block

The permission setting `blockWritesOutsideWorkingDirectories` (see [Blocking writes outside the working directories](22-permissions-and-safety.md#blocking-writes-outside-the-working-directories)) refuses the outside writes Fuigo can see in a shell command or an edit tool. A program such a command runs (`python -c`, a build script) writes wherever the operating system lets it. Any profile other than `off` stops those writes outside its write roots, so use the two together for a hard boundary. On Windows there is no sandbox and no outside-change guard.

### Direct global hook write protection

Under `workspace`, `read-only`, `strict`, and `minimal` (and custom profiles that extend those bases), the kernel **write-denies** the Fuigo-owned direct disk paths used as user-global hook sources (they stay readable when granted). Built-in `strict` can read `~/.fuigo` (hooks stay readable); writes are CWD + `~/.fuigo/sessions` + temp, not the whole tree. Write-deny still applies where the profile grants write:

- `~/.fuigo/hooks/` (hook directory)
- `~/.fuigo/hooks-paths` (registry file; not loaded as hook JSON — only its absolute targets are)
- Absolute targets listed in `hooks-paths` (relative lines are ignored; missing targets refuse sandbox start)
- `~/.fuigo/lsp.json` and `~/.fuigo/mcp.json` (server configs: they name programs that are started later)

On first launch under these profiles, Fuigo creates a real empty `hooks/` directory and empty `hooks-paths` file when they are missing (never symlinks or wrong types). Claude/Cursor global settings are **not** covered by this write-deny; discovery of those vendors remains separately gated by compatibility settings.

A missing `lsp.json` or `mcp.json` is created too, holding an empty object (`{}`), which means the same as no file. An existing one is never changed, and without a sandbox profile neither file is created. If one of them is a symlink or has a second hard link, the sandbox cannot protect it: Fuigo says so at startup and continues. To edit either file, use an editor outside the sandbox, then restart Fuigo.

### When a protected file changes while Fuigo runs (Linux)

Most programs save a file by replacing it. When something outside the sandbox does that to a protected file (an editor, `git config`, a second Fuigo saving its settings), the running sandbox can no longer hold on to it. What happens then depends on the file:

| File | Commands and MCP servers | File tools |
|---|---|---|
| Settings files in `~/.fuigo`, hook files and folders below it | still cannot write it | still cannot write it |
| `.git/config`, git hook scripts | can write it; Fuigo tells you once per file | still cannot write it |
| A file on your profile's `deny` list (also when it is deleted or moved) | new commands are refused, and Fuigo names the file | still cannot read or write it under its old name |

Hooks have the same write limits as commands, but they keep running when a file on the `deny` list is no longer hidden, so a hook that blocks edits still blocks them. Such a hook can read that file, also when its script is inside the workspace, where commands and file tools can change it. Keep a script that must not change in `~/.fuigo/hooks/`.

Fuigo's own git calls (diffs, status, goal evidence, commits, stashes, checkouts, worktrees) have the file limits of a command too. Beside that they may write the worktree, object, reference and log folders of the repository they work in, `~/.fuigo/worktrees`, `~/.fuigo/worktree_pool` and the folder of a worktree they create elsewhere, so that Fuigo can also create worktrees under `read-only`; under `minimal`, worktrees are not supported. A new worktree is refused where a link inside a folder that commands can write leads out of all such folders: name the real folder instead. A repository at your home folder, or whose `.git` is a link, gets none of its folders this way, so `read-only` allows no new worktree there. Git for plugins may also write the plugin folders. When Fuigo deletes a git reference of its own, git may also write the `.git` folder itself, with the repository's hook scripts off. All these git calls are unavailable while commands are refused. Programs that git starts for Fuigo's own fetch, push, commit and worktree work can use the network, even when the profile blocks it for commands.

The `deny` list goes by name: a denied file that is renamed outside the sandbox can be read by the file tools under its new name. On Linux kernels before 6.2 the system cannot stop a command from emptying a replaced settings file, although it still cannot write anything into it.

Restart Fuigo when it tells you to; that protects the file again. A command that was already running when the file was replaced is not stopped.

To make this possible, a sandboxed command cannot create, rename or delete files directly in `~/.fuigo`. It can still write to the unprotected files that were there when Fuigo started, and work freely in unprotected folders such as `~/.fuigo/sessions/`. A file first created directly in `~/.fuigo` while Fuigo runs stays closed to commands until you restart Fuigo. The same goes for every folder in `~/.fuigo` that contains a hook file or folder listed in `hooks-paths`; the other folders in it stay open. A hook or MCP server that keeps its own file in `~/.fuigo` should put it in a folder there. If `~/.fuigo` is itself a git repository, commit to it outside the sandbox. Profiles that never let commands write `~/.fuigo` are not affected.

If a folder the profile lets commands write contains `~/.fuigo` (for example when your home is under a temporary folder such as `/var/tmp`), Fuigo cannot keep commands from writing a settings file once it was replaced. It only tells you, once per file. The same holds if the system cannot set up the extra rule for commands; Fuigo then warns you and runs them.

A Fuigo started inside a sandboxed session warns about replaced files and continues. It refuses to start when a file on the `deny` list is readable, or when the protected folders are not read-only.

### Git hooks that are symlinks

A git hook that is a symlink runs the file it points to, so that file is write-denied as well, even when it is an ordinary tracked file such as `scripts/pre-commit.sh`. This applies to the whole-process profiles above and to the [per-command sandbox](#per-command-sandbox-workspace-sessions). A git command inside the sandbox that has to change that file (`git checkout`, `git pull`, `git reset`, `git stash`) cannot, and git names it:

```
error: unable to unlink old 'scripts/pre-commit.sh': Operation not permitted
```

On Linux the reason reads `Device or resource busy` or `Read-only file system`. `git checkout` may still switch the branch and finish without an error status, leaving that one file at its old content; `git status` then lists it as modified. To finish the change, run the same git command, or `git restore scripts/pre-commit.sh`, in a terminal outside Fuigo.

If a hook points to a file that does not exist yet, that file cannot be created inside the sandbox, and neither can the missing folders that lead to it. For example, with a hook that links into `node_modules/`, run `npm install` once outside the sandbox.

A symlinked `$FUIGO_HOME` or a `hooks-paths` entry with a symlink component is refused at sandbox start (prevents retargeting). Existing parent directories of protected paths are pinned so they cannot be renamed out from under the deny (siblings remain writable). On Linux, nested user namespaces are disabled inside bubblewrap so mount binds cannot be rearranged. Project hooks remain gated by folder trust. The `devbox` profile does not apply this protection (disposable VMs). Profiles that require it refuse to start if the kernel policy cannot be applied (including Linux without verified read-only mounts).

---

## Custom Profiles

Create custom sandbox profiles in `~/.fuigo/sandbox.toml` (global) or `.fuigo/sandbox.toml` (per-project):

```toml
[profiles.project]
# Start from a built-in profile, then add overrides
extends = "workspace"
restrict_network = true
workspace_write = false

# Paths the agent can read but NOT write/delete
read_only = ["/data"]

# Additional writable paths
read_write = ["/tmp/scratch"]

# Paths or globs to kernel-deny (read + write/rename, enforced; see notes below)
deny = ["/data/shared-secrets", "**/.env", "**/*.pem"]
```

Use the custom profile:

```bash
fuigo --sandbox project
```

A user-global `[profiles.minimal]` in `$FUIGO_HOME/sandbox.toml` takes precedence over the new built-in `minimal`, preserving existing custom profiles, including their grants and deny lists. Fuigo reports this shadowing once as a stderr WARNING naming the built-in; the built-in is selected when no user-global custom `minimal` is defined. Project definitions using any built-in name (`minimal`, `workspace`, `devbox`, `read-only`/`readonly`, `strict`, `off`/`none`) are ignored with a stderr WARNING naming the file and asking you to rename the profile. Other project custom names retain their existing behavior. Other built-in names keep their existing precedence: for example, `--sandbox devbox` always runs the built-in. `extends` accepts only built-in bases: when a user-global custom `minimal` is defined, `extends = "minimal"` retains the existing error that custom profiles cannot extend other custom profiles.

If the user and project files define the same custom profile differently, Fuigo uses the user profile and shows a startup warning. Run `/doctor` to see both file locations and how to resolve the conflict. Identical definitions do not produce a warning.

### Custom Profile Fields

| Field              | Type     | Description                                          |
| ------------------ | -------- | ---------------------------------------------------- |
| `extends`          | String   | Base built-in profile to inherit from (`workspace`, `devbox`, `read-only`, `strict`, `minimal`). Defaults to `workspace` when omitted |
| `restrict_network` | Boolean  | Block network access for child processes             |
| `workspace_write`  | Boolean  | `true` grants launch-folder writes; `false` makes the launch tree read-only, even under writable ancestors. Omitted: preserve the base profile unchanged |
| `read_only`        | String[] | Additional read-only paths                           |
| `read_write`       | String[] | Additional read-write paths                          |
| `deny`             | String[] | Paths or globs to kernel-deny (read + write/rename; see notes). An entry with `*`, `?`, or `[` is a glob |

Omitting `workspace_write` preserves existing custom profiles exactly: `workspace` (the default base), `strict`, and `devbox` grant launch-folder writes; `read-only` omits that grant; `minimal` installs the explicit read-only boundary. Setting `true` on a `minimal` or `read-only` base grants launch-folder writes, subject to the profile's other protections. The value must be a TOML boolean (`false`, not `"false"`); bad types produce a config parse warning. Unknown custom profile keys are ignored with a stderr warning naming each key. `workspace_write` belongs in `[profiles.<name>]` in `sandbox.toml`, not `[sandbox]` in `config.toml`.

Like any path-based sandbox, workspace write protection does not revoke access through aliases that already exist outside the workspace, such as a pre-existing hard link or a writable bind mount under a writable temp directory. Those paths retain their own access permissions; the sandbox does not search for or block pre-existing aliases.

> **Note on `read_only` / `read_write`:** These are **literal directory grants**,
> not globs. A trailing `/**` (or `/*`) is treated as the parent directory, so
> `…/cache/**` grants `…/cache` (and a bare `/**` grants `/`). Any entry that
> still contains `*`, `?`, or `[` after that (e.g. `/home/**/cache`, or a
> directory literally named `dir[1]`) is skipped with a warning — list the
> concrete directories you need, or put globs under `deny`. Entries with
> leading or trailing whitespace are also skipped with a warning: whitespace
> is significant in literal paths, so fix the entry rather than relying on
> trimming.

> **Note on `deny`:** A non-empty `deny` list is **kernel-enforced**. Denied paths
> are **read-denied and write/rename-denied** via Seatbelt on macOS and a bwrap
> bind-over on Linux, so a denied path can neither be read (via `bash`, `grep`, or
> subagents) nor relocated out of the deny set and read elsewhere (the
> `mv secret x && cat x` bypass is closed). On **Linux**, read-deny requires
> `bubblewrap`: if it is missing (or any single deny path can't be bound), Fuigo
> refuses to start rather than run with denied paths exposed (`devbox`, which only
> write-denies `/data`, still falls back to Landlock). Writes to paths **not** in
> `deny` are controlled by what you grant in `read_write`.

> **Globs in `deny`:** An entry is a **glob** if it contains `*`, `?`, or `[`.
> Those characters **always** mean glob — to deny a literal file whose name
> contains them, name a parent directory instead. The supported, gitignore-style
> subset is:
>
> - `*` — any run of characters within one path segment (stops at `/`)
> - `?` — exactly one character within a segment
> - `**` — spans directories (as a whole path segment, e.g. `**/`, `a/**`); `**/`
>   also matches zero directories, so `**/.env` matches `.env` and `sub/.env`
> - `[abc]` / `[a-z]` — character classes; a leading `!` **or** `^` negates
>   (`[!a]` and `[^a]` both mean "not `a`")
>
> Brace alternation (`{a,b}`), backslash-escapes, empty path segments (a
> doubled `//` or a trailing `/`), `.` or `..` segments, and the unusual class
> forms `[]…]` (literal `]` first) and POSIX `[[:…:]]` are **not** supported,
> so the two platforms
> can never interpret a glob differently. A glob using an unsupported
> metacharacter, or one that is malformed, makes Fuigo **refuse to start** (fail
> closed) on **both** platforms — write `*.pem` and `*.key` as separate entries
> rather than `*.{pem,key}`.
>
> Relative globs are anchored at the workspace; absolute globs (e.g.
> `/home/**/.ssh`) at their literal prefix. Non-glob entries keep exact-path
> matching. A relative glob matches **only inside the workspace**. To deny
> files elsewhere, write the entry as an absolute path. Enforcement otherwise
> differs by platform:
>
> - **macOS is airtight:** each glob becomes a Seatbelt regex applied at runtime,
>   so matching files are denied **even if created after Fuigo starts**.
> - **Linux is best-effort:** a mount namespace can't glob at runtime, so each
>   glob is expanded to the files that **exist at launch** and those are bound
>   over. Files created **later** that match a glob are **not** covered — name
>   exact paths for anything that must be airtight on Linux. A matched symlink
>   is masked together with its resolved target. A glob that matches too many
>   files, or whose tree is too deep or broad to scan, makes Fuigo **refuse to
>   start** rather than under-enforce; the error names the globs and the
>   directory where the scan stopped. The launch scan starts at each glob's
>   literal prefix and includes gitignored and hidden files, so on very large
>   workspaces prefer anchored globs (`certs/**/*.pem` scans only `certs/`)
>   over bare `**` patterns. If Fuigo warns that too many denied paths may
>   prevent startup, deny the folder itself to hide everything in it, including
>   files added later.

---

## How It Works

The sandbox is applied to the **entire fuigo process** at startup using kernel primitives -- not per-command wrapping. This means all tool operations are covered:

- `read_file`, `search_replace`, `list_dir` -- restricted by Landlock/Seatbelt in-process
- `bash` commands, `grep` (rg) -- child processes inherit FS restrictions automatically
- Network -- on Linux, child processes can be blocked via seccomp; on macOS this is a no-op

When a non-`off` sandbox profile is **requested** (CLI, `FUIGO_SANDBOX`, config, or a managed requirement):

- The agent runs **in-process**, not through the shared leader, so tool calls stay in this process when the profile is enforced. If leader mode would otherwise have been on, a one-line note at startup says so
- If the profile cannot be applied, Fuigo refuses to start; only `devbox` continues without enforcement (see [Platform Support](#platform-support)), and it still refuses the leader so tools are not delegated elsewhere
- `fuigo workspace start`, `restart`, and `resume` are unavailable; `pause`, `stop`, and `status` still work

Disable the profile at the source that selected it to use the refused commands.

The sandbox is **irreversible** once applied. The agent cannot relax restrictions at runtime.

---

## Resuming Sessions

The profile a session was started with is saved with the session and is **fixed
for the life of the session**. When you resume it (`fuigo --resume <id>`,
`fuigo --continue`, or `fuigo -r`), Fuigo restores that same profile automatically —
so a session started with `--sandbox workspace` won't silently come back under a
stricter default and break commands that previously worked.

Resuming will **not** change a session's sandbox:

- Omitting `--sandbox` on resume uses the session's saved profile.
- Passing `--sandbox <profile>` that **matches** the saved profile is allowed.
- Passing `--sandbox <profile>` that **differs** from the saved profile is
  **refused with an error** — changing a resumed session's sandbox is a safety
  footgun (it could widen access the session was meant to be confined to, or
  break a session that relied on broader access). Start a new session to use a
  different profile.

Profile resolution order for a **new** session:

1. An explicit `--sandbox <profile>` flag or `FUIGO_SANDBOX` environment variable
2. The `[sandbox] profile` in your config
3. `off` (no sandbox)

---

## Platform Support

| Platform | Mechanism | Minimum Version        |
| -------- | --------- | ---------------------- |
| Linux    | Landlock  | Kernel 5.13 or later   |
| macOS    | Seatbelt  | macOS (all versions)   |
| Windows  | None      | Not available (use WSL2 with bubblewrap) |

The sandbox is available on Linux and macOS only, and it is optional and off by default on every platform. Fuigo has no native Windows sandbox. Users who want one can run Fuigo inside WSL2 with bubblewrap installed (`sudo apt install bubblewrap` in the WSL2 distribution); there it is the Linux sandbox described above. On Windows itself no sandbox can exist, so a configured profile other than `off` is not applied: Fuigo still starts and runs, and prints this warning on stderr at every start (also in headless runs, before the first model request, and before a `fuigo wrap` command starts), shows it as a notice when a session starts (the TUI and ACP clients receive it as a config notice; in headless `plain` output the stderr line is shown once), and lists it as a `Sandbox warning` line in the `/status` view:

```text
warning: Sandbox profile workspace is set but sandboxing is not available on Windows: commands and file tools run unsandboxed. The sandbox is optional and off by default. To use one, run Fuigo inside WSL2 with bubblewrap installed (sudo apt install bubblewrap).
```

With profile `off` or no profile, nothing is shown. For `fuigo wrap`, the warning follows the profile in your configuration; a `--sandbox` option on the command line is not consulted.

On Linux, Fuigo launches `bwrap` from `/usr/bin`, `/bin` or `/usr/local/bin`, in that order. Only when none is installed there does it use a `bwrap` found on `PATH`, and then it warns once on stderr. A candidate whose file or directory your user, your group or others can write is skipped with a warning that names the path (it could be replaced by something the sandbox is meant to confine), and the next candidate is tried. A safe candidate is always preferred; if every candidate is writable, Fuigo still uses the first one (it warns, it does not refuse) and shows a loud warning through the usual channels (stderr, session notice, `/status`, welcome screen): it can be replaced by a user-level program, so reinstall bubblewrap from your system packages. The launcher that was chosen is written to the debug log once per process and shown as a `Sandbox launcher (bwrap)` line in `/status`.

On Linux and macOS, if the sandbox cannot be applied (e.g., unsupported kernel, missing entitlements), Fuigo continues without enforcement only for the `off` and `devbox` profiles, and records that in its log. For every other profile (`workspace` and the other built-in enforcing profiles, and any **custom profile**), Fuigo refuses to start rather than run with its protections missing. A custom profile that cannot be applied (unknown profile, malformed `sandbox.toml`, or, on Linux, `bubblewrap` unavailable for a non-empty `deny`) is refused the same way.

---

## Network Restrictions

On Linux, profiles with `restrict_network` block network access in **child processes** (bash commands, scripts) via seccomp. On macOS, network blocking is a no-op: the profiles marked "Blocked" do not restrict child-process network access there (the seccomp filter is installed only on Linux). Built-in tools that make HTTP requests in-process (web search, LLM API calls) are never affected -- the agent needs network access to function.

In practice, on Linux this means:

- `web_search`, `web_fetch`, and the LLM API always have network access
- `bash` commands like `curl`, `wget`, and `npm install` are blocked when `restrict_network` is enabled

---

## Shell Environment Policy

The sandbox controls which files and network a subprocess can reach. The top-level `[shell_environment_policy]` table controls which environment variables it inherits, so a tool command the model runs cannot read a secret that happens to sit in your shell environment.

```toml
[shell_environment_policy]
inherit = "core"                 # all (default) | core | none
ignore_default_excludes = false  # also drop *KEY* / *SECRET* / *TOKEN*
exclude = ["ACME_*", "CI_*"]     # drop these names
include_only = ["PATH", "HOME"]  # if set, keep only these names
set = { MY_FLAG = "1" }          # force these values
```

Fuigo builds the child environment in order: it starts from `inherit` (`all` keeps everything, `core` keeps a small platform set such as `PATH` and `HOME`, `none` starts empty); drops the built-in secret patterns `*KEY*`, `*SECRET*`, and `*TOKEN*` unless `ignore_default_excludes = true`; drops any `exclude` matches; applies `set`; and, when `include_only` is non-empty, keeps only the matching names. Patterns are case-insensitive globs (`*`, `?`).

Whatever the policy says, model-provider credentials never reach a child implicitly. Fuigo always drops the key variables of every provider it knows (`FUIGO_API_KEY`, `FLUX_API_KEY`, `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY` and the rest), plus every variable your config names as holding a credential: each `env_key` and each `env_http_headers` variable under `[model.*]` and `[model_providers.*]`. Basic platform variables (`PATH`, `HOME`, `USER`, `LANG`, `TMPDIR`, `APPDATA`, ...) are never dropped this way, even if a header mapping names one. A name stays dropped for the rest of the Fuigo process once a loaded config has named it, including after you remove it from the config. If a config change adds such a name while a persistent shell is running, that shell starts over (in the same directory) before its next command, so variables, functions and aliases set in earlier commands are gone. This applies to the commands the model runs with the bash tool, hooks, stdio MCP servers and LSP servers. Commands you type yourself after `!` run with your full environment, as in your own terminal. To give one of them a key on purpose, say so explicitly: `set` here for the bash tool, the server's `env` table for an MCP or LSP server, the hook's `env` map for a hook.

Apart from that, the default (`inherit = "all"`, `ignore_default_excludes = true`) leaves the environment untouched, so nothing else changes until you configure a policy. On the non-persistent backend the policy also filters variables captured from your login shell, so an `.rc` file export cannot slip a secret past `exclude` or `include_only`. The persistent shell is one exception: it applies the policy to its base environment, but variables that an `.rc` file exports during login are replayed from a snapshot and are not re-filtered, so keep secrets out of shell startup files there. Enforcement covers the bash tool and terminals on macOS, Linux, and Windows.

---

## Event Logging

Sandbox events are logged to `~/.fuigo/sessions` for debugging. Events include:

- Profile applied (which profile, timestamp)
- Violations (attempted access to denied paths)

---

## Per-command sandbox (workspace sessions)

Separately from the whole-process profiles above, the workspace the leader exposes to a hub can confine **each shell command** a hub session runs. It is **off by default**: nothing changes until you ask for it.

| Mode | What it does |
| --- | --- |
| `off` (default) | Commands run exactly as before. The folder probes nothing and opens no grant store. |
| `observe` | Commands run unwrapped and are counted. Nothing is blocked and nothing is asked; no card is ever shown. |
| `enforce` | Each command runs inside an OS sandbox (macOS Seatbelt): writes limited to the workspace and temp directories, the network only through a local exact-origin proxy, protected paths (Fuigo's own settings, `.git/hooks`, the daemon's control socket) never writable. A denial raises a card; allowing it records a grant and re-runs the command once. |

The mode is the first of, highest to lowest: the `FUIGO_SANDBOX_MODE` environment variable, `[sandbox] mode = "…"` in `<fuigo home>/managed_config.toml` (an administrator's switch), `[sandbox] mode = "…"` in `<fuigo home>/workspaced.toml`, then `off`. A folder's own `.fuigo/workspaced.toml` may only **raise** the mode, never lower it. A layer file that is present but unreadable or refused (a symlink into a place a command can write, another user's file, not TOML) counts as `enforce`, never as absent.

**An unsupported platform is a warning, not a refusal.** Only macOS has an OS backend today. On Linux and Windows `enforce` runs as `off`, with a loud warning that names the platform and the layer that asked for it, and commands are never refused for want of a backend. `sandbox.status` reports the mode as degraded (`enforce_without_backend`).

### Which prompts the sandbox card replaces

When a shell command really runs inside the sandbox (`enforce` with an OS backend, a foreground command whose output Fuigo reads back), the sandbox already confines what the command can do, and anything it blocks is settled by a card. In that case, and only then, the sandbox card takes the place of exactly these prompts for that command:

1. **Unparseable shell**: the script could not be broken into commands to check, or a read-only command asks only because it is not plain text (`ls ~/x`, `ls 2>&1`, `cd src && git status`; see [Plain text first](22-permissions-and-safety.md#read-only-shell-commands)).
2. **Unvetted environment**: the command sets an environment variable outside the known-safe set.
3. **Unresolved argument**: argument values that depend on shell expansion (`"$LOG"`).
4. **Network egress**: a plain network client (`curl`, `wget`) and nothing else wrong with the command, only while the folder's egress proxy is serving it; the proxy asks per host.
5. **File write inside the sandbox's write scope**: a broad allow rule that Fuigo defers to a prompt only because the command writes a file, when the file is a concrete path inside the workspace or the temporary directories and not inside a `.git` directory.

Every other prompt stays: writes to protected targets (`.git/hooks`, shell startup files, Fuigo's own configuration, anything persistent outside the sandbox's scope), commands that can run code or change the host (`DangerousCommand`, execution callbacks and ambient git configuration, environment injection, nested or dynamic shells, special executable surfaces), your own deny and ask rules, hook prompts, the peer guard and every tool that is not a shell. A command with even one reason that is not on the list keeps its prompt as a whole. The prompt for `dontAsk` mode is a refusal, and it stays a refusal.

The condition is checked for each command when it is decided, from the sandbox's state at that moment. If the mode is `off` or `observe`, if `enforce` fell back to `off` because the host has no backend, if the command is not run through the wrapper (a background run, or a shell tool whose output Fuigo cannot read back), or if you turned the sandbox off since the last command, every prompt comes back at once. With the default configuration (`off`) nothing changes.

### IP addresses in tool URLs

The upstream-vendor egress guard refuses *names*, and an IP address has none. A tool that takes a URL from the model (`web_fetch`) therefore refuses every **public** IP-address URL — `https://8.8.8.8/`, `http://134744072/`, `https://[2606:4700:4700::1111]/`, however it is spelled — because a bare address cannot be told from an upstream vendor's. Use the hostname. Private, loopback and link-local addresses keep their existing handling (blocked, except `127.0.0.0/8` and `::1` when `allow_local` is on). The only way to allow a public address is the guard's own full lift, `FUIGO_ALLOW_UPSTREAM_HOSTS=1`, which lifts the guard for every connection in the process; an exact-hostname list cannot name an address. Commands running under the per-command sandbox cannot reach an address at all: the local proxy only accepts hostnames.

---

## When to Use Sandbox Mode

**Use `workspace` when:**

- Working on your own projects and you want basic write protection
- Running in shared environments where you want to limit the scope of changes

**Define a custom profile with a `deny` list when:**

- You need to block specific files (e.g. `.env` or credential paths) on top of a base profile
- You need kernel enforcement that covers `bash`, `grep`, and subagents — not just the `read_file` tool

**Use `read-only` when:**

- Reviewing code you do not trust
- Exploring a codebase without risk of accidental modification
- Running code analysis or audits

**Use `strict` when:**

- Analyzing untrusted or third-party code
- Running in security-sensitive environments
- You want maximum isolation

**Skip sandbox when:**

- The agent needs to install dependencies (`npm install`, `pip install`)
- The agent needs to modify files outside the working directory
- You are working in a trusted environment and want maximum flexibility

---

## Trade-offs

| Aspect      | Without Sandbox            | With Sandbox                    |
| ----------- | -------------------------- | ------------------------------- |
| Safety      | Agent has full system access | Agent restricted to profile rules |
| Capability  | Can do anything            | Limited by profile              |
| Performance | No overhead                | Negligible overhead             |
| Recovery    | Must trust the agent       | Kernel enforces boundaries      |

The sandbox enforces limits at the OS level -- through Landlock or a mount namespace on Linux, and Seatbelt on macOS -- not a separate VM.

## Worktrees under `enforce`

Worktrees keep working in `enforce` mode, and Fuigo does not refuse or hide them.
The sandbox wraps the shell commands the agent runs, one command at a time.
Creating a worktree (`fuigo -w`, `fuigo worktree create`, `/fork` into a worktree, a subagent's worktree) is done by Fuigo itself, outside any wrapped command, so it writes under `~/.fuigo/worktrees/` as it does with the sandbox off.
A session served from inside a Fuigo worktree is the one writable tree under the Fuigo home, so its commands can write in their own worktree and nowhere else there.
