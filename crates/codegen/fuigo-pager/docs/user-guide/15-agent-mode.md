# Agent mode (ACP) and IDE integration

Agent mode runs Fuigo as a long-lived server that clients talk to over [ACP](https://agentclientprotocol.com) (JSON-RPC). Use it from IDEs, SDKs, eval harnesses, and custom apps. For a one-shot prompt that prints and exits, use `fuigo -p` instead ([headless mode](14-headless-mode.md)).

---

## Automation and SDKs

For scripts, CI, evals, and agent servers, start with always-approve so tools run without interactive permission prompts. Deny rules and hooks still apply.

```bash
# stdio (local process / many SDKs)
fuigo agent --always-approve stdio

# WebSocket server
fuigo agent --always-approve serve --bind 127.0.0.1:2419 --secret <token>
```

You can also set always-approve per session on `session/new`:

```json
{
  "cwd": "/path/to/project",
  "mcpServers": [],
  "_meta": { "yoloMode": true }
}
```

Interactive TUI users typically leave the default ask mode (or use auto). See [Permissions and safety](22-permissions-and-safety.md).

---

## What is ACP?

The [Agent Client Protocol (ACP)](https://agentclientprotocol.com) defines how clients talk to coding agents over JSON-RPC. With Fuigo it covers:

- Sessions (create, load, resume)
- Prompts and streamed replies
- Tool call updates
- Reasoning / thought streams
- Permission prompts when the session is not always-approve

---

## stdio transport

### Bounded private jobs (development version)

For a host-owned job, launch a private process with explicit limits:

```bash
FUIGO_MAX_MODEL_CALLS=20 FUIGO_MAX_RUNTIME_SECS=300 \
  fuigo --max-turns 8 agent --no-leader stdio
```

The aggregate dispatch counter is shared across this process's sessions, model
switches, subagents and auxiliary model requests through the sampler. Failed
attempts consume admissions; retries do not refund them. `--max-turns` separately
limits primary turns, and a subagent can tighten but cannot raise its parent's
turn ceiling.

The monotonic wall deadline starts when the private agent initializes. Expiry
blocks new prompts and model dispatches and cancels resident sessions, including
their subagents and background commands, through normal cancellation. Cancellation
is asynchronous; allow a short cleanup grace after the deadline.

Both variables require positive integers. Unset means no corresponding aggregate
limit. Configured budgets force a private agent and reject explicit leader mode.
They last for the process lifetime, not across restarts: the host must authorize a
new job before starting another budgeted process. Do not treat these as dollar
caps, persistent accounting, or limits on embedding, image, and external-tool API
charges outside the model sampler. Those need separate host policy.

When a limit refuses a prompt or one of its model requests, the prompt fails with
the typed budget denial: `-32603`, `error_kind: "execution_incomplete"`,
`data.code: "execution_budget_denied"`, and a `data.rule` naming the limit, with
its `data.remedy` beside it. Match on `data.code` and `data.rule`, never on
`data.message`:

| `rule` | Limit | Refused when |
| --- | --- | --- |
| `execution_model_call_limit` | `FUIGO_MAX_MODEL_CALLS` | No model call is left for the request: the calls are spent, the one left is reserved for the execution's final answer, or a subagent has spent its share of its parent's calls |
| `execution_runtime_limit` | `FUIGO_MAX_RUNTIME_SECS` | The wall deadline has passed, for a new prompt or for a model request of a running one |

The same code also carries the token-budget rules
(`execution_token_budget_exhausted`, `execution_output_token_budget_exhausted`,
`execution_token_usage_unknown`). The `data` token figures (`total_token_limit`,
`total_tokens_used`, `output_token_limit`, `output_tokens_used`,
`unknown_usage`) are the refusing execution's token counters whatever the rule;
they are `null` and `0` when the agent refused the prompt before any execution
opened. A goal's execution keeps the call limit and deadline it opened with, so
under a goal the remedy is to clear the goal, not only to raise the variable.

Before 1.0.21 these refusals were not typed: a model request refused by either
limit failed as `error_kind: "api"` with "execution admission denied or could
not be persisted" (indistinguishable from the provider rejecting the request), a
prompt with no call left failed as `session_storage` ("Execution state could not
be made durable"), and a prompt after the deadline failed as `-32602`
`invalid_request` ("execution budget: wall deadline exhausted"). Reaching
`FUIGO_MAX_MODEL_CALLS` inside a turn ends that turn with its final answer and a
partial execution receipt (`partial: true`, `reason`, ...); since 1.0.21 that
error also carries `code: "execution_budget_denied"` and the limit's `rule`, and
a model that calls a tool in that final slot ends the turn with the same denial
instead of `Tool call rejected during finalization`. A model request in flight
when the deadline passes is cut short (its timeout ends at the deadline, and the
agent cancels resident sessions); that prompt now fails with the
`execution_runtime_limit` denial instead of ending `cancelled`. The same holds
for a prompt's turn that a subscription login outlasting the time left
("execution deadline exhausted during subscription authentication") or the
deadline falling between admission and sending ("execution deadline exhausted
before transport") ends: once the deadline has passed, the prompt fails with the
`execution_runtime_limit` denial. One refusal is not typed yet and still fails as
`api`: a `/btw` side question refused by the agent process's own counter or clock
rather than by its execution (rare: the execution refuses first).

stdio is the common local integration path. The agent speaks JSON-RPC on stdin and stdout:

```bash
fuigo agent --always-approve stdio
```

Typical clients: IDE extensions (Zed, Neovim, Emacs, and the native [VS Code extension](29-vscode-extension.md)), custom tools, and ACP SDKs.

### Options

Agent options apply to every transport (`stdio`, `serve`, `headless`, `leader`). They go after `agent` and before the mode name. Mode-specific flags go after the mode (for example `serve --bind`).

```bash
fuigo agent --always-approve --model grok-4.6 stdio
fuigo agent --always-approve serve --bind 127.0.0.1:2419 --secret <token>
```

| Flag | Description |
| ---- | ----------- |
| `-m, --model <MODEL>` | Model ID (for example `grok-4.6`). |
| `--always-approve` | Run without interactive tool-permission prompts. Alias: `--yolo`. |
| `--reauth` | Authenticate before the agent starts. |
| `--agent-profile <PATH>` | Load an agent profile from a file. |
| `--leader` / `--no-leader` | Connect to a shared leader process, or force a local agent. When a non-`off` sandbox profile is requested, leader mode is refused so tools stay in-process (see [Sandbox Mode](18-sandbox.md)). |

---

## Server mode

```bash
fuigo agent --always-approve serve --bind 127.0.0.1:2419 --secret <token>
```

Clients connect over WebSocket and authenticate with the secret token. If you omit `--secret`, the agent prints a generated token at startup, or set `FUIGO_AGENT_SECRET`. The process keeps state across client reconnects. Permissions match other entry points; see [Permissions and safety](22-permissions-and-safety.md).

This is a server you run yourself — Fuigo's hosted cloud sandboxes do not run `fuigo agent serve`.

---

## WebSocket relay

To reach the agent over the internet, connect the agent to a relay and point browsers at the same relay:

```bash
fuigo agent --always-approve headless --fuigo-ws-url wss://your-relay.example.com/ws
```

### Relays FluxRouter does not operate need your opt-in

A relay connected to the agent (`agent headless`, `agent leader`) drives it exactly like a local client: it can read
any file the agent can read (including `~/.fuigo/auth.json`), run commands in terminals, add MCP servers and plugins, and
change your configuration. FluxRouter's own relay needs nothing. For any other relay (for example one you host
yourself), Fuigo does not connect until you opt in to that relay's origin (`https://host[:port]`; a `wss://` URL counts
as `https://`), in your **user** config file:

```toml
# ~/.fuigo/config.toml
[relay]
trusted_origins = ["https://your-relay.example.com"]
```

or in the environment of the processes you start: `FUIGO_TRUSTED_RELAY_ORIGINS=https://your-relay.example.com`
(several origins separated by commas or spaces). A project's `.fuigo/config.toml`, `FUIGO_CONFIG`, and managed or remote
settings cannot opt in, and moving the relay to another origin needs a new opt-in. Without it, `agent headless` exits
with an error that names the origin and what to set, and a leader keeps serving local clients but starts no relay
connection (the same message is written to its log and stderr); nothing at all is sent to the relay. A leader that is
already running picks up an opt-in added to the config file when the next headless client attaches; an environment
variable reaches only processes started after it is set. Opt in only to relays you control: a relay you opted in to
can also change your config file, including this list.

---

## ACP protocol basics

Communication follows the JSON-RPC 2.0 format. A typical session lifecycle:

1. **Initialize** -- client sends `initialize` with capabilities
2. **Create session** -- client sends `session/new` with working directory
3. **Send prompts** -- client sends `session/prompt` with user messages
4. **Receive updates** -- agent sends `session/update` notifications with streamed content
5. **Handle permissions** -- agent may request tool execution approval (or allow or deny based on permission mode)

Fuigo treats an interrupted text answer as incomplete.

### Errors

A failed request gets a JSON-RPC error reply. `code` is the error class and `message` is usually only the class name (for example `Internal error`), so never show `message` on its own. The detail is in `data`.

Every error reply the agent itself produces carries `data` as an object. The exceptions are rejections the protocol layer makes before any agent code runs; they are listed in the notes on the class below, and they are the only replies this table does not describe:

| `data` field  | Present                         | Meaning                                                                                  |
| ------------- | ------------------------------- | ---------------------------------------------------------------------------------------- |
| `message`     | always, in an agent-built reply | What went wrong, in words. Show this to the user.                                        |
| `error_kind`  | always, in an agent-built reply | Stable machine tag for the failure (see below).                                          |
| `http_status` | on existing status-bearing error classes | Legacy upstream status; deliberately absent on `-32003` (429). |
| `upstream` | on terminal sampling failures | Typed upstream facts, independent of the display message (frozen format below). |
| `subscription_route_closed` | only on `chatgpt_route_closed` | `true` when OpenAI explicitly rejects this sign-in method. Offer another model instead of repeating login. |
| `subscription_provider` | together with `subscription_route_closed` | `"chatgpt"` identifies the affected subscription. |
| `promptUsage` | when usage was recorded         | Tokens and spend the failed prompt still consumed.                                       |
| `code`        | on some failures                | A finer machine code a client can match on, for example `local_workspace_chat_only` or `FS_DISK_QUOTA_EXCEEDED`. |

The frozen `upstream` object has `http_status` (an integer HTTP status when known), `type` and `state` (optional values from a fixed vocabulary of Flux codes, supported provider error types, and exact LiteLLM exception names). Absent fields are omitted; a failure with no upstream facts carries `{}`. For example a Flux free-tier cap yields `{"http_status":429,"type":"rate_limit_exceeded","state":"free_cap_reached","codes":["free_cap_reached","rate_limit_exceeded"]}`. The same object is carried as `upstream` on `_fuigo` RetryState `retrying`, `exhausted`, and `failed` notices. Consumers should classify these fields independently of the capped human message. LiteLLM-wrapped and double-encoded error envelopes retain these facts even when the code word falls beyond the message cap. This is additive: JSON-RPC codes, `data.message`, and the legacy top-level `data.http_status` retain their meanings.

Additional frozen `upstream` fields:

- `code`: first slug in `error.error`, `error.provider_specific_fields.error` (string, or its `state` then `type`), then a non-numeric `error.code`.
- `codes`: all slug codes in body extraction order (`state`, `error`, non-numeric `code`, `type`, provider error string, nested `state`, `type`, `error`), without duplicates. This retains a terminal code even when `code` names a transient condition.
- `hold_reason`: the slug in `X-Flux-Hold-Reason`.
- `limit`: the first slug in `error.limit`, `error.provider_specific_fields.limit`, then its nested `error.limit`.
- `retry_after_s`: integer seconds in 0..=7200, from an integer `Retry-After` header, then `error.retry_after`, provider-specific `retry_after`, then its nested error's `retry_after`. JSON booleans, strings, fractions, negative and out-of-range values are omitted. This wire value is independent of the engine's capped internal retry timing.
- `resets_at`: `error.resets_at` or provider-specific `resets_at`, when it is a UTC string shaped `YYYY-MM-DDTHH:MM:SSZ`.

Set `clientCapabilities._meta["fuigo/overCapData"]` to `true` on `initialize` to receive hold details on sampling and summary errors. The response header appears in `data.response_headers["x-flux-hold-reason"]`. The object `data.body.provider_specific_fields` can contain `code` and `resets_at`. For HTTP 403 and 429 it can also contain `reason`, `retry_after_seconds` and `available_at`. Missing details are omitted.

For these two, the provider's nested fields take precedence over flat fields. A recognized Flux `error.code` can supply a missing provider code. Unknown reasons keep their original wording. Numbers stay numbers. Fuigo removes control characters from strings and drops empty strings, strings over 128 characters and other JSON types. These details do not change Fuigo's retry timing.

The refusal classifier applies terminal status (401/402/403), terminal codes, and terminal text before transient hints. STOP and PAUSE both end the prompt without further model dispatches. A bare 401 classified as `keyRefused` may refresh a session token once and resubmit once; every refusal of that resubmit ends the prompt. Static keys, 403s, and budget/key-access refusals do not enter this exception. A new user prompt starts a fresh attempt. Auth errors retain their actual status in `upstream`; the legacy top-level status and JSON-RPC code conventions are preserved.

Unknown-429 PAUSE and terminal-text handling apply only when the request host is `fluxrouter.ai`, a subdomain, or the configured Flux base URL host; other hosts retain their existing 429 retry/backoff behavior (including Retry-After), with terminal handling limited to 401/402/403 and explicit final codes.

Unknown upstream state, type, and code values are reported as `"other"` on the wire and in saved sessions.

Some failures add more structured fields next to these, for example the execution receipt (`partial`, `reason`, `pending_tool_calls`, ...) when a budgeted execution ends early.

`error_kind` values for a failed model request: `empty_response` (the model returned no visible output, for example reasoning only), `idle_timeout` (the model stopped streaming), `http` (transport failure), `api` (the provider rejected the request), `auth`, `rate_limited`, `serialization`, `max_tokens_truncation`, `doom_loop_detected`, and `cancelled` (the request was cancelled before it produced a result).

The model error kinds `chatgpt_route_closed` and `chatgpt_sign_in_refused` keep the HTTP status in `data.upstream.http_status` when known. A 401 or 403 before the new credential's first successful model response can produce `chatgpt_sign_in_refused`. It carries neither subscription field. Fuigo keeps the credential and leaves the model choice to the user.

`error_kind` values for failures inside the agent:

| `error_kind`           | Meaning                                                                                          |
| ---------------------- | ------------------------------------------------------------------------------------------------ |
| `session_unavailable`  | The agent could not hand the request to its session or to the peer, or it never answered.      |
| `invalid_request`      | The request itself is wrong: bad or missing parameters, an unknown session or method, an unsupported operation. |
| `not_found`            | The named resource, for example a session, does not exist.                                       |
| `session_storage`      | Reading or writing the session's files failed (session directory, history, durable execution state). |
| `compaction`           | Context compaction failed.                                                                       |
| `busy`                 | The leader's queue to the agent is full, so the request was not processed (`-32003`).            |
| `execution_incomplete` | A budgeted execution (a workflow child, a goal) stopped before its work finished.                |
| `model_switch_ask`     | A `PreModelSwitch` hook asks a person to confirm a `session/set_model` switch (see below).      |
| `internal`             | Any other failure inside the agent.                                                              |

New values can be added in later releases, so treat an unknown `error_kind` as a generic failure.

**Models still loading.** `session/new` does not wait for the model lists, so on a first start it may name only some
models. Each `_fuigo/models/update` carries the current list as more models arrive. A `session/set_model` (or the
`model` config option) for a model not listed yet waits up to 10 seconds. It can succeed as soon as the model
appears, even while other providers are loading. If the list fails or takes longer, the `-32602` error's
`data.message` says the model list could not be loaded. Try again. Closing the session, the client leaving, or a
later model change ends the wait with `-32800`. A `session/prompt` sent meanwhile waits too and runs on the picked
model. If the change is refused, the previous model and any existing block stay in effect. `session/cancel` ends
the prompt, not the model change.

**Pinned models.** A nonempty `_meta.modelId` on `session/new` pins the session to that model, including after
`session/load` or `session/resume`. Creating the session can succeed while the model is unavailable. Before refusing
`session/prompt`, the agent sends one `model_auto_switched` update. An empty `new_model_id` means the session is
blocked and no switch took place. The update names the requested model in `previous_model_id` and explains why in
`reason`.

| Prompt error | `data.code` | What to do |
|---|---|---|
| `-32600` | `model_unavailable` | The model is missing or disallowed. Choose another with `session/set_model` or retry when available. |
| `-32603` | `model_list_unavailable` | The list failed to load or timed out. Retry the prompt to check the list again. |

A refused prompt makes no model calls and adds no message to the session history. You can resend it in the same session.

A loaded or resumed session keeps its saved model in the same way, pinned or not. So does an open session whose model
leaves the list. Fuigo never moves either one to another model: the prompt is refused until the model returns or you
choose another.

While a choice is pending, `models.currentModelId` names the current model and `_meta["fuigo/pendingModel"]` names the
requested one. When the choice succeeds, a `model_changed` update arrives before a waiting prompt runs. In a new
session, unpinned defaults from the leader, `-m`, `FUIGO_DEFAULT_MODEL` or `[models] default` can still fall back to
another model.
A `model_auto_switched` update with a nonempty `new_model_id` names the replacement.

If only a particular effort level of another model sends the requested name, the agent selects that model and effort.
`currentModelId` names the parent model. Requests and the `_meta.model` of a `session/set_model` response carry the
variant's own ID.

Side questions, recaps, suggestions and compaction asked for meanwhile wait as a prompt does, and a blocked session
refuses them with `model_unavailable`. A model set for a subagent
waits for the lists too. If the model is unavailable, the subagent stops before making a request and the parent
receives an error naming the model. When only the agent's own file names it, the subagent runs on the parent's model and
a `model_auto_switched` update on the subagent's session says so.

The answer to a successful `session/set_model` has the model id the provider requests carry in `_meta.model`. The
`fuigo/models/update` notification belongs to no session: its `availableModels` are for every session, and its
`currentModelId` is the process default for new sessions, never a session's model. A session's own model is
`currentModelId` in the `session/new`, `session/load` and `session/resume` results and `_meta.model` in the
`session/set_model` answer, and its `model_changed` and `model_auto_switched` updates report each later change.

**Model switch hooks.** A `PreModelSwitch` hook can refuse `session/set_model`. A `deny` returns `-32600` with
`error_kind: "invalid_request"` and the hook's reason; the session keeps its model. An `ask` returns `-32600` with
`error_kind: "model_switch_ask"`, `data.reason` and `data.confirmToken`. A client that shows the reason to a person and
gets a yes resends the same request with `_meta` `"fuigo/modelSwitchConfirm": "<confirmToken>"`. The token is single
use, bound to the session and the target model, and expires after 5 minutes; the hooks run again, so a `deny` still
wins. A client that cannot ask treats `ask` as a refusal. The optional `_meta` `"fuigo/modelSwitchSource"`
(`"command"` or `"picker"`; anything else is `"sdk"`) is only a label passed to the hook as `source`.

`busy` comes from the leader, not the agent. When its queue to the agent holds 4096 messages, a new request gets `-32003` with `message` `Rate limited` and `data` `{"error_kind": "busy", "message": "The agent has too many queued messages. Retry shortly."}` (one such reply per request in a batch), and the request is not processed. It is safe to retry after a short backoff; no retry-after value is sent. Responses to the agent's own requests, `session/cancel`, `$/cancel_request`, `fuigo/subagent/cancel`, `fuigo/btw/cancel` (as notifications or as requests with an id) and mode changes still pass; mode changes keep their order and are never merged, and an identical cancel notification is queued only once while one waits. The agent does not accept JSON-RPC batches (send each message on its own, cancels included); over the cap the leader still answers the requests in a batch with `busy` replies. Past four times the cap only cancels pass, from a reserve of one more cap of them; once the reserve is full, further cancels are dropped (a request gets `busy`) until the agent catches up.

`code` stays the JSON-RPC class: `-32603` internal error, `-32000` authentication required, `-32602` invalid params, `-32600` invalid request, `-32601` method not found, `-32002` resource not found, `-32003` rate limited, `-32800` request cancelled.

Four notes on the class:

- A `fuigo/*` extension method this build does not implement answers `-32601` with the object above, naming the method in `data.message` exactly as you sent it, `_` prefix included (`unknown ACP extension method: _fuigo/skills/whatever`), so you can match it against your own request string. Before 1.0.18 the name came back without the `_`. Two kinds of request are rejected by the protocol layer before the agent sees them, and both still come back as `-32601 Method not found` with no `data`, because no part of the agent runs: an unknown top-level JSON-RPC method, one that is not an extension call, and `session/cancel` -- a notification-only method -- sent as a request instead of as a notification. Sent the way the protocol specifies, as a notification, `session/cancel` cancels the turn normally.
- Since 1.0.18 a failure to serialize the agent's OWN data answers `-32603` (`internal`) where it used to answer `-32602` (`invalid params`). The parameters the client sent were fine; the fault was inside the agent, so the class now says so. Five replies changed class, in two files: the agent's tool input while a prompt is running (`fuigo-shell` `session/acp_session_impl/tool_calls.rs`, two sites) and the `fuigo/commands/list` response (`fuigo-shell` `extensions/session_admin.rs`, three sites). Nothing the client sends can reach them; a malformed request still answers `-32602`.
- Since 1.0.18 a failed `authenticate` puts its reason in `data.message` and leaves `message` as the class name `Authentication required`. Before 1.0.18 the reply carried no `data` at all and `message` held the reason (`bad credentials`, `Authentication cancelled`), so a client that renders only object-shaped `data` showed the user nothing on a failed login. The class and the code (`-32000`) are unchanged. Every embedding client calls `authenticate` on connect, so a client that reads only `message` sees the class name where it used to see the reason: read `data.message`.
- Malformed parameters on a **core** ACP method are rejected by the protocol layer while the request is still being decoded, before any agent code runs, so they do not follow the table above: the reply is `-32602 Invalid params` with `data` as a **bare string** -- the deserializer's own complaint, for example `unknown variant`. Measured on 1.0.18 this covers `initialize`, `session/prompt`, `session/new`, `session/load`, `session/set_mode`, `session/set_model` and `authenticate` -- `initialize` included, which is the first request every client sends; 1.0.17 answers identically, so nothing changed here. It matters because it is the one `data` shape a live client can provoke by accident: a content-block shape your ACP client version sends and this build's schema does not accept lands here, and a client that renders only object `data` shows the user `Invalid params` and nothing else. Read `data` as a string when it is one, and fall back to `message` when it is neither a string nor an object. A code fix (decoding requests through a wrapper that re-shapes the rejection) is planned for 1.0.19.

`session/set_mode` accepts exactly four mode ids: `default`, `plan`, `ask` and `browser_use` (case-sensitive). Any other id is refused with `-32602` and `data.error_kind = "invalid_request"`, and the session is left as it was. `session/new`, `session/load` and `session/resume` advertise the same four ids in `modes.availableModes`, with `modes.currentModeId` set to the mode the session is in. Since 1.0.36 `browser_use` is reported as `browser_use`. It adds browsing instructions to the session's own prompt while it is on. Picking `default`, `ask` or `plan` turns it off, and the prompt is exactly as before. Browser mode lasts for the running session; a reloaded session starts in its normal mode (its history replay still shows the earlier switch to Browser). Leaving Plan returns to Browser only if Plan was entered by the agent or the prompt, not by picking Plan. It never changes approvals.

A prompt that failed on an empty model response:

```json
{
  "jsonrpc": "2.0",
  "id": 3,
  "error": {
    "code": -32603,
    "message": "Internal error",
    "data": {
      "message": "empty response from model (reasoning_only)",
      "error_kind": "empty_response"
    }
  }
}
```

#### Token-budget denials (`data.code: "execution_budget_denied"`)

When an execution has a token budget (a goal's `--budget`, or a workflow child's output grant), the
agent checks it before every model request. A refused request fails the prompt with `-32603`,
`error_kind: "execution_incomplete"`, and `data.code: "execution_budget_denied"`. Match on
`data.code`: the class, the kind and the message may be reworded, but the code will not. The reply
carries the denial as data:

| `data` field | Meaning |
| --- | --- |
| `code` | Always `execution_budget_denied` |
| `rule` | Which limit refused it (table below). Stable identifier, never localized |
| `remedy` | What to change so the request is admitted |
| `total_token_limit`, `total_tokens_used` | The total-token budget and what was spent (`null` limit when none is set) |
| `output_token_limit`, `output_tokens_used` | The output-token budget and what was spent |
| `unknown_usage` | `true` when an earlier request reported no token usage |

| `rule` | Meaning |
| --- | --- |
| `execution_token_budget_exhausted` | The total-token budget is spent |
| `execution_output_token_budget_exhausted` | The output-token budget is spent |
| `execution_token_usage_unknown` | A token budget is set, but an earlier request reported no usage. The guard cannot tell how much is left, so it fails closed and refuses |
| `execution_model_call_limit` | `FUIGO_MAX_MODEL_CALLS` has no model call left for the request (see "Bounded private jobs") |
| `execution_runtime_limit` | `FUIGO_MAX_RUNTIME_SECS` has passed (see "Bounded private jobs") |

New rules may be added; a reply with `code: "execution_budget_denied"` and an unknown `rule` is still
a budget denial. `fuigo -p` (headless mode) turns this reply into exit code `3` and the same
denial record as a permission denial; see the headless guide, "Blocked by a Permission".

Before 1.0.18 most of these failures sent `data` as a bare string. A client that also talks to older agents should read `data.message` when `data` is an object and show `data` itself when it is a string.

### Architecture

```
+------------------------------------------+
|           ACP Client                     |
|  (IDE, Editor, Custom Application)       |
+-------------------+----------------------+
                    | JSON-RPC over stdio
+-------------------v----------------------+
|           fuigo agent stdio               |
|                                          |
|  +---------+  +---------+  +---------+   |
|  | Session |  |  Tools  |  |   MCP   |   |
|  | Manager |  | Registry|  | Servers |   |
|  +---------+  +---------+  +---------+   |
+------------------------------------------+
```

---

## Streaming updates

ACP streams structured events. Each `session/update` notification carries a `sessionUpdate` field that identifies the update type:

| `sessionUpdate` value | Description                                            |
| --------------------- | ----------------------------------------------------- |
| `agent_message_chunk` | A chunk of the agent's response text.                 |
| `agent_thought_chunk` | A chunk of the agent's internal reasoning.            |
| `tool_call`           | A new tool invocation (title, kind, status, input).   |
| `tool_call_update`    | A status or result update for an in-flight tool call. |
| `plan`                | The agent's execution plan.                           |

Each update names its type, so a client can render distinct panels for reasoning, tool calls, and response text.

**Retry progress.** While a model request is being retried, and once when it finally fails, the agent also sends a live-only `agent_thought_chunk` such as `Retrying the model (1/3): empty response from model (reasoning_only)`, `The model request failed after 3 attempts: ...` when a retry budget ran out, or `The model request failed: ...` for a terminal failure with no budget behind it. (A failure that is not the model's - running out of disk while saving the session - names its own subject instead.) Clients that render only the standard updates therefore show progress in their thinking area instead of silence, and the text never becomes part of the answer: retry progress is never sent as `agent_message_chunk`. It arrives in order with the rest of the stream, after any answer text generated before the retry, and opens its own paragraph when it follows streamed reasoning. The chunk's `_meta["fuigo/retryStatus"]` holds the structured retry state (the same object as the `retry_state` session notification). A client that already renders `fuigo/session_notification` retry state should skip chunks carrying that key. These chunks are never persisted, so they do not replay on `session/load`.

An empty reply can be resent twice, 2 s apart. The configured retry budget can lower the attempt count shown in the progress line, and the exhaustion line names the attempts made. A reply with only reasoning can use the separate think-only budget described in the configuration reference.

If a stream shows answer text or tool fragments and then cuts off or ends with an empty reply, every further request for that answer uses the shared allowance of up to two resends. If the provider forbids retrying or reports that the model is unavailable, the host receives the failure without a retry notification. When the last attempt stalls, the host receives a terminal idle-timeout error and keeps the partial answer from that attempt visible.

---

## Extension methods

Beyond the base ACP protocol, Fuigo defines extension methods under the `fuigo/` prefix for Ferrox Labs-specific functionality. These cover:

| Category                   | Prefix               | Examples                                         |
| -------------------------- | -------------------- | ------------------------------------------------ |
| **Filesystem**             | `fuigo/fs/*`          | `list`, `exists`, `read_file`, `write_file`      |
| **Git**                    | `fuigo/git/*`         | `status`, `stage`, `commit`, `diffs`, `discard`  |
| **Git Worktree**           | `fuigo/git/worktree/*`| `create`, `remove`, `apply`, `list`, `gc`        |
| **Search**                 | `fuigo/search/*`      | `fuzzy/open`, `fuzzy/change`, `content`          |
| **Terminal**               | `fuigo/terminal/*`    | `create`, `kill`, `output`, `wait_for_exit`      |
| **Session Management**     | `fuigo/session/*`     | `fork`, `resolve_local_for_worktree_resume`      |
| **Conversation & History** | `fuigo/*`             | `prompt_history`, `rewind/*`, `compact_conversation` |
| **Authentication**         | `fuigo/auth/*`        | `get_url`, `submit_code`                         |
| **Feedback & Telemetry**   | `fuigo/*`             | `feedback`, `telemetry/*`                        |

The tables here show representative methods in each category. The `fuigo/*` set is Ferrox Labs-specific and may expand across releases, so treat it as non-exhaustive and discover the available methods from the agent's `initialize` response.

### Notifications (agent to client)

The agent sends push notifications to clients for real-time updates:

| Notification               | Description                          |
| -------------------------- | ------------------------------------ |
| `fuigo/search/fuzzy/status` | Fuzzy search results update          |
| `fuigo/git/worktree/status` | Worktree creation progress           |
| `fuigo/fs_notify`           | Filesystem change notification       |
| `fuigo/fs/index`            | Full file index update               |
| `fuigo/fs/index/delta`      | Incremental file index update        |
| `fuigo/session_notification`| Session-specific updates (diff review, retry state, auto-compact) |
| `fuigo/session/update`      | Session update (tool calls, content) |

---

## Session `_meta` options

Optional fields on `session/new`:

| Field | Description |
| ----- | ----------- |
| `rules` | Extra rules appended to the system prompt. |
| `systemPromptOverride` | Replacement system prompt. |
| `agentProfile` | Agent profile name or JSON object. |
| `yoloMode` | When `true`, always-approve for this session. |
| `autoMode` | When `true`, auto permission mode for this session. Superseded when always-approve is already on. |

```json
{
  "cwd": "/path/to/project",
  "mcpServers": [],
  "_meta": { "yoloMode": true }
}
```

## Initialize `_meta`: `fuigo/postTurnDisplay`

After a turn Fuigo can make two extra model calls for display only: a one-line summary of the turn, and, early in a
session, a better session title. Each sends the whole conversation to the model. They run only while a client that
displays them is attached. If your host shows them, ask for them:

```json
{ "method": "initialize", "params": { "protocolVersion": 1, "_meta": { "fuigo/postTurnDisplay": true } } }
```

Without it, or with `false`, neither call is made or billed. Before 1.0.58 a host that did not mention the capability got
both. `FUIGO_TURN_SUMMARY`, `FUIGO_TITLE_REFRESH`, the
matching `[features]` keys and a requirements pin still decide on their own, on or off, whatever the client declares. A
session with `startupHints.nonInteractive` never makes these calls. When several clients share a session, one that
declares it is enough.

## A call that was not run: `fuigo/notRun`

If an answer ends unexpectedly or reaches the provider's output limit, Fuigo skips the last tool call even if it looks complete.
Earlier calls can still run, and the model can retry the skipped step in smaller parts. The client gets the usual `tool_call`,
then a `tool_call_update` with status `failed` and a text that explains it, marked for programs:

```json
{ "_meta": { "fuigo/notRun": "answer_cut" }, "locations": [{ "path": "/work/notes.md" }] }
```

`locations` names the file if the call did so before the cut; otherwise it is missing. When too many answers in a row
are cut, the turn ends with a prompt error whose `data` holds the same `"fuigo/notRun": "answer_cut"`.

## Client capability: `fuigo/partialCost`

A model call can be cut. It counts as cut from the moment its request is sent until its usage is recorded, so a call that
is cancelled, times out or loses its connection is cut even if no response had begun, and so is one that ended without a
usage report. A retry may have succeeded since. A request the provider refused with an HTTP error status, or that could
not connect, is not cut. The provider may have charged for a cut call, so the turn may have cost more than Fuigo can
count. A call whose reply reported its usage but was not accepted (it was empty, ran out of output tokens before an
answer, or was cancelled before it was recorded) is marked the same way, with that usage counted. So is the call of a
`prompt` hook that timed out or broke off.

A client that can show such an amount says so on `initialize`:

```json
{
  "clientCapabilities": { "_meta": { "fuigo/partialCost": true } }
}
```

Usage objects that include a cut call (`_meta.usage` of a prompt result, `data.promptUsage` of a prompt error, `usage`
of the live `turn_completed` update and of `fuigo/session/usage`) then have `usageIsIncomplete: true` and
`costIsPartial: true`, with the tokens and the `costUsdTicks` that are known. `modelUsage` rows are marked the same way.
An interim cost stays marked as partial even if a retry succeeds.
A missing `costUsdTicks` means the cost is unknown, not zero. When the count is incomplete for another reason as well,
such as a subagent still running, no cost is sent.

Anything but `true` counts as no, and usage then leaves cut calls out without a mark, as in earlier versions. Behind a
leader each client gets the form it asked for. Stored sessions keep the form without cut calls, so a replayed
`turn_completed` has it too.

## Initialize `_meta`: `fuigo/permissionPrompts`

Fuigo sends `session/request_permission` to clients it recognises (its own TUI, web, desktop and IDE extensions). Any
other client is treated as unattended. Since 1.0.47 one ask reaches every mode, always-approve included: a command that
would delete or overwrite an existing file outside the workspace, when the user did not name that path (see
[Changes outside the workspace](22-permissions-and-safety.md#changes-outside-the-workspace)). In always-approve an
unrecognised client gets a refusal for it, because Fuigo cannot tell whether anyone is there to answer. In Default and
Auto it gets the prompt as it gets every other prompt.

A client that does answer permission requests can say so at `initialize`, and then gets these asks in always-approve
too:

```json
{
  "protocolVersion": 1,
  "clientCapabilities": { "_meta": { "fuigo/permissionPrompts": true } }
}
```

The flag is also accepted as a top-level `_meta` field of `initialize`. It is read from `initialize` only (never from
session `_meta` or repository content), and it changes nothing else: the client type and every other prompt stay as
they were.

## Prompt scope: `fuigo/promptScope`

A client that keeps one `fuigo agent stdio` process for several prompts has to know which prompt each frame belongs to,
including frames from work that outlives its prompt (a background command, a monitor, a subagent, the turn a finished
task wakes). Fuigo labels every frame with two `_meta` keys:

| Key | Value |
| --- | --- |
| `promptId` | The turn that produced the frame: the client's prompt id, or the id of an internal turn (for example `notifications-...` when a finished background task wakes the agent). |
| `originPromptId` | The client prompt at the root of the work. A client prompt is its own root. An internal turn names the client prompt whose work woke it. |

- **Send an id.** Put a fresh `_meta.promptId` on every `session/prompt`. Fuigo adopts it (a prompt without one gets a
  generated id).
- **Every agent-to-client frame carries both keys:** `session/update`, `fuigo/session_notification` and every other
  `fuigo/*` notification, `session/request_permission`, `fs/*`, `terminal/*` and every extension request. Keys a frame
  already had are kept.
- **Bound when the work starts, never relabelled.** A command that P1 put in the background and that prints, asks for
  permission or finishes while P2 runs is still labelled P1. Subagents carry the prompt that spawned them. Nothing is
  labelled with "the prompt running now".
- **Session-level frames carry `null`, never nothing.** A frame no prompt caused has `"promptId": null,
  "originPromptId": null`, so "session-level" is different from "missing". They include: `available_commands_update` and
  `current_mode_update`, MCP server status and tool-list changes, `models_updated`, model and config answers to your own
  requests, session titles and info, file-watcher notices, LSP and scheduler notices, prompt-queue changes, interjection
  echoes, peer messages, the disk-full notice, folder-trust prompts, the `unparked` marker, and terminals you open with
  `_fuigo/terminal`. `session/load` replay frames keep the pair they were stored with, or carry `null` when none was stored. A frame is never labelled with a
  prompt that did not cause it.
- **Turn boundaries.** Before the first update of a prompt, `fuigo/session_notification` sends
  `{"sessionUpdate": "turn_started", "prompt_id": P, "origin_prompt_id": ...}`. `turn_completed` carries the turn's pair
  and `_meta.background`: the number of background tasks, subagents and queued wake-up turns still live at the end
  (left out when it cannot be counted without waiting). A process is quiet when it is present and `0`.
- **MCP calls.** Every outgoing MCP `tools/call` carries `params._meta.promptId` and `params._meta.originPromptId` of the
  work that made the call.
- **Capability.** The `initialize` answer carries `agentCapabilities._meta["fuigo/promptScope"]: 1` only in a build where
  all of the above holds. A client that does not see the key must not reuse the process for another prompt.

A client that ignores `_meta` sees no change: only the two keys are added, and nothing else in a frame moves.

---

## ACP SDKs

Official SDK libraries are available for multiple languages:

| Language   | Package                                                                                  |
| ---------- | ---------------------------------------------------------------------------------------- |
| TypeScript | [`@agentclientprotocol/sdk`](https://www.npmjs.com/package/@agentclientprotocol/sdk)     |
| Rust       | [`agent-client-protocol`](https://crates.io/crates/agent-client-protocol)                |
| Python     | [`agent-client-protocol-python`](https://github.com/PsiACE/agent-client-protocol-python) |
| Go         | [`acp-go-sdk`](https://github.com/coder/acp-go-sdk)                                     |
| Kotlin     | [`acp`](https://github.com/agentclientprotocol/kotlin-sdk)                               |

### Embedding Fuigo

An application embeds Fuigo by spawning `fuigo agent stdio` and speaking ACP over its stdin and stdout. There is no
Fuigo-specific package: use the SDK for your language and follow the contract below. The full compatibility
promise is `docs/strike/contracts/E-downstream-embedder-compatibility.md`.

Fuigo always disables automatic OpenRouter attribution in agent and shared leader
processes, even if `FUIGO_OPENROUTER_ATTRIBUTION=1`. Its sampler strips both reserved
OpenRouter attribution headers in these processes.

```ts
import { spawn } from 'node:child_process';
import { Readable, Writable } from 'node:stream';
import { client, methods, ndJsonStream, RequestError } from '@agentclientprotocol/sdk';

// The key travels in the child's environment (contract E.2), never on argv.
const child = spawn('fuigo', ['--permission-mode', 'default', '--no-memory', 'agent', '--no-leader', 'stdio'], {
  stdio: ['pipe', 'pipe', 'inherit'],
  env: { ...process.env, FUIGO_API_KEY: process.env.FUIGO_API_KEY },
});
const stream = ndJsonStream(Writable.toWeb(child.stdin), Readable.toWeb(child.stdout));

const app = client({ name: 'my-embedder' })
  .onRequest(methods.client.session.requestPermission, async ({ params }) => ({
    // Cancel until your host makes an explicit choice; never auto-select options[0].
    // To allow, return { outcome: { outcome: 'selected', optionId } } with an optionId the user picked.
    outcome: { outcome: 'cancelled' },
  }))
  .onNotification(methods.client.session.update, ({ params }) => {
    const u = params.update;
    if (u.sessionUpdate === 'agent_message_chunk' && u.content.type === 'text') process.stdout.write(u.content.text);
  });

try {
  await app.connectWith(stream, async (ctx) => {
    const init = await ctx.request(methods.agent.initialize, {
      protocolVersion: 1,
      clientInfo: { name: 'my-embedder', version: '1.0.0' },
      clientCapabilities: {},
    });
    // An empty authMethods list means no credential is reachable; authenticate would answer -32000.
    if (init.authMethods?.length) {
      const dflt = init._meta?.defaultAuthMethodId;
      await ctx.request(methods.agent.authenticate, { methodId: typeof dflt === 'string' ? dflt : init.authMethods[0].id });
    }
    const { sessionId } = await ctx.request(methods.agent.session.new, { cwd: process.cwd(), mcpServers: [] });
    const done = await ctx.request(methods.agent.session.prompt, {
      sessionId,
      prompt: [{ type: 'text', text: 'Say hello.' }],
    });
    console.log('\nstop reason:', done.stopReason);
  });
} catch (e) {
  // A failed authenticate puts the reason in error.data.message; error.message is only the class name.
  if (e instanceof RequestError) {
    const d = e.data as { message?: unknown } | undefined;
    console.error(e.code, typeof d?.message === 'string' ? d.message : e.message);
  }
  else throw e;
} finally {
  child.kill();
}
```

- **Spawn.** The stable argv is `--permission-mode {default|bypassPermissions} [--trust] --no-memory agent --no-leader [-m <model>] stdio`.
- **Credential.** Put the key in the child's environment as `FUIGO_API_KEY`, never on argv. A key can also arrive at
  runtime in `authenticate` `_meta["fuigo/apiKey"]`.
- **Auth.** `initialize` lists `fuigo.api_key` first in `authMethods` and names it in `_meta.defaultAuthMethodId`. An empty
  list means no credential is reachable, and `session/new` and `authenticate` fail with `-32000`. The reason is in
  `error.data.message`.
- **Version.** Send `protocolVersion: 1`.
- **Extension methods** go on the wire with a leading underscore (`_fuigo/session/fork`). Folder trust is asked of a client
  that advertises `clientCapabilities._meta["fuigo/folderTrust"]` as `{ "v2": true }`, and not at all with `--trust`.

| Name | Where | Use |
| --- | --- | --- |
| `clientIdentifier` | `initialize` `_meta` | Names your client |
| `fuigo/permissionPrompts` | `initialize` `_meta` | Your host answers `session/request_permission` |
| `fuigo/postTurnDisplay` | `initialize` `_meta` | Whether your host displays the turn summary and refreshed title (both calls are made only with `true`) |
| `fuigo/apiKey` | `authenticate` `_meta` | A key supplied at runtime |
| `yoloMode` | `session/new` `_meta` | Always-approve for this session |
| `fuigo/session/fork` | extension method | Fork a session |
| `fuigo/compact_conversation` | extension method | Compact the conversation |
| `fuigo/prompt_history` | extension method | Read prompt history |
| `fuigo/models/list` | extension method | List models. `refresh: "force"` refreshes the hosted and configured provider lists concurrently. The hosted list can arrive through `fuigo/models/update` while the reply is still waiting for providers. Pass `provider` with `force` to refresh only that provider. |
| `fuigo/commands/list` | extension method | List slash commands |
| `fuigo/interject` | extension method | Add a message to a running turn |
| `projectTrusted` | `session/prompt` response `_meta` | `true` when the folder was trusted both when the prompt was received and when the turn ended. Present on turns that ran the model; treat a missing value as not trusted |

The `_fuigo/hooks/list` extension method lists a session's hooks. Its reply carries `projectTrusted`, whether the
session's folder is trusted at the time of the call.

#### ACP registry terminal sign-in

The registry starts `fuigo agent --acp-registry stdio` in a standalone process. A
client that sends `clientCapabilities.auth.terminal: true` can offer Flux Router key
sign-in when the regular auth list is empty and policy allows it. Launch
`fuigo login --acp-terminal` in a separate interactive terminal. Clients that append
the method arguments can launch `fuigo agent --acp-registry stdio login --acp-terminal`.
Run the terminal and ACP processes as the same user with the same `FUIGO_HOME`.

Fuigo hides the key as you enter it (Unix terminals and Windows consoles), discards anything typed before the prompt appeared, and reports where it saves it.
When the API base URL is not the built-in one, the prompt names that host and the setting that chose it, and a plain-http address that is not loopback is refused. After
a successful exit, restart the original ACP command and initialize again. Normal
auth applies on reconnect, with an environment key taking precedence over the saved
key. Saving the key confirms local storage. Flux Router checks the key when it is used.

---

## Compatible clients

| Client                                                   | Status      |
| -------------------------------------------------------- | ----------- |
| [Zed](https://zed.dev/docs/ai/external-agents)           | Supported   |
| [Neovim](https://neovim.io) (CodeCompanion, avante.nvim) | Supported   |
| [Emacs](https://github.com/xenodium/agent-shell)         | Supported   |
| [marimo notebook](https://github.com/marimo-team/marimo) | Supported   |
| [JetBrains IDEs](https://www.jetbrains.com/help/ai-assistant/acp.html) (2025.3+, AI Assistant) | Supported as a custom agent ([setup](#jetbrains-ides)) |
| VS Code, Cursor, Windsurf, VSCodium                      | Native extension, see [29](29-vscode-extension.md) |

### JetBrains IDEs

JetBrains AI Assistant talks to any ACP agent, and you do not need a JetBrains AI subscription to use one. Add Fuigo as a custom agent: in the AI Chat tool window click the menu button in the upper-right corner and choose **Add Custom Agent**. That creates and opens `~/.jetbrains/acp.json`. Add:

```json
{
  "agent_servers": {
    "Fuigo": {
      "command": "fuigo",
      "args": ["agent", "stdio"]
    }
  }
}
```

The key (`Fuigo`) is the name shown in AI Chat. If the agent does not start, put the full path to the `fuigo` binary in `command` (`which fuigo`), since the IDE may not inherit your shell `PATH`; **Get ACP Logs** in the same menu collects the agent logs. Run `fuigo login` in a terminal first so the agent is signed in. Fuigo's own approval prompts show in the IDE; do not add `--always-approve` unless you want every action auto-approved. ACP agents are not supported in WSL, and an organization using JetBrains IDE Services can disable custom agents. Reference: <https://www.jetbrains.com/help/ai-assistant/acp.html#add-custom-agent>.

### VS Code and Cursor

Use the native Fuigo extension (`ferroxlabs.fuigo`): a chat panel, native diffs for edits, and native permission prompts, for VS Code and the editors built on it. See [VS Code Extension](29-vscode-extension.md).

---

## Integration example: a TypeScript ACP client

```typescript
import { spawn, ChildProcess } from "child_process";
import * as readline from "readline";

class FuigoACPChat {
  private proc!: ChildProcess;
  private sessionId!: string;
  private rl!: readline.Interface;

  constructor(private cwd = ".") {}

  async init() {
    this.proc = spawn("fuigo", ["agent", "--always-approve", "stdio"]);
    this.rl = readline.createInterface({ input: this.proc.stdout! });

    await this.request("initialize", {
      protocolVersion: 1,
      clientCapabilities: {
        fs: { readTextFile: true, writeTextFile: true },
        terminal: true,
      },
    });

    const { sessionId } = await this.request("session/new", {
      cwd: this.cwd,
      mcpServers: [],
      _meta: { yoloMode: true },
    });
    this.sessionId = sessionId;
    return this;
  }

  private async request(method: string, params: any): Promise<any> {
    return new Promise((resolve) => {
      const msg = JSON.stringify({ jsonrpc: "2.0", id: 1, method, params });
      this.proc.stdin!.write(msg + "\n");

      this.rl.once("line", (line) => {
        resolve(JSON.parse(line).result || {});
      });
    });
  }

  async *streamPrompt(text: string) {
    const msg = JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "session/prompt",
      params: {
        sessionId: this.sessionId,
        prompt: [{ type: "text", text }],
      },
    });
    this.proc.stdin!.write(msg + "\n");

    for await (const line of this.rl) {
      const data = JSON.parse(line);

      if (data.method === "session/update") {
        const update = data.params.update;
        yield update; // { sessionUpdate, content, title, ... }
      } else if (data.result) {
        break; // Final response
      }
    }
  }
}

// Usage
const client = await new FuigoACPChat(".").init();

for await (const update of client.streamPrompt("List the files in this project")) {
  switch (update.sessionUpdate) {
    case "agent_message_chunk":
      process.stdout.write(update.content?.text || "");
      break;
    case "agent_thought_chunk":
      console.log(`\n[Thinking: ${update.content?.text}]`);
      break;
    case "tool_call":
      console.log(`\n[Tool: ${update.title}]`);
      break;
  }
}
```

---

## Resources

- [ACP Specification](https://agentclientprotocol.com/protocol/prompt-turn)
- [Protocol Introduction](https://agentclientprotocol.com/overview/introduction)

Phone remote control is not available in this release; when it arrives it applies to the interactive pager. See [Remote Control from a Phone](30-remote-control.md) and the [Remote settings](26-config-reference.md#phone-remote-control).
