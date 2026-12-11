# Fuigo 1.0.51 release notes

1.0.51 is 1.0.50 plus one fix for ACP clients and two dependency updates that close four security advisories.

## Fix

- **Subagent tool calls now carry the client prompt's `originPromptId` in MCP `_meta`** (previously null), so ACP
  clients can bind them to the right turn. Every MCP `tools/call` made inside a prompt already carried `_meta.promptId`
  and `originPromptId` (since 1.0.48), but a subagent's calls sent `originPromptId: null`. A client that ties a shared
  engine's tool calls to its own prompt could not attribute them.
  - The origin is now recorded when the work is asked for. This covers direct and nested subagents, and agents started by
    a workflow.
  - A finished subagent that is woken by a new message names the prompt that woke it, not the one that first started it.
  - Known limit: if a later prompt sends a message to a subagent that is still working, the calls in that running turn
    keep the `originPromptId` of the prompt that started the turn. If that turn ends before it takes the message in, the
    message runs as its own turn, and the calls in that turn still send `originPromptId: null`.
  - The new field names, `originPromptId` and `origin_prompt_id`, are on the list of Fuigo's own field names that the
    secret scrubber leaves unchanged in saved sessions.

## Security updates

Both are dependency updates with no change to Fuigo's own code.

- **`serde_json` 1.0.149 to 1.0.157**, the JSON parser Fuigo uses throughout:
  - **RUSTSEC-2026-0650** (denial of service): crafted JSON could bypass the parser's nesting limit of 128 and overflow
    the stack, which crashes the process.
  - **RUSTSEC-2026-0649**: reading a raw JSON value (`RawValue`) out of an already parsed map skipped validation, so
    untrusted data could place content that is not one valid JSON value into a larger document, for example to add or
    override a field.
  - **RUSTSEC-2026-0659** (undefined behaviour): reading JSON text into a map with `true`/`false` keys could produce an
    error message that is not valid UTF-8 when a key starts with a non-ASCII character. Fuigo's own code declares no
    such map.
- **`aws-smithy-json` 0.61.6 to 0.62.7**, the JSON code inside the AWS SDK:
  - **RUSTSEC-2026-0661** (CVE-2026-18140, denial of service): skipping an unknown field had no depth limit, so a small,
    deeply nested JSON message could exhaust the stack and abort the process. The advisory describes an attack on
    servers built with this library. Fuigo is not such a server: it includes the library through the AWS SDK that its
    S3 file support uses.
  - The fix needs a newer AWS SDK, so the SDK crates move together: `aws-config` 1.8.18, `aws-sdk-s3` 1.137.0,
    `aws-sdk-sso` 1.102.0, `aws-sdk-ssooidc` 1.104.0, `aws-sdk-sts` 1.107.0 and their support crates. `ryu` (1.0.23),
    `tokio-util` (0.7.20), `sha1` (0.11.0 added) and `md-5` (0.10.6 dropped) change with them.

## Verification

- **Release gate** on the release source: lint (fmt, clippy `-D warnings`, lint ratchet, cargo-deny), the full
  workspace test suite with no network, and the PTY suite.
- **CI checks** were replayed on the release source.
- The `originPromptId` fix has tests in `fuigo-shell`, `fuigo-mcp` and `fuigo-tools`. One reads the calls on the wire for
  direct, nested, woken and workflow subagents.
