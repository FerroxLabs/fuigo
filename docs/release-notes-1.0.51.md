# Fuigo 1.0.51 release notes

1.0.51 is 1.0.50 plus one fix.

## Fix

- **Subagent tool calls now carry the parent prompt's `originPromptId` in MCP `_meta`** (previously null), so ACP
  clients can bind them to the right turn. Every MCP `tools/call` already carried `_meta.promptId` and
  `originPromptId` (since 1.0.48), but a subagent's turn had no recorded origin, so its calls sent
  `originPromptId: null`. A client that ties a shared engine's tool calls to its own prompt could not attribute them.
  The subagent's turn now records the parent prompt as its origin.

## Verification

- **Release gate** on the release source: lint (fmt, clippy `-D warnings`, lint ratchet, cargo-deny) and the full
  workspace test suite with no network.
- **CI checks** were replayed on the release source.
- The fix has tests that fail without it and pass with it, in `fuigo-shell` and `fuigo-mcp`.
