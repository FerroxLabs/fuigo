# MCP Servers

MCP (Model Context Protocol) servers extend Fuigo with external tool integrations. They let Fuigo interact with any service that implements the MCP standard.

---

## What Are MCP Servers?

An MCP server is a process that exposes tools to Fuigo over a standardized protocol. When you configure an MCP server, its tools become available to the model alongside Fuigo's built-in tools. The model can discover and call these tools during a session.

If a server takes more than two seconds to start and its tools are unavailable, Fuigo shows a quiet line above the prompt. The line disappears when the server connects or fails.

For example, a GitHub MCP server might expose tools like `create_issue`, `list_pull_requests`, and `search_code`. A database server might expose `query`, `list_tables`, and `describe_schema`.

See the [MCP specification](https://modelcontextprotocol.io) for protocol details.

---

## Configuration

MCP servers are configured in `~/.fuigo/config.toml` under `[mcp_servers.<name>]` sections.

To distribute MCP servers to a team, or to restrict which servers users may run, see [Distribute across an organization](09-plugins.md#distribute-across-an-organization) in the Plugins guide.

### stdio Transport (Local Process)

Fuigo spawns a local process and communicates over stdin/stdout:

```toml
[mcp_servers.my-server]
command = "/path/to/server"           # Server executable
args = ["--flag", "value"]            # Command arguments
env = { API_KEY = "sk-..." }          # Environment variables
enabled = true                        # Enable or disable the server (default: true)
startup_timeout_sec = 30              # Server startup timeout, seconds (default: 30)
tool_timeout_sec = 6000               # Per-tool-call timeout fallback, seconds (default: 6000)
tool_timeouts = { slow_op = 120 }     # Per-tool timeout overrides, seconds
lazy = true                           # Start on the first tool call (default: false); see Start on First Use
```

> **Global startup-timeout override:** instead of setting `startup_timeout_sec`
> per server, you can change the default for all servers via the `MCP_TIMEOUT`
> environment variable (milliseconds, compatible with Claude Code) or
> `FUIGO_MCP_STARTUP_TIMEOUT_SECS` (seconds). A per-server `startup_timeout_sec`
> still takes precedence over both. Cold-start `npx`/`uvx` servers that download
> packages on first launch often need this; the default is 30s.
>
> **MCP tool-result size cap:** large MCP / `use_tool` results are truncated
> inline (full payload spilled under the session `mcp/` folder). Default is
> **20_000 bytes**. Override via:
>
> - env `FUIGO_MAX_MCP_OUTPUT_BYTES` or `MAX_MCP_OUTPUT_BYTES` (bytes; Fuigo-native
>   wins if both set; Claude-style name, but we bound by **bytes** not tokens)
> - `config.toml` — user-level (`~/.fuigo/config.toml`) **or repo-level**
>   (`.fuigo/config.toml` anywhere on the cwd → git-root chain; the deepest
>   file wins, and the repo value applies only once the folder is trusted):
>
> ```toml
> [mcp]
> max_output_bytes = 40000
> ```
>
> Precedence: requirements.toml > env > repo `.fuigo/config.toml` >
> user/managed config > default. Repo edits apply to running sessions in that
> directory via config hot-reload.

#### Share a local server between sessions

Set `share = true` in the server's own `[mcp_servers.<name>]` table in
`~/.fuigo/config.toml`. Eligible sessions on the same agent host can reuse one
stdio process when their launch settings and account match. The session folder
must be trusted, and it must be the folder the agent host runs in: a session
in another folder runs the server privately, and `/mcps` says "Private —
Launch folder differs". Approve the updated definition if prompted. Separate
agents start separate servers: terminals share a server only when they all
use one agent leader (`[cli] use_leader = true`) and work in its folder.

```toml
# ~/.fuigo/config.toml
[mcp_servers.docs]
command = "docs-mcp"
args = ["--read-only"]
share = true
```

Use this for trusted, noninteractive servers with one tool catalog, explicit
credentials and no remembered per-session state. One process sees every
caller's data. Choose a server that exits within about a second after stdin
closes; Fuigo stops one that is still running after three seconds. Keep
servers that need input forms, a configured working directory, a hidden login
or a session ID private. Project settings, imports and remote transports stay
private.

Launchers such as `npx`, `uvx` and `docker run` can be shared. Sessions share
the version that is already running. A shared process never changes once it
has started. When its definition changes, Fuigo stops sending it new calls;
calls already running can finish. A changed credential takes effect the next
time a session prepares the server: the running process then stops taking new
calls the same way. If the process exits or stops reading its input, Fuigo
keeps any complete reply it already received. Calls still awaiting a reply
fail once with an unknown outcome and are never sent again. Each session
starts or joins a new process only after its own approval and checks pass.
With `mcp_auto_restart = false` an exited server stays down, as a private one
does. If a shared process cannot be started or listed, the session starts its
own private process as before. A definition that changes back to an earlier
version stays private ("Launch changed") until the agent restarts.

Each session keeps its own settings for its calls (model calls, hooks, direct
calls and resource reads alike): its tool timeouts, image setting, permission
mode and approvals. A subagent uses its parent's process under its parent's
approval, with its parent's timeouts and image setting. Disabling the server or withdrawing its approval
stops new calls at once; `/untrust`, logging out and switching accounts leave
a running server as they leave a private one. Remove `share` or set it to
`false` to return to private launches after reload. Saving a server from
`/mcps` writes it without `share`, so add it back in `config.toml` to share
again.

`/mcps` says what happened to each server with `share = true`:

- "Shared on this host": the sessions of your agent leader use one process.
- "Shared within this agent — separate agents start separate servers": the
  sessions of this terminal use one process; other terminals start their own.
- "Shared through the parent session": a subagent uses its parent's process.
- "Private — " and a reason, for example "Private — Unknown account" when you
  are not signed in: the session runs its own process as before.

Servers without `share = true` show no sharing text.

With automatic restart enabled, a private stdio server gets up to three
automatic respawns between healthy runs. The budget resets after the server
has stayed ready for a minute or its definition changes. After the budget
runs out, a call can try once the server has had a minute to recover.
A failed try starts another one-minute pause. Refresh in `/mcps` can make
that try due sooner. This works in the same session, including for servers
without a saved tool list.

### HTTP/SSE Transport (Remote Server)

For remote MCP servers accessible over HTTP:

```toml
[mcp_servers.remote-api]
url = "https://mcp.example.com/api"
headers = { "Authorization" = "Bearer token" }
```

Fuigo speaks streamable HTTP to every `url` server, including one marked `transport = "sse"`. It has no client for the legacy two-endpoint SSE protocol, so a server that offers only that fails the handshake (`fuigo mcp doctor` says so). Point `url` at the server's streamable HTTP endpoint (often `/mcp`), or bridge the server with a stdio proxy such as `npx mcp-remote <url>`.

MCP data-plane requests (JSON-RPC and SSE) and the anonymous-access probe carry a
default `User-Agent: fuigo-cli/<version>` header, where `<version>` is the Fuigo binary
version. OAuth discovery, client registration, and token requests are issued by the
rmcp OAuth client and keep its own behavior (no default `User-Agent`). A valid
`User-Agent` entry in the server's `headers` overrides the default; an invalid
configured `User-Agent` value is dropped by header parsing (with a warning), so such a
server still receives the default. Exception: Figma MCP servers (server name `figma`,
legacy managed name `fuigo_com_figma`, or a `figma.com` host — all case-insensitive)
send the bare token `fuigo-cli` with no version unless the config supplies its own
`User-Agent`.

### Streamable HTTP with Session ID

```toml
[mcp_servers.my-streamable-server]
url = "https://mcp.example.com/api/mcp"
headers = { "x-mcp-session-id" = "{{session_id}}" }
```

---

## CLI Management

Manage MCP servers from the command line without editing config files:

```bash
# List configured MCP servers
fuigo mcp list
fuigo mcp list --json          # Machine-readable output

# Add a stdio server. Everything after -- is the server command, so flags
# like -y reach the server instead of being parsed by fuigo.
fuigo mcp add filesystem -- npx -y @modelcontextprotocol/server-filesystem /path/to/dir

# Add a stdio server with environment variables (-e is repeatable)
fuigo mcp add postgres -e DATABASE_URL=postgres://localhost/mydb -- npx -y @modelcontextprotocol/server-postgres

# Add a remote HTTP server
fuigo mcp add --transport http sentry https://mcp.sentry.dev/mcp

# Add a remote server with an authentication header (--header is repeatable)
fuigo mcp add --transport http api https://mcp.example.com/mcp --header "Authorization: Bearer YOUR_TOKEN"

# Add a remote SSE server
fuigo mcp add --transport sse linear https://mcp.linear.app/sse

# Remove a server
fuigo mcp remove github

# Enable or disable a local/TOML (or compat-sourced) server
fuigo mcp enable github
fuigo mcp disable github

# Diagnose a server's configuration and connectivity
fuigo mcp doctor               # Check every configured server
fuigo mcp doctor github        # Check one server
fuigo mcp doctor --json        # Machine-readable output

# Start a server and list its tools with their arguments
fuigo mcp list-tools github
fuigo mcp list-tools github --json

# Sign in to an HTTP or SSE server
fuigo mcp login linear
```

`fuigo mcp list-tools` prints each tool as `name(required, optional?)` with the first line of its description. It also fills the server's [tool cache](#tool-cache) when its launch values can be verified across sessions. `fuigo mcp login` signs in from the shell; see [MCP OAuth](#mcp-oauth).

`doctor`, `list-tools` and `login` start only servers a session would start: not a disabled one, one your organization blocks, one [held until you approve it](#changed-servers-are-held-until-you-approve-them), or a project server in a folder you have not trusted. To trust the folder, run `fuigo --trust` in it once; `--trust` is an option of `fuigo` itself, not of `fuigo mcp`. `list-tools` and `login` also leave out servers from a vendor source you turned off (see [Compatibility](#compatibility)) and name that setting; `doctor` checks those servers too.

`fuigo mcp remove` also deletes the server's tool cache. A running session follows `fuigo mcp enable` and `fuigo mcp disable` without a restart.

The transport defaults to `stdio`; pass `--transport http` or `--transport sse` for remote servers.

By default `fuigo mcp add` writes to `~/.fuigo/config.toml` (`--scope user`). Use `--scope project` to write to `.fuigo/config.toml` in the current directory instead, which can be committed and shared with your team (see [Project-Scoped MCP Servers](#project-scoped-mcp-servers)). Header and environment variable values are stored verbatim, so reference secrets as `${VAR}` instead of pasting them into a committed project config (see [Example Configurations](#example-configurations)). `fuigo mcp list` shows servers from both scopes, marking project-scoped ones with `(project)` and disabled ones with `(disabled)`.

`fuigo mcp remove` searches both scopes and exits 0 after removing the server. It exits 1 when the name is not found, or when the name is defined in both user and project scope — pass `--scope` to say which one to remove.

`fuigo mcp enable` / `disable` persist the personal on/off state to user `~/.fuigo/config.toml` (`disabled_mcp_servers`, and `[mcp_servers.<name>].enabled` when that entry exists). Scope:

- **Campaign stdio servers:** a stdio server added by a campaign is listed as off and does not start until you turn it on (`/mcp` or `fuigo mcp enable <name>`). Turning it on approves its current command, arguments and working directory (`[approved_campaign_mcp_servers]` in your own `config.toml`); if the campaign later changes any of them, the server is off again until you turn it on again. Turning it off withdraws the approval.

- **Known names:** user/project Fuigo TOML, names already on the disabled list, compat sources (`.mcp.json`, Claude, Cursor), and **plugin** MCP servers (same discovery as doctor/`/mcps`).
- **Enable only:** if the cwd-nearest project definition has sticky `enabled = false`, that single key is cleared (comments preserved); disable never rewrites project configs.
- **Not full `/mcps` parity:** gateway connectors (`managed_gateway:…`, stored under `disabled_mcp_tools.__managed_gateway_connectors`) stay Space-only in the TUI. Idempotent; unknown names exit 1.

Breaking changes from earlier releases: `--env` now takes one `KEY=value` per flag (use `-e A=1 -e B=2`, not `--env A=1 B=2`), and server names may only contain letters, numbers, hyphens, and underscores.

---

## Project-Scoped MCP Servers

MCP servers can be configured per-project by placing a `.fuigo/config.toml` in your repository:

```
my-project/
  .fuigo/
    config.toml
  src/
  ...
```

```toml
# .fuigo/config.toml
[mcp_servers.linear]
url = "https://mcp.linear.app/mcp"
enabled = true
```

When a server exposes a native HTTP/SSE endpoint, prefer the `url` form over wrapping it in a stdio proxy such as `npx mcp-remote <url>`. Fuigo handles HTTP/SSE and OAuth directly, so the native form avoids an extra subprocess per session. It also registers Fuigo's own OAuth client with the provider.

Fuigo walks from the current directory up to the git repo root, loading `.fuigo/config.toml` at each level:

| Location | Scope | Priority |
|----------|-------|----------|
| `~/.fuigo/config.toml` | All projects | Lowest |
| `<repo-root>/.fuigo/config.toml` | This repository | Medium |
| `<cwd>/.fuigo/config.toml` | Current directory | Highest |

If a project defines a server with the same name as a global one, the project version replaces it entirely (fields are not merged).

Project-scoped files contribute `[mcp_servers]`, `[plugins]`, and `[permission]` entries. Fuigo reads most other config sections only from `~/.fuigo/config.toml`.

---

## Tool Naming

MCP tools are namespaced with the server name to avoid collisions:

- Server `filesystem` with tool `read_file` becomes `filesystem__read_file`
- Server `github` with tool `create_issue` becomes `github__create_issue`

---

## Toggle Servers at Runtime

You can enable or disable MCP servers without restarting Fuigo (TUI `/mcps` or CLI — see [CLI Management](#cli-management)).

### The /mcps Modal

Open the MCP servers modal in the TUI:

- Run `/mcps` as a slash command
- Or press `Ctrl+L` (non–VS Code family) and navigate to the MCP Servers tab; on VS Code family use `/plugins` or `/mcp` and open the MCP Servers tab

From the modal you can:

- See each server's source, enabled state, and tool count
- Enable or disable a server with `Space`
- Expand a server to view the tools it provides
- Refresh the list with `r` after you edit `config.toml`
- Authenticate an OAuth server with `i`
- Add a server with `a`, or remove a local server with `x` (the modal asks for confirmation; press lowercase `y` to remove, or any other key to cancel)

### Tool Discovery

The model has access to two built-in tools for working with MCP servers:

- `search_tool` — Discover available integration tools across all enabled MCP servers. Use this to find tools by name or description.
- `use_tool` — Call an integration tool discovered via `search_tool`. Specify the fully-qualified tool name (e.g., `github__create_issue`).

### Tool Cache

Fuigo can save tool lists for servers defined in your own or a project's config under `~/.fuigo/mcp/tool-cache`. A new session offers a saved list while the server connects, then replaces it with the live list. Servers whose launch values depend on substitutions or external sign-in credentials list their tools live. To turn the cache off:

```toml
# ~/.fuigo/config.toml
[mcp]
tool_cache = false   # default: true
```

### Start on First Use

A local server (one with a `command`) can wait until one of its tools is called before its process starts. Set `lazy = true` on the server, or turn it on for every local server:

```toml
# ~/.fuigo/config.toml
[mcp]
lazy_start = true    # default: false; a server's own `lazy` wins
```

The first session starts the server and records that it discovered the approved definition.
Later sessions can show it as `idle (starts on first use)`. A static definition offers its
saved tools right away. For a definition with substituted values, Fuigo saves only the
fact that discovery ran. The first MCP tool search, direct tool call, or named resource
request discovers the current tools. Listing all resources leaves idle servers alone.
A failed start pauses retries for 60 seconds. Lazy start applies to local commands
with an approved definition and a usable cache record.

A local server keeps the tools already listed in the session when its automatic
restarts run out. Remote servers also wait one minute before a new connection is due.
Refreshing `/mcps` can make a new attempt due sooner.

A server's `lazy` counts from the file that defines the server, so a folder you do not trust cannot change it for your own servers. When you stop trusting a folder, its MCP servers stop in all sessions of this Fuigo process, and a child agent that is already running drops the stopped servers' tools before its next request. Trusting the folder again brings the servers back in those sessions; a child agent that is already running does not get them back, only child agents started afterwards do. Idle servers cannot start. Disabling a server also blocks the next start, even before the configuration watcher reloads.

---

## Changed Servers Are Held Until You Approve Them

Fuigo records each MCP server definition from your config files the first time it starts it. If the definition later
changes (the command, its arguments, the environment, the URL, the headers or the OAuth settings) Fuigo does not start
the changed server until you approve it. This applies in every permission mode, bypass included, and to every config
file Fuigo reads MCP servers from (`config.toml`, `.mcp.json`, `.cursor/mcp.json`, `~/.claude.json`, agent definitions).

That includes edits made while a session is open. When an MCP config file changes under a running session, the old
server stops and the changed one is held: it does not start until you approve it. Edits Fuigo makes itself (`fuigo mcp
add`, the setup prompts) are approved as they are saved, so they are never held.

A held server is reported as a notice ("MCP server `notes` was not started: its definition ... changed since you
approved it"), never silently skipped. To approve it:

- **When a session starts:** the TUI asks about each held server, shows what it will now run or connect to, and offers
  **Approve and start** or **Keep it stopped**. Keeping it stopped records nothing, so you are asked again next session.
  Nothing is asked when nothing is held.
- **In a running session:** turn the server on in `/mcps`. That approves exactly the definition that was held, and the
  server starts.
- **From the command line:** `fuigo mcp enable <name>` prints the definition it approves and approves it. For a server
  declared inline in an agent definition, run `fuigo mcp enable <name> --agent <agent>`. Restart the session (or turn
  the server on in `/mcps`) to start it.

Every approval is of the definition you were shown: if the server changes again before you answer, the newer
definition stays held and the approval is refused ("definition changed again since it was shown; review it"). ACP
clients get the same guarantee by passing the optional `digest` field (the `heldDigest` from `_fuigo/mcp/list`) to
`_fuigo/mcp/toggle`; a toggle without it approves what the session holds, as before.

`fuigo mcp list` shows held servers, and `fuigo mcp list --json` adds `held` to every entry. A held entry also carries
`held_reason`, `held_origin`, `held_definition` (what it will run or connect to) and `held_digest` (the first 12 hex
digits of the definition's digest).

Approvals are kept in `~/.fuigo/mcp_approved_definitions.json`. If that file cannot be read, every server from your
config files is held until you fix it or run `fuigo mcp approvals reset`, which keeps the old file aside and starts a
new one. Only run it if you trust your current MCP config: the next session approves every server configured then.

A process that can rewrite both your MCP config and the approvals file can approve its own change.

## Compatibility

Fuigo loads MCP server configurations from multiple sources for compatibility:

| Source | Format | Location | Configurable |
|--------|--------|----------|-------------|
| `config.toml` | Native Fuigo config | `~/.fuigo/config.toml`, `.fuigo/config.toml` | Always on |
| `.claude.json` | Claude Code format | `~/.claude.json` | `[compat.claude] mcps` |
| `.cursor/mcp.json` | Cursor format | `~/.cursor/mcp.json`, `<project>/.cursor/mcp.json` | `[compat.cursor] mcps` |
| `.mcp.json` | MCP standard format | Project root (cwd to git root) | Loaded unless you have imported or dismissed the Claude import prompt (the import marker is set) |

All sources are merged in priority order: config.toml > Claude > Cursor > `.mcp.json`. Servers from higher-priority sources take precedence when names conflict.

The Claude and Cursor MCP sources are scanned by default. To disable scanning for a specific vendor, set `[compat.<vendor>] mcps = false` in `~/.fuigo/config.toml` or the corresponding environment variable (`FUIGO_CURSOR_MCPS_ENABLED`, `FUIGO_CLAUDE_MCPS_ENABLED`). See [Configuration](05-configuration.md#harness-compatibility) for details. Use `fuigo inspect` to see which MCP servers were loaded and their vendor origin (`[cursor]`, `[claude]`).

---

## MCP OAuth

For MCP servers that require OAuth authentication, Fuigo handles the credential flow automatically. When an MCP server requests OAuth credentials, Fuigo opens a browser-based authorization flow and stores the resulting tokens for future use.

You can also sign in from the shell with `fuigo mcp login <name>`. It prints the sign-in URL on standard error as well, for when no browser opens. The URL returns to a port on the machine that runs Fuigo, so on a remote machine forward that port or open the URL there. A running session uses the new token when it next connects to the server, or at once if it is waiting for the same sign-in. Servers of type `stdio` do not sign in.

If the saved sign-in file (`~/.fuigo/mcp_credentials.json`) is damaged, or its path is a link loop, a directory or another user's file, the sign-in still completes: Fuigo keeps the old one beside it as `mcp_credentials.json.corrupt-<number>` and starts a new file. If Fuigo is only denied permission to read your own file, the sign-in fails and the file stays as it is.

### Headers from a command

An HTTP or SSE server can take its request headers from a command instead of OAuth, for example a company token tool:

```toml
[mcp_servers.internal]
url = "https://mcp.example.com/mcp"
headers_helper = "company-token --mcp-headers"
```

The command must print one JSON object of header names to string values, such as `{"Authorization": "Bearer ..."}`, within 10 seconds. It runs each time Fuigo connects and once more when the server rejects the sign-in. Its output is never logged or saved. For such a server, `fuigo mcp login` and the `/mcps` sign-in run the command again and never open a browser.

---

## Example Configurations

Use the `url` form for hosted MCP servers and the `command` / `args` form for local stdio tools.

### Native HTTP (hosted services)

You must authenticate OAuth-based MCP servers before you can use them. Fuigo stores the resulting tokens under `~/.fuigo/mcp_credentials.json` as local plaintext with owner-only file permissions (`0600` on Unix). Prefer full-disk encryption on the host. After you edit `config.toml`, press `r` in the `/mcps` modal to refresh the server list.

```toml
[mcp_servers.linear]
url = "https://mcp.linear.app/mcp"
enabled = true

[mcp_servers.sentry]
url = "https://mcp.sentry.dev/mcp"
enabled = true

[mcp_servers.mixpanel]
url = "https://mcp.mixpanel.com/mcp"
enabled = true
```

For internal or self-hosted servers that authenticate with a static bearer token rather than OAuth, set the `Authorization` header explicitly:

```toml
[mcp_servers.internal-tools]
url = "https://mcp.internal.example.com/mcp"
enabled = true

[mcp_servers.internal-tools.headers]
Authorization = "Bearer <token>"
```

### Reading the token from a file

A token that another program rotates (a credential helper, a secrets agent) can live in a file instead of the config. Name the file with `bearer_token_file`:

```toml
[mcp_servers.internal-tools]
url = "https://mcp.internal.example.com/mcp"
bearer_token_file = "~/.config/internal-tools/token"
```

Fuigo reads the file again for every request, so a rotated token applies at once and no restart is needed. The rules, in plain words:

- **Only your own `config.toml`.** `bearer_token_file` is honoured only for a server defined in your own `config.toml`. In a project `.fuigo/config.toml`, a project `.mcp.json`, a plugin, a managed, remote or campaign config, or a server definition an editor hands over, it is ignored and Fuigo shows a warning. A repository you merely open can never make Fuigo read a file it chose and send it to a server it chose.
- **The whole server entry must come from your own config.** If a managed, requirements or campaign layer changes anything about that server's entry (any key at all, including `setup`, `url_template`, `command`, `headers` or a field added in a later version), Fuigo drops `bearer_token_file` for that server and shows a warning: the server then runs without your token, so the token can never be sent to an address you did not choose. Campaigns, including ones delivered remotely, cannot change any key of an MCP server you already have, and cannot set `bearer_token_file` or `bearer_token_env_var` on any server; they can still add a new server (without a token setting), and you get a warning when a campaign's change to an MCP server is ignored. A server added by an editor (`mcp/upsert`) never keeps a `bearer_token_file`, and the field is not written to your `config.toml`.
- **The file must be yours alone.** On macOS and Linux it must be a regular file owned by you, with no group or other permissions (mode `0600` or `0400`), at most 16 KiB, and not a symbolic link. (Windows has its own rule, below.) Fuigo checks this on every read. The token is the file's text without one trailing newline; it must have no spaces, control characters or non-ASCII characters inside, and at least 16 characters (a shorter file is refused with "token too short", so every accepted token can be redacted from logs).
- **The path is absolute or starts with `~/`.** Relative paths are refused, and `$VAR`, `${VAR}` or `%VAR%` in the path is never expanded (not even in your own `config.toml`, where other values are): the path is used exactly as written.
- **Where the token goes.** Only as `Authorization: Bearer <token>`, only to this server's URL, only over `https` (or plain `http` to a loopback IP address such as `127.0.0.1` or `[::1]`; the name `localhost` is not accepted for a token). A redirect to another origin is not followed with the token. For a plain-`http` server on this machine Fuigo bypasses any `HTTP_PROXY` setting, so the token never leaves the machine.
- **One credential per server.** Setting `bearer_token_file` together with `bearer_token_env_var` or an `Authorization` header is a configuration error for that server.
- **When a check fails,** that server is skipped with a one-line warning that names the server and the reason; your other servers start normally. If the file changes so that it fails a check later, requests to that server fail with the same short reason until it is fixed; nothing read earlier is reused.
- **Never shown.** The token is not written to logs, `/mcp`, `fuigo doctor`, error messages or telemetry; at most the path is shown. Limit: an MCP server you give a token to can return that token in its own tool results, and tool results are not scrubbed before they reach the model. Give a token only to servers you trust.
- **On Windows the file must be yours alone, too.** Fuigo accepts the file only when you own it and the only accounts with access are you, SYSTEM and Administrators. Access a file inherits from its folder counts: a token file in a folder that gives Users or Everyone read access is refused. A file with more than one hard link, a symbolic link or other reparse point, or a folder is refused as well. If you run Fuigo from an elevated (Administrator) session, files owned by the Administrators group are accepted. The path must be an ordinary file on a local drive: a network path (`\\server\share\...`), a mapped network drive, a device or pipe path (`\\.\...`) and a file stream (`file:stream`) are not accepted. Fuigo checks only the last part of the path for links, so a folder link that leads to a network location is not detected. A refused file skips that server only, with a warning that names the path, for example "remove access for other users from C:\Users\you\token.txt"; Fuigo keeps running and your other servers start normally. To fix a file, remove the inherited permissions and give only yourself access (in a Command Prompt):

  ```
  icacls "C:\Users\you\token.txt" /inheritance:r /grant:r "%USERNAME%:F"
  ```

  In PowerShell write the last argument as `"${env:USERNAME}:F"`. If you sign in with a domain account use `DOMAIN\you` in place of the user name. Then run `icacls "C:\Users\you\token.txt"` to look at the result: it should list only you (and optionally SYSTEM and Administrators). Remove any other name that is still listed with `icacls "C:\Users\you\token.txt" /remove "Name"`.

To avoid putting secrets in the config file, reference an environment variable with `${VAR}` (or `${VAR:-default}`). Fuigo expands string fields in `[mcp_servers.*]` — `url`, `command`, `args`, and the values in `env` and `headers` — at load time. A value referenced with `${VAR}` is not part of the approved definition: rotating it does not hold the server, changing the reference does:

```toml
[mcp_servers.internal-tools]
url = "https://mcp.internal.example.com/mcp"
enabled = true
headers = { "Authorization" = "Bearer ${INTERNAL_MCP_TOKEN}" }
```

### Local stdio

Use stdio for tools that must run locally (filesystem access, local databases, in-house servers).

```toml
# Filesystem access scoped to a directory
[mcp_servers.filesystem]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/path/to/allowed/directory"]

# Local Postgres
[mcp_servers.postgres]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-postgres", "postgresql://user:pass@localhost/db"]

# Custom server with a longer startup timeout and tuned per-tool timeouts
[mcp_servers.my-tools]
command = "/usr/local/bin/my-mcp-server"
args = ["--config", "/etc/my-mcp.json"]
startup_timeout_sec = 30
tool_timeout_sec = 120
tool_timeouts = { slow_analysis = 300, quick_lookup = 10 }
```

On Windows, npm installs launchers like `npx`, `npm`, `pnpm`, and `yarn` as `.cmd` batch shims (there is no `npx.exe`). Fuigo resolves a bare `command` such as `npx` to its real launcher path on `PATH` (honoring `PATHEXT`) before spawning, so these work without manually wrapping them in `cmd /c`. A `command` given as an absolute path or one containing a path separator is used as-is.

---

## Available MCP Servers

A partial list of MCP servers you can configure with the `url` or `command` forms shown above. Confirm the current endpoint or package name with each provider before use:

| Server | Transport | Endpoint / Package |
|--------|-----------|--------------------|
| Linear | HTTP (OAuth) | `https://mcp.linear.app/mcp` |
| Sentry | HTTP (OAuth) | `https://mcp.sentry.dev/mcp` |
| Mixpanel | HTTP (OAuth) | `https://mcp.mixpanel.com/mcp` |
| Filesystem | stdio | `@modelcontextprotocol/server-filesystem` |
| Git | stdio | `@modelcontextprotocol/server-git` |
| GitHub | stdio | `@modelcontextprotocol/server-github` |
| GitLab | stdio | `@modelcontextprotocol/server-gitlab` |
| PostgreSQL | stdio | `@modelcontextprotocol/server-postgres` |
| SQLite | stdio | `@modelcontextprotocol/server-sqlite` |
| Puppeteer | stdio | `@modelcontextprotocol/server-puppeteer` |

See the [MCP Server Registry](https://github.com/modelcontextprotocol/servers) for the full list of community servers and the [MCP specification](https://modelcontextprotocol.io) for protocol details.

---

## Servers declared by an agent

An agent definition (agent.md) can declare its own servers under `mcpServers`, either as the name of an already-configured server or as an inline definition. Inline definitions take the same fields as `config.toml` (`headers = { K = "v" }` and `env = { K = "v" }` maps) as well as the ACP list form. When the same server name appears in `config.toml` / `.mcp.json` and in the active agent's `mcpServers`, **agent.md wins**, including its HTTP headers. The agent's servers are put back on top after every config hot-reload and plugin reload, so a reload cannot restore the `config.toml` copy.

A server that the `enabled = false` switch or the admin policy blocks stays blocked: an agent definition cannot start it. Plugin agents and agents from an untrusted project folder ignore `mcpServers`.

## Subagents and MCP

Subagents inherit the parent session’s connected MCP servers by default, including plugin-sourced agents. Use agent frontmatter `mcpInheritance` to restrict that set (`all`, `none`, `named`, or `except`). Details are in [Subagents — MCP inheritance](16-subagents.md#mcp-inheritance).

If a child lists `search_tool` / `use_tool` but returns an empty catalog, check that:

1. The parent session actually connected the server (see Extensions / `fuigo inspect`)
2. The agent’s `mcpInheritance` is not `none` or a filter that excludes the server
3. Plugin agents cannot declare their own `mcpServers` in frontmatter — they only see parent-connected servers

---

## Troubleshooting

### Server Not Starting

```bash
# Test the server command manually
npx -y @modelcontextprotocol/server-filesystem /path

# Increase startup timeout
# In config.toml:
[mcp_servers.filesystem]
startup_timeout_sec = 30
```

For stdio servers, Fuigo captures the process's standard error to `~/.fuigo/logs/mcp/<server>.stderr.log`, truncated on each launch. Check this file when a server starts but fails to handshake:

```bash
tail -f ~/.fuigo/logs/mcp/filesystem.stderr.log
```

### Viewing Server Status

Use `fuigo inspect` to see all loaded MCP servers and the file each one comes from:

```bash
fuigo inspect          # Human-readable
fuigo inspect --json   # Machine-readable
```

### Debug Logging

```bash
RUST_LOG=debug FUIGO_LOG_FILE=/tmp/fuigo.log fuigo
tail -f /tmp/fuigo.log
```

Look for log entries containing `mcp` to trace server startup, tool discovery, and tool call execution.
