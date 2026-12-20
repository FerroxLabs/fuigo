# Project Rules (AGENTS.md)

Project rules let you configure Fuigo per project or directory. By placing an AGENTS.md file in your repository, you can set coding conventions, build instructions, style guides, and any other instructions that Fuigo should follow when working in that codebase. Project rules load only in trusted folders (`--trust` or an interactive grant); `~/.fuigo/` rules always load.

---

## What Are Project Rules?

Project rules are Markdown files that Fuigo reads and adds to its context. Fuigo follows their content for every interaction in that tree.

This is the primary mechanism for teaching Fuigo about your project's conventions, so you need not restate them each session.

---

## Supported File Names

Fuigo checks for these filenames (in this order) within each directory:

- `Agents.md`
- `Claude.md`
- `CLAUDE.md`
- `CLAUDE.local.md`
- `AGENT.md`
- `AGENTS.md`

Fuigo loads every matching file in a directory, so a folder that contains both `AGENTS.md` and `CLAUDE.md` contributes both. On case-insensitive filesystems, names that resolve to the same file (such as `Agents.md` and `AGENTS.md`) are deduplicated and counted once. `Claude.md`, `CLAUDE.md`, and `CLAUDE.local.md` are supported for compatibility with Claude Code workflows. When Claude compatibility is enabled (the default), Fuigo also scans your home-level `~/.claude/` directory for these filenames and, at each directory level, checks `.claude/CLAUDE.md` and `.claude/CLAUDE.local.md` -- the locations Claude Code uses for project memory. With Cursor compatibility enabled, the home-level `~/.cursor/` directory is scanned the same way.

### Rules Directories

In addition to AGENTS.md files, Fuigo scans for `*.md` files (and `*.mdc` files in `.cursor/rules/`) in rules directories at each level (`<dir>`) from the repo root to the current working directory:

| Location | Notes |
|----------|-------|
| `<dir>/.fuigo/rules/` | Always scanned |
| `<dir>/.claude/rules/` | Claude compatibility (configurable) |
| `<dir>/.cursor/rules/` | Cursor compatibility (configurable) |

Fuigo also scans home-level rules, regardless of where it starts. These roots are already vendor-specific, so rules live directly under `rules/`:

| Location | Notes |
|----------|-------|
| `$FUIGO_HOME/rules/` (default `~/.fuigo/rules/`) | Always scanned; applies to all projects |
| `~/.claude/rules/` | Controlled by `compat.claude.rules` |
| `~/.cursor/rules/` | Controlled by `compat.cursor.rules` |

Home rules load first, in the table order, followed by project files from repo root to the current directory. Files are alphabetical within each rules directory. The vendor `rules` cells control both home and project rules independently of the corresponding `agents` cells. Claude's `agents` cell controls named files under `~/.claude/` and project `<dir>/.claude/CLAUDE*.md`; generic top-level names such as `Claude.md`, `CLAUDE.md`, and `CLAUDE.local.md` are project instruction files and load regardless of any `[compat.claude]` setting. See [Configuration](05-configuration.md#harness-compatibility).

---

## How Discovery Works

Fuigo scans for project rules in this order:

1. **Home rules**: `$FUIGO_HOME`, then enabled `~/.claude/` and `~/.cursor/` sources
2. **Repo rules**: If inside a git repo, every directory from the repo root down to the current working directory (inclusive)
3. **CWD-only**: If not inside a git repo, only the current working directory

### Example

Given this project structure:

```
~/projects/my-app/
  AGENTS.md              # "Use TypeScript. Follow ESLint rules."
  src/
    AGENTS.md            # "Prefer functional components."
    components/
      AGENTS.md          # "Use CSS modules for styling."
```

When Fuigo runs in `~/projects/my-app/src/components/`, it loads all three files. The instructions accumulate, so Fuigo sees all of them.

### Deeper Files Take Precedence

Fuigo orders the files from the repo root to the current working directory, so files in deeper directories appear later in its context and take precedence when instructions conflict. In the example above, if the root says "Use styled-components" but `components/AGENTS.md` says "Use CSS modules", the CSS modules instruction wins because it appears later.

### Auto-Loading Behavior

- Fuigo loads the files from the repo root to the current working directory automatically at session start.
- In a trusted folder, Fuigo also loads the instruction files of a subfolder when it first touches a file there (see Scoping Rules to Subdirectories). In an untrusted folder it loads nothing beyond the start-up set.

---

## What to Put in Project Rules

### Coding Conventions

```markdown
# Coding Standards

- Use TypeScript for all new code
- Prefer functional components with hooks over class components
- Use `const` by default; only use `let` when reassignment is needed
- Maximum line length: 100 characters
```

### Build and Test Instructions

```markdown
# Build & Test

- Run `npm test` before committing
- Use `npm run lint` to check code style
- Build with `npm run build` -- ensure no TypeScript errors
- Integration tests: `npm run test:e2e` (requires Docker)
```

### Style Guides

```markdown
# Style Guide

- Follow the Airbnb JavaScript Style Guide
- Use 2-space indentation
- Always use trailing commas in multi-line arrays/objects
- Prefer template literals over string concatenation
```

### PR and Commit Requirements

```markdown
# Version Control

- Write commit messages in conventional commits format
- Prefix branch names with `feature/`, `fix/`, or `chore/`
- All PRs require at least one approval before merge
- Squash-merge feature branches
```

### Architecture Notes

```markdown
# Architecture

- API routes go in `src/routes/` with one file per resource
- Business logic goes in `src/services/`
- Database queries go in `src/repositories/`
- Never import from `src/routes/` in `src/services/`
```

---

## Rule Frontmatter

A rule file may start with a frontmatter block that says how it applies:

| Frontmatter | How the rule applies |
|-------------|----------------------|
| none, or none of the keys below (`.md`) | Always loaded at session start (unchanged) |
| `alwaysApply: true` | Always loaded |
| `globs:` or `paths:` (a list, or a comma-separated string) | Held back from the first message; it applies when files matching the patterns are touched |
| `description:` only, in a `.md` file | Always loaded, as before |
| `description:` only, in a `.mdc` file | Not loaded. The first message lists the file's path and description, and Fuigo reads it with the Read tool when it is relevant |
| none of the keys, in a `.mdc` file | Manual: not loaded |

`paths:` is Claude Code's key and means the same as `globs:`. Frontmatter is never shown to the model as text.

Type `/generate-rule [--project|--user] [name]`, or run `fuigo generate-rule`, and Fuigo writes a rule file for you.

---

## Scoping Rules to Subdirectories

At session start Fuigo loads the AGENTS.md files and always-on rules from the repo root down to the directory you start it in. Instructions for the parts of a repo below that directory load when you work there.

In a trusted folder inside a git repo, when Fuigo reads or edits a file, it also loads the AGENTS.md files and rules between the repo root and that file's folder that it has not loaded yet. Each is sent once per session, as a reminder naming its path. In an untrusted folder, nothing is loaded this way.

- A rule with `globs:` or `paths:` loads when a file matching its patterns is touched (see Rule Frontmatter).
- A rule with only a `description:` in a `.mdc` file is listed by path and description when a file under it is touched, and Fuigo reads it when it is relevant.
- A file written after the session started (by you, an editor or Fuigo) is never loaded as an instruction. Fuigo names its path and leaves the content to be read on purpose. This also applies to a resumed session, a model switch and a folder trusted mid-session: only text that existed when the session began is loaded. A link made during the session, to a file or to a rules folder, counts as a new file. A fork or a subagent is judged by the start of the session it came from; one working in a new worktree, by when the worktree was made. In concise mode, which sends no reminders, the first message lists these files by path.
- If a loaded file changes, Fuigo is told its path and re-reads the file if it matters.

To give different instructions to different parts of a codebase, put an AGENTS.md in each part:

```
my-monorepo/
  AGENTS.md                    # Monorepo-wide rules (always loaded)
  packages/
    frontend/
      AGENTS.md                # "Use React. Prefer CSS modules."
    backend/
      AGENTS.md                # "Use Express. Follow REST conventions."
```

Started in `my-monorepo/`, Fuigo loads the root file, and the frontend file the first time it touches a file under `packages/frontend/`. Started in `my-monorepo/packages/frontend/`, it loads both at the start, and the frontend file takes precedence.

---

## Session Rules Flags

To add rules for a single session without editing files, pass `--rules` (alias `--append-system-prompt`):

```bash
fuigo --rules "Always use TypeScript. Prefer functional components."
```

Fuigo appends this text to the session's system prompt. Use it for session-specific customization.

To replace the system prompt entirely, pass `--system-prompt-override` (alias `--system-prompt`). Fuigo uses the text verbatim and skips both the default system prompt and `--rules`. (Text passed with `--rules`, by contrast, is wrapped in a `<human_rules>` block and appended to the default prompt.)

---

## File Size

Fuigo loads each project instruction file in full; there is no character cap and no truncation. Even so, keep instructions concise and focused. Shorter, specific rules are easier for Fuigo to follow than long ones, and every file you load consumes context.

---

## Gitignore Filtering

Files ignored by `.gitignore` are skipped during discovery. To keep personal overrides out of the shared repository, gitignore a recognized filename such as `CLAUDE.local.md`:

```gitignore
# .gitignore
CLAUDE.local.md
```

As top-level instruction files, Fuigo discovers only the recognized filenames listed under [Supported File Names](#supported-file-names) — not custom names such as `AGENTS.local.md` or `notes.md`. (Inside a rules directory such as `.fuigo/rules/`, every `*.md` file is loaded regardless of name.)

---

## The .fuigo/ Project Directory

Beyond AGENTS.md files, the `.fuigo/` directory in your project root can contain additional project-level configuration:

| Path | Purpose |
|------|---------|
| `.fuigo/config.toml` | Project-scoped MCP servers, plugins, and permission rules (other settings load only from `~/.fuigo/config.toml`) |
| `.fuigo/skills/` | Project-scoped skill definitions |
| `.fuigo/plugins/` | Project-scoped plugins |
| `.fuigo/agents/` | Project-scoped agent definitions |
| `.fuigo/hooks/` | Project-scoped lifecycle hooks |
| `.fuigo/lsp.json` | LSP server configuration |

These are all optional. See the respective guides for details on each.

---

## Inspecting Loaded Rules

Use `fuigo inspect` to see all loaded project instructions:

```bash
fuigo inspect
```

This shows each project instruction file it finds, with its path and approximate token count. Use it to confirm Fuigo picks up your rules.

---

## Best Practices

1. **Start with the root.** Put the most important, project-wide rules in the repo root AGENTS.md.

2. **Be specific.** "Use TypeScript" is better than "Use modern JavaScript". "Run `cargo fmt` before committing" is better than "Format your code".

3. **Keep it short.** Concise instructions are more likely to be followed than lengthy ones.

4. **Use subdirectory scoping for large repos.** Different parts of a monorepo may have different conventions. Use per-directory AGENTS.md to scope rules, and start Fuigo in the directory you are working on so that its rules load.

5. **Version control your rules.** Commit AGENTS.md to the repository so the whole team benefits. User-specific overrides belong in `~/.fuigo/` (global rules).

6. **Do not duplicate documentation.** AGENTS.md should contain actionable instructions, not a copy of your project's README. Link to external docs if needed.

7. **Review periodically.** As your project evolves, update your rules to match current conventions.
