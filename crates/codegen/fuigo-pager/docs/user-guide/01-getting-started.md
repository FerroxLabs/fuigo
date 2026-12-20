# Getting Started

Fuigo is a terminal-based AI coding assistant from Ferrox Labs. It runs as a TUI (Terminal User Interface) that understands your codebase, executes shell commands, edits files, searches the web, and manages tasks.

You can use it interactively as a full-screen TUI, run it headlessly for scripting and CI/CD, or integrate it into editors via the Agent Client Protocol (ACP).

---

## Installation

Fuigo ships as an npm package. The npm install requires Node.js 20 or newer; the `fuigo` launcher selects the binary for your platform (macOS, Linux, or Windows on arm64 and x64). Install the latest stable release:

```bash
npm install -g fuigo
```

Install a specific version:

```bash
npm install -g fuigo@<version>
```

On **Windows**, run the same command from PowerShell or cmd; it installs the native Windows binary. WSL users run it inside WSL and get the Linux binary.

Verify the installation:

```bash
fuigo --version
```

Update to the latest version at any time, either through npm or with the built-in updater:

```bash
npm install -g fuigo@latest
# or
fuigo update
```

### Package managers

- Homebrew, once the FerroxLabs tap is public and populated. `brew install FerroxLabs/fuigo/fuigo`
- Scoop, once the FerroxLabs bucket is public and populated. Run
  `scoop bucket add fuigo https://github.com/FerroxLabs/scoop-fuigo`, then `scoop install fuigo/fuigo`.
- WinGet, once Microsoft accepts and indexes the manifest. `winget install --id FerroxLabs.Fuigo --exact`

These installs update and uninstall through their package manager (`brew upgrade fuigo`, `scoop update fuigo`,
`winget upgrade --id FerroxLabs.Fuigo --exact`), not through `fuigo update`. They are the native binary and need no
Node.js. For the package's
license and attribution, see `LICENSE` and `NOTICE` at its [source release tag](https://github.com/FerroxLabs/fuigo/tags).

To fetch a repository through Grove (NFS on macOS, FUSE on Linux) after
`[clone] enabled = true` in Grove config:

```bash
fuigo clone <url> [dir]
```

The default is a depth-1 checkout of the selected branch. Pass `--full-history`
for a complete clone. See [fuigo clone](27-fuigo-clone.md).

---

## First Launch

Start Fuigo by running:

```bash
fuigo
```

On first launch, Fuigo asks for an API key: paste your FluxRouter API key (from your FluxRouter dashboard), or pick a supported key that is already in your environment from the menu. Fuigo stores the key in `~/.fuigo/auth.json`, where it persists across sessions. There is no browser sign-in unless your deployment configures an identity provider or an external auth provider, in which case the first-launch menu also offers **Login with** that provider.

For CI/CD or any environment where you would rather not paste a key, set the `FUIGO_API_KEY` environment variable instead (`FLUX_API_KEY` works too; `FUIGO_API_KEY` wins when both are set):

```bash
export FUIGO_API_KEY="fuigo-..."
fuigo
```

See [Authentication](02-authentication.md) for the full set of auth options including OIDC, external auth providers, and device code flow.

---

## Basic Interaction

Once authenticated, Fuigo presents a full-screen TUI with two main areas:

- **Scrollback** -- the conversation history showing your prompts, Fuigo's responses, tool calls, file edits, and more.
- **Prompt** -- the input area at the bottom where you type messages.

Type a message and press `Enter` to send it. Fuigo reads files, runs commands, and edits code as needed. Each tool run streams into the scrollback in real time.

Press `Tab` to move focus between the prompt and the scrollback. While a turn is running, `Ctrl+C` cancels it once the composer is empty — with a draft, the first press only clears it. Idle, `Ctrl+C` asks for a second press to quit; set `single_ctrl_c_quit = true` under `[ui]` to quit on one press when nothing would be lost (no running turn, an empty draft, no queued prompts and no pending question). `Esc` never cancels a turn; mid-turn it shows a reminder to use `Ctrl+C`. Idle, press `Esc` twice within 800ms to clear a non-empty prompt, or (with an empty prompt and conversation messages) to open rewind — see [Keyboard Shortcuts](03-keyboard-shortcuts.md#escape). With the scrollback focused, use the arrow keys to select entries and to collapse or expand them. To navigate with `j`/`k` and fold with `h`/`l` instead, enable Vim mode.

### File References

Use `@` in your prompt to attach files:

```
@src/main.rs              # Attach a file
@src/main.rs:10-50        # Attach lines 10-50
@src/                     # Browse a directory
```

The `@` operator opens a fuzzy file picker. By default it respects `.gitignore` and hides dotfiles. Prefix with `!` to search hidden files:

```
@!.github                 # Search hidden files
@!.env                    # Attach a .env file
```

A line suffix takes one line (`@src/main.rs:42`) or a range (`@src/main.rs:10-50`).

An `@` path that starts with `/`, `~/` or `../` lists the files in that folder, so you can attach a file outside the workspace. `~/` is your home folder:

```
@~/notes/todo.md          # A file in your home folder
@~/                       # Browse your home folder
@../shared/               # A sibling folder
```

The picker only lists names. Set `at_picker_outside_workspace = false` under `[ui]` in `config.toml` to keep it to the workspace.

A picked file shows as a chip. To edit it, put the cursor at the end of the chip and type: the chip turns back into plain `@path` text and the picker reopens on it. Backspace still removes a whole chip.

### Permissions

By default, Fuigo asks for permission before executing shell commands or editing files. You can approve individually or toggle always-approve mode:

- Press `Ctrl+O` to toggle always-approve mode
- Use the `--yolo` flag at launch: `fuigo --yolo`
- Type `/always-approve` in the prompt to toggle the mode

---

## Key Concepts

### Sessions

Every conversation is a **session**. Sessions are automatically saved to `~/.fuigo/sessions/` and can be resumed later. Each session tracks the full conversation history, tool calls, file edits, and task state.

- Start a new session: `Ctrl+N` or `/new`
- Resume a previous session: `/resume` in the TUI, or `--resume <ID>` from the CLI
- Continue the most recent session: `fuigo -c`

### Scrollback

The scrollback is the main display area. It shows:

- **User prompts** -- your messages, rendered as sticky headers
- **Agent messages** -- Fuigo's responses with full markdown rendering and syntax highlighting
- **Thinking blocks** -- Fuigo's reasoning process (collapsible)
- **Tool calls** -- file edits (with inline diffs), command executions, search results, and more
- **Task lists** -- TODO items tracking progress

Collapse or expand the selected entry with the `Left`/`Right` arrow keys (or `h`/`l` and `e` in Vim mode). In Vim mode, press `y` to copy its content and `Y` to copy its metadata (for example, the command that ran). Press `Enter` to open it in the fullscreen viewer (in any mode).

### Tools

Fuigo has built-in tools for:

| Tool | Description |
|------|-------------|
| `read_file` / `search_replace` | Read and edit files with line-precise changes |
| `grep` | Regex search across your codebase (powered by ripgrep) |
| `list_dir` | List directory contents |
| `run_terminal_command` | Execute shell commands |
| `web_search` / `web_fetch` | Search the web and fetch URLs |
| `todo_write` | Create and manage task lists |
| `spawn_subagent` | Spawn parallel subagent sessions |
| `memory_search` | Search cross-session memory |

Tools can be extended with [MCP servers](05-configuration.md#mcp-servers) for integrations like GitHub, databases, and more.

### Slash Commands

Type `/` in the prompt to access commands. These provide quick actions without writing a full prompt:

```
/model grok-4.6                 # Switch model
/compact                          # Compress conversation history
/always-approve                   # Toggle always-approve mode
/new                              # Start a new session
```

See [Slash Commands](04-slash-commands.md) for the complete reference.

---

## Common Launch Options

```bash
# Launch the interactive TUI and submit an initial prompt as the first turn
fuigo "fix the failing auth test and run it"

# Initial prompt in a new git worktree. Use --worktree=<name> (with `=`) so the
# prompt isn't swallowed as the worktree name — `fuigo -w "refactor module X"`
# would treat "refactor module X" as the worktree label, not the prompt.
fuigo --worktree=feat "refactor module X"

# Base the worktree on a specific branch (e.g. main) instead of the current HEAD:
fuigo -w --ref main "implement feature from main"


# Start in a specific project directory
fuigo --cwd ~/projects/my-app

# Add project-specific rules
fuigo --rules "Always use TypeScript. Prefer functional components."

# Auto-approve all tool executions
fuigo --yolo

# Use a specific model
fuigo -m grok-4.6

# Resume a previous session
fuigo --resume <session-id>

# Continue the most recent session
fuigo -c

# Experimental scrollback-native render mode. Sticky: plain `fuigo` reopens in
# the mode last chosen via --minimal/--fullscreen (or /minimal//fullscreen).
fuigo --minimal

# Back to the standard fullscreen TUI (and make it sticky again)
fuigo --fullscreen

# Headless mode (for scripts)
fuigo -p "Explain this codebase"
```

---

## Headless Mode

Run Fuigo non-interactively for scripting, CI/CD, and automation:

```bash
fuigo -p "Your prompt here"
```

Output formats:

| Format | Flag | Description |
|--------|------|-------------|
| `plain` | (default) | Human-readable text |
| `json` | `--output-format json` | Single JSON object with `text`, `stopReason`, `sessionId`, and `requestId` |
| `streaming-json` | `--output-format streaming-json` | NDJSON event stream for real-time processing |

Example CI/CD usage:

```bash
fuigo -p "Review changes for bugs" --output-format json --yolo | jq -r '.text'
```

---

## Project Rules (AGENTS.md)

Add per-project instructions by creating an `AGENTS.md` file in your repository. Fuigo reads these files and injects their contents as a project-instructions message at the start of the conversation:

```
~/.fuigo/AGENTS.md           # Global rules (apply to all projects)
<repo-root>/AGENTS.md       # Repository-level rules
<cwd>/AGENTS.md             # Directory-level rules (highest priority)
```

Deeper files take precedence. Fuigo also reads `CLAUDE.md` files for compatibility.

---

## Where to Go Next

| Document | What You Will Learn |
|----------|-------------------|
| [Authentication](02-authentication.md) | Browser login, API keys, OIDC, external auth, device code flow |
| [Keyboard Shortcuts](03-keyboard-shortcuts.md) | Complete reference for all key bindings |
| [Slash Commands](04-slash-commands.md) | All available `/` commands |
| [Configuration](05-configuration.md) | config.toml, pager.toml, environment variables |
