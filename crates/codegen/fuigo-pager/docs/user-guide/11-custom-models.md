# Custom Models

Fuigo connects to custom model endpoints for alternative providers, self-hosted models, and overriding built-in settings. This guide explains how to select models, configure endpoints, and integrate third-party providers.

---

## Default Models

Fuigo's shipped default inference route is Flux Router (`https://api.fluxrouter.ai/v1`), using an API key. It does not require you to use that route: configure direct OpenAI, Anthropic, compatible gateways, local endpoints, or subscription models as named entries below. The selected default can be overridden by your configuration; use `-m` to choose a specific configured model.

Fuigo opts its Flux Router chat and search requests — not everything it sends to Flux Router — out of Flux Router's response cache with the body field `"cache": {"no-cache": true, "no-store": true}`. Which requests carry it is a rule, not a roster: a request carries the field when it is built on the session's sampling client and the resolved base URL is a Flux Router host (`api.fluxrouter.ai`). That covers every model turn on all three wire formats and, by the same mechanism, any side call that rebuilds the session's sampling configuration — session titles and conversation compaction are examples of those, not the whole set. The web search tool posts through its own HTTP client rather than that one and applies the same host rule itself, so its searches carry the field too. A subscription transport and every other provider receive nothing extra, because a strict provider rejects an unknown body field with a 400. Fuigo's media and audio paths are built by different clients that never add the field, so `/v1/images/generations`, `/v1/images/edits`, `/v1/videos/generations` and `/v1/audio/transcriptions` go without it even on a default install, where they address that same Flux Router host; batch speech-to-text posts multipart form data, which has no JSON body to put a field in at all. Flux Router honours the field on `/v1/chat/completions`, where it is what stops a retried turn being answered with a stored copy of an earlier reply. Its `/v1/responses` surface and both of its Anthropic Messages mounts — the bare `/v1/messages`, which is the path the default base URL reaches with `api_backend = "messages"`, and the prefixed `/anthropic/v1/messages` — rebuild each upstream request from a fixed field list, so the field never reaches the cache and they drop it. What protects a retry on those surfaces is the router's own cache instead: the `api.fluxrouter.ai` deployment released ahead of this version of Fuigo stops storing agent traffic at all. That is a property of that deployment rather than of the wire formats, so a self-hosted or older Flux Router may still replay a retry; Fuigo sends the field on every surface regardless, and the explicit opt-out takes effect the moment a surface honours it.

List all available models:

```bash
fuigo models
```

---

## Selecting a Model

### CLI Flag

```bash
fuigo -p "Hello" -m grok-4.6
```

### Slash Command

In the TUI, switch models during a session:

```
/model grok-4.6
```

Or use the alias:

```
/m grok-4.6
```

### Model Picker (Ctrl+M)

Press `Ctrl+M` from the scrollback pane to open the model picker. It lists all available models, both built-in and custom, and lets you switch with a single keystroke. With the prompt focused, `Ctrl+M` toggles multiline input instead -- use `/model` to switch without leaving the prompt.

### Config Default

Set a persistent default in `~/.fuigo/config.toml`:

```toml
[models]
default = "grok-4.5"
```

---

## Supported API Backends

Fuigo supports three API backends. Set `api_backend` in your `[model.*]` config to choose which protocol the model uses:

| Value | API | Default |
|-------|-----|---------|
| `"chat_completions"` | OpenAI Chat Completions (`/v1/chat/completions`) | Yes |
| `"responses"` | OpenAI Responses (`/v1/responses`) | |
| `"messages"` | Anthropic Messages (`/v1/messages`) | |

An independent custom endpoint uses the `[model.<name>]` table name as its model ID and `chat_completions` as its backend when you omit `model` and `api_backend`. Provider defaults and existing catalog overrides can still supply those fields. A new bundled entry with the same name does not change the defaults for a model that sets `base_url` directly or inherits it from its named provider.

For Anthropic API-key authentication, set `auth_scheme = "x_api_key"` with `env_key`. Use `extra_headers` for static headers such as the protocol version, and `env_http_headers` for additional secret headers supplied by environment variables.

---

## Configuring Custom Models

Add custom model endpoints in `~/.fuigo/config.toml` under `[model.<name>]` sections:

```toml
[model.my-model]
model = "model-id"                        # Model identifier sent to the API
base_url = "https://api.example.com/v1"   # OpenAI-compatible endpoint
name = "Display Name"                     # Shown in the model picker
description = "Model description"          # Optional description
api_key = "sk-..."                        # API key for this provider (optional)
env_key = "FUIGO_API_KEY"                   # Env var holding the API key (optional; string or array)
api_backend = "chat_completions"          # "chat_completions", "responses", or "messages"
temperature = 0.7                         # Sampling temperature
top_p = 0.95                              # Nucleus sampling parameter
max_completion_tokens = 8192              # Maximum tokens per response
context_window = 128000                   # Total context window in tokens
extra_headers = { "x-api-key" = "sk-..." } # Extra request headers, sent verbatim (optional)
query_params = { api-version = "2026-07-22" } # Query params appended to every request URL (optional)
env_http_headers = { "X-Tenant" = "TENANT_TOKEN" }    # Headers from env vars, resolved at client build (optional)
```

### Credential Resolution

Fuigo resolves the API key in this order:

1. The `api_key` field in the model config
2. The environment variable(s) named by `env_key` — a single string or an array of names. The first set, non-empty value wins (for example `env_key = ["ANTHROPIC_AUTH_TOKEN", "LC_ANTHROPIC_AUTH_TOKEN"]` for SSH `LC_*` forwarding)
3. Your signed-in session token (from `fuigo login`), for a model with no `api_key`/`env_key` of its own
4. The `FUIGO_API_KEY` environment variable (global fallback; Fuigo also accepts `FUIGO_CODE_API_KEY` for backward compatibility)

### Context Window

To set a fixed context size, put `context_window = 128000` (in tokens) under `[model.<id>]` in `~/.fuigo/config.toml`. Fuigo uses your value as it is for the context display and to decide when to compact, so keep it within what the provider accepts. When no context window is configured or known for the model at that endpoint, Fuigo starts from 200,000 tokens and applies any known limits.

#### Several context windows

A model that is offered at more than one context size can list them, and you choose between them with `/context-window`:

```toml
[model.my-model]
model = "my-model"
base_url = "https://api.example.com/v1"
context_window = 100000                  # the default (optional; the first listed size is used if omitted)
context_windows = [100000, 400000]       # sizes /context-window can select
```

`context_windows` may also be set under `[model_providers.<id>]`; a model that sets neither `context_window` nor `context_windows` inherits both from its provider. The list is read from your configuration only. Values must be positive whole numbers of tokens; sizes above 16,000,000, repeated sizes and entries beyond the first 16 are dropped with a configuration warning, and a zero or non-number skips the whole `context_windows` field with a warning. The selected size must be one of the listed ones. A managed model allowlist still decides whether the model can be used at all; `/context-window` only picks among the sizes you or your administrator configured.

### Request size limit

`max_request_bytes` is the largest request body your endpoint accepts. Fuigo evicts older inline images from the conversation to stay under it, so a session with many screenshots keeps working instead of being rejected. When you omit it, Fuigo picks the default for the `api_backend`: 30 MB for `messages`, and 50 MiB for `chat_completions` and `responses`. Set it only when your host enforces a different cap.

To limit the number of images instead, set the environment variable `FUIGO_MAX_REQUEST_IMAGES`, for example to `7`. It applies to every model. The newest images are kept, the oldest are left out in batches, and Fuigo shows a note when it leaves more out.

The cap is a property of the endpoint, so it also works on a shared `[model_providers.<id>]` block, where every model pointing at that provider inherits it; a `max_request_bytes` on the model itself overrides the provider's value. It must be a positive whole number of bytes. A value below 12 MiB is treated as 12 MiB, so the eviction trigger always sits above the amount it reclaims down to.

```toml
[model_providers.my-gateway]
base_url = "https://gateway.example/v1"
api_backend = "messages"
max_request_bytes = 25000000   # every model on this provider inherits it

[model.my-model]
model = "my-model"
model_provider = "my-gateway"
max_request_bytes = 20000000   # per-model override
```

**Model notice.** `notice = "preview: may change"` under `[model.<id>]` shows a short message in a banner just above the prompt while that model is selected, and sends it to ACP clients as `_meta.notice` on the model. A table form, `notice = { severity = "warning", text = "...", label = "deprecated" }`, picks the colour (`info`, `warning` or `critical`) and a short badge. The text is plain, single-line and capped at 160 characters: control and escape characters, bidirectional controls and line separators are removed, runs of whitespace collapse, and it is never shown as markdown or as a link. Every banner starts with a fixed `notice:` tag, so it cannot pass for a Fuigo message or a permission prompt. A notice is read only from your own and your administrator's configuration (a project `.fuigo/config.toml` does not define models), and a blank `notice = ""` clears one set by a lower layer. Terminals 16 rows high or less do not show the banner. A campaign cannot set a notice.

### Prompt cache lifetime

`prompt_cache_ttl` asks the provider to keep this model's cached prompt for a set time. When you omit it, Fuigo sends nothing and the provider's default applies.

```toml
[model.my-claude]
model = "claude-sonnet-5-5"
base_url = "https://api.anthropic.com/v1"
env_key = "ANTHROPIC_API_KEY"
api_backend = "messages"
prompt_cache_ttl = "1h"
```

| `api_backend` | Accepted values |
| --- | --- |
| `messages` | `"5m"`, `"1h"` |
| `responses` | `"in_memory"`, `"24h"` |
| `chat_completions` | none |

Any other combination is ignored with a warning. The value belongs to the model entry: switching models uses the new entry's value. A longer lifetime can cost more per cache write; check your provider's prices. For `responses`, newer models may reject `"in_memory"`, and OpenAI marks this request field as deprecated.

### Global Default Headers

To apply the same headers to *every* model in the catalog -- built-in, prefetched from `/v1/models`, or custom -- set them once under the global `[models]` section instead of repeating them per model:

```toml
[models]
extra_headers = { "X-Request-Tags" = "team=example,env=prod" }
```

These act as a base for each model's inference requests. A per-model `[model.<id>].extra_headers` entry overrides the global default **per key** (matched case-insensitively): a key set on the model wins, while any global-only keys are still inherited by that model. Like the per-model field, they ride on that model's inference calls -- not on separate services such as image generation or video generation -- which makes them handy for attribution tags (for example, cost tracking) without re-declaring them whenever a new model appears.

### OpenRouter Attribution

Direct Fuigo launches send `HTTP-Referer: https://github.com/FerroxLabs/fuigo` and
`X-OpenRouter-Title: Fuigo` on inference requests to `https://openrouter.ai` on port 443.
OpenRouter can include this usage in its public app rankings. Set
`FUIGO_OPENROUTER_ATTRIBUTION=0` before launch to opt out. Fuigo reads the setting once.
An unset value, `1`, or case-insensitive `true` enables attribution.

These two header names are reserved, including when configured via `extra_headers` or
`env_http_headers`. If you supply either one for an eligible OpenRouter request, Fuigo
keeps your values and adds neither default. Fuigo strips both names when attribution is
off or the final inference URL uses a different host, scheme, port, or URL credentials.
Embedded agents and shared leader processes always strip both. Model discovery, prewarm
and subscriptions receive no automatic attribution.

### Global Default Values

A few common per-model settings can also be set once under `[models]` as a default for *every* model. A per-model `[model.<id>]` value always wins; the global only fills in where a model (or the server's model list) left the field unset:

```toml
[models]
temperature                 = 0.7
top_p                       = 0.95
max_completion_tokens       = 8192
max_retries                 = 8
inference_idle_timeout_secs = 600
subagent_rate_limit_max_attempts = 8
stream_tool_calls           = true
```

This is a small, fixed set of environment-wide knobs. Settings that identify a specific model (`model`, `base_url`, `api_key`, `context_window`, ...) cannot be defaulted this way, and a few settings with their own dedicated configuration -- auto-compaction (`[session]`), the system-prompt label (`[agent]`), and reasoning effort (`[models].default_reasoning_effort`) -- keep their existing homes.

> **Note on `stream_tool_calls`:** this one affects request *shape*, not just sampling. A few endpoints (some BYOK providers) expect it left unset; if a global `stream_tool_calls = true` causes problems for such a model, opt that model out with `stream_tool_calls = false` in its `[model.<id>]` block.

### Request Query Parameters

Some gateways route or version on the query string. `query_params` appends percent-encoded query parameters to every request Fuigo makes for a model. For example, a gateway that selects an API version this way:

```toml
[model.my-gateway]
model = "my-model"
base_url = "https://gateway.example/v1"
api_backend = "responses"
env_key = "GATEWAY_API_KEY"
query_params = { api-version = "2026-07-22" }
```

A key that also appears in the `base_url` query string is overridden (last value wins) rather than duplicated. Query parameters are saved in the session, so do not put secrets in them: use `env_http_headers` for a secret.

### Environment-Variable Headers

`env_http_headers` maps a request header to the name of an environment variable that supplies its value, so a per-request secret never has to be written into `config.toml`:

```toml
[model.gateway]
model = "my-model"
base_url = "https://gateway.example/v1"
env_http_headers = { "X-Tenant-Token" = "GATEWAY_TENANT_TOKEN" }
```

Fuigo reads each variable when it builds the client for a session and places the value in the request headers only, never on disk. A header is skipped when its variable is unset or blank, and a resolved value overrides an `extra_headers` entry of the same name. Use `extra_headers` for a static value and `env_http_headers` for one that comes from the environment.

Both fields also work on a shared `[model_providers.<id>]` block. A model that points at a provider with `model_provider = "<id>"` inherits the provider's `query_params` and `env_http_headers` when it sets none of its own, matching how `extra_headers` is inherited.

---

## Overriding Built-in Models

You can override specific fields of built-in models without redefining everything. Only specify the fields you want to change:

```toml
# Override only the API key for a default model
[model.grok-4.6]
api_key = "my-api-key"

# Override temperature and add a custom API key
[model.grok-4.6]
temperature = 0.5
api_key = "YOUR_API_KEY"
```

When you override a built-in model, Fuigo starts with the default configuration (including the correct `base_url`), then applies only the fields you specify. Unspecified fields inherit from the default.

### Priority Order

1. Your config (`[model.*]`) -- highest priority
2. Prefetched models from remote `/v1/models`
3. Hardcoded defaults -- lowest priority

---

## Adding and Editing Providers with `/provider`

`/provider` writes the `[model_providers.<id>]` entry for you. It writes the **name** of the environment variable that holds the key, never the key. New entries take effect the next time Fuigo starts.

| Command | What it does |
|---------|--------------|
| `/provider` | Lists your connections and the providers in your `config.toml` |
| `/provider openai` | Shows the entry and the models the provider offers |
| `/provider openai <model-id>` | Binds a model to the provider |
| `/provider gateway https://gw.example/v1 GW_KEY` | Adds an OpenAI-compatible gateway and lists its models. `GW_KEY` is the variable that holds its key (`GATEWAY_API_KEY` if you leave it out) |
| `/provider <id> <base-url> [ENV_VAR]` | Adds a provider under any name, or changes the address of one you have. To move to another host, name the variable whose key belongs there: an old key, header or query parameter never follows to a new host. If one is in the way, nothing is written and Fuigo names it |
| `/provider vertex <model-id> <project> <location>` | Adds Vertex AI |
| `/provider bedrock <model-id> <region>` | Adds Amazon Bedrock |

The model list is the provider's own `GET <base-url>/models` answer. A provider that has none, such as Vertex AI or Bedrock, says so, and you name the model yourself.

A key typed into `/provider` by mistake is refused and kept out of your prompt history.

Providers are read from your own and your administrator's configuration only. A project's `.fuigo/config.toml` cannot add a provider or a credential command.

### Vertex AI

Sign in with `gcloud auth login`, then run `/provider vertex google/<gemini-model> my-project us-central1`. The location can also be `global`. Fuigo reads the project from `GOOGLE_CLOUD_PROJECT` or `CLOUDSDK_CORE_PROJECT` and the location from `GOOGLE_CLOUD_LOCATION` or `CLOUDSDK_COMPUTE_REGION` when you leave both out. The entry it writes:

```toml
[model_providers.vertex]
base_url = "https://us-central1-aiplatform.googleapis.com/v1/projects/my-project/locations/us-central1/endpoints/openapi"
api_backend = "chat_completions"
auth_scheme = "bearer"

[model_providers.vertex.auth]
command = "gcloud"
args = ["auth", "print-access-token"]
token_ttl_secs = 3000
```

### Amazon Bedrock

Set `AWS_BEARER_TOKEN_BEDROCK` to a Bedrock API key, then run `/provider bedrock openai.gpt-oss-120b-1:0 us-west-2`. Fuigo reads the region from `AWS_REGION` or `AWS_DEFAULT_REGION` when you leave it out. This uses Bedrock's OpenAI-compatible Chat Completions endpoint, which serves OpenAI gpt-oss and other models that support it. AWS does not serve Claude models there. AWS access keys (SigV4) are not supported.

## Provider Examples

### Anthropic (Claude)

Use Claude models directly via the Anthropic Messages API:

```toml
[model.claude-opus]
model = "claude-opus-4-6"
base_url = "https://api.anthropic.com/v1"
name = "Claude Opus 4.6"
api_backend = "messages"
auth_scheme = "x_api_key"
env_key = "ANTHROPIC_API_KEY"
context_window = 200000
extra_headers = { "anthropic-version" = "2023-06-01" }
```

The `messages` backend uses the Anthropic Messages protocol. Set `ANTHROPIC_API_KEY` in your shell; `auth_scheme = "x_api_key"` sends that credential in the required header without storing it in this config file. Choose a model ID and limits supported by your account.

### OpenAI (Chat Completions)

```toml
[model.gpt-4o]
model = "gpt-4o"
base_url = "https://api.openai.com/v1"
name = "GPT-4o"
env_key = "OPENAI_API_KEY"
```

`api_backend` defaults to `"chat_completions"`, so you don't need to set it explicitly for OpenAI.

### OpenAI (Responses API)

If your provider supports the newer Responses API:

```toml
[model.gpt-4o-responses]
model = "gpt-4o"
base_url = "https://api.openai.com/v1"
name = "GPT-4o (Responses)"
api_backend = "responses"
env_key = "OPENAI_API_KEY"
```

### Ollama (Local Models)

Run models locally with [Ollama](https://ollama.ai):

```toml
[model.ollama-codellama]
model = "codellama"
base_url = "http://localhost:11434/v1"
name = "CodeLlama (Ollama)"
```

Make sure Ollama is running (`ollama serve`) and the model is pulled (`ollama pull codellama`).

### Together AI

```toml
[model.together-mixtral]
model = "mistralai/Mixtral-8x7B-Instruct-v0.1"
base_url = "https://api.together.xyz/v1"
name = "Mixtral 8x7B"
env_key = "TOGETHER_API_KEY"
```

### Local OpenAI-Compatible Server

Any server that implements the OpenAI Chat Completions or Responses API:

```toml
[model.local-llama]
model = "llama-3.1-70b"
base_url = "http://localhost:8080/v1"
name = "Local Llama"
temperature = 0.8
```

---

## Custom Models Endpoint

Point Fuigo at a custom OpenAI-compatible `/v1/models` endpoint instead of the default. Use this when your models sit behind a corporate gateway or a self-hosted inference service.

### Environment Variables

| Variable | Required | Description |
|----------|----------|-------------|
| `FUIGO_MODELS_BASE_URL` | Yes | Base URL for inference. Fuigo fetches the model list from `{base_url}/models`. |
| `FUIGO_API_KEY` | Yes | API key sent as `Authorization: Bearer`. Fuigo also accepts `FUIGO_CODE_API_KEY`. |
| `FUIGO_MODELS_LIST_URL` | No | Override the model-list URL when it differs from `{base_url}/models`. |

### Setup

```bash
export FUIGO_MODELS_BASE_URL="https://api.acme.com/v1"
export FUIGO_API_KEY="fuigo-..."
fuigo
```

### Config File Alternative

```toml
[endpoints]
models_base_url = "https://api.acme.com/v1"

# Override only the API key for a specific model
[model.grok-4.6]
api_key = "my-api-key"
```

When you use `[endpoints]` with partial model overrides, Fuigo inherits the `base_url` from the endpoints config, so you do not need to specify it in each `[model.*]` section.

With a custom models address set, a row of its `/v1/models` list that has `api_backend: "responses"` moves that model to the Responses API (`/v1/responses`), unless your own `[model.*]` section sets `api_backend`.

### Auth Behavior

When you set `models_base_url`, Fuigo uses API key auth (`Authorization: Bearer`) instead of session auth. You do not need `fuigo login` -- the API key is enough.

---

## Web Search Model

The `web_search` tool uses a separate model. Configure it with:

```toml
[models]
web_search = "grok-4.5"
```

Or via environment variable:

```bash
export FUIGO_WEB_SEARCH_MODEL="grok-4.5"
```

If you point web search at a custom model, you also need a `[model.*]` entry so Fuigo can reach it. Server-side ("backend") web search runs only when the model sets `supports_backend_search = true` (and the build enables backend search); it does not depend on `api_backend`:

```toml
[models]
web_search = "my-custom-model"

[model.my-custom-model]
model = "my-custom-model"
supports_backend_search = true
```

To let an OpenAI Responses model (GPT-5.6 and later) batch client tool calls inside a hosted program ([programmatic tool calling](https://developers.openai.com/api/docs/guides/tools-programmatic-tool-calling)), opt the entry in; it only applies with `api_backend = "responses"` on an OpenAI-family model, and `FUIGO_PROGRAMMATIC_TOOL_CALLING=1` (or `0`) overrides the setting for every model:

```toml
[model.gpt-5-6-sol]
model = "gpt-5.6-sol"
api_backend = "responses"
programmatic_tool_calling = true
```

---

## Using Custom Models

```bash
# List available models (including custom)
fuigo models

# Use in the TUI via slash command
/model my-model

# Use in headless mode
fuigo -p "Hello" -m my-model

# Set as default in config.toml:
[models]
default = "my-model"
```

---

## Enterprise Deployment

A complete config for an enterprise deployment with custom models:

```toml
[cli]
auto_update = false

[auth]
auth_provider_command = "/usr/local/bin/my-company-auth-provider"
auth_provider_label = "Acme Corp"
auth_token_ttl = 3600

[models]
default = "company-fuigo"

[model.company-fuigo]
model = "grok-4.6"
base_url = "https://fuigo-proxy.acme.com/"
name = "Grok 4.6 (Proxy)"
context_window = 128000

[features]
telemetry = false
```

---

## Troubleshooting

### Model Not Found

```bash
# List available models
fuigo models

# Check config.toml for typos in [model.*] sections
```

### Connection Errors

Verify the endpoint is reachable:

```bash
curl -s https://api.example.com/v1/models \
  -H "Authorization: Bearer $FUIGO_API_KEY"
```

### Debug Logging

```bash
RUST_LOG=debug FUIGO_LOG_FILE=/tmp/fuigo.log fuigo
tail -f /tmp/fuigo.log
```

Look for log entries containing `model` or `sampling` to trace model selection and API calls.
