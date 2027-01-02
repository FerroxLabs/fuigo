# Configuration reference

This file ships with the CLI and is extracted to `~/.fuigo/docs/user-guide/26-config-reference.md` on launch. It is the complete field list for `config.toml`, `managed_config.toml`, and `requirements.toml`. For conceptual guidance see [05-configuration.md](05-configuration.md).

## How to configure

Three files configure Fuigo, and they are written by different people.

| File | Who writes it | Where it lives | Use it to |
| --- | --- | --- | --- |
| `config.toml` | The developer | `~/.fuigo/config.toml`, and `.fuigo/config.toml` in a project | Set personal defaults. Anything here can be changed by the person using the machine. |
| `managed_config.toml` | You, through the console or a deployment tool | `/etc/fuigo/managed_config.toml` | Ship a starting point to a fleet. A developer's own file overrides it. |
| `requirements.toml` | You, signed | `/etc/fuigo/requirements.toml`, or macOS device management | Set values a developer cannot change. Keys marked `pin` below hold against every other file, the environment, and the command line. |

Choose `managed_config.toml` for defaults you want people to be able to adjust, and `requirements.toml` for the ones you do not.

Fuigo also reads these layers, later rows winning except where a requirements pin or the Managed column says otherwise.

1. Compiled defaults.
2. `/etc/fuigo/managed_config.toml`, then `$FUIGO_HOME/managed_config.toml` (fleet defaults; console-synced).
3. `$FUIGO_HOME/config.toml` (your settings; `/settings` writes here). Default `$FUIGO_HOME` is `~/.fuigo`.
4. Project `.fuigo/config.toml`: only `[mcp_servers]`, `[plugins]`, `[permission]`, and `[mcp] max_output_bytes`.
5. `FUIGO_CONFIG` (inline JSON) or `FUIGO_CONFIG_PATH` (JSON or TOML file). Allowlisted keys only.
6. `$FUIGO_HOME/requirements.toml`, then `/etc/fuigo/requirements.toml`, then macOS MDM `ai.x.grok`. Admin layer. Keys marked `pin` in the table cannot be overridden; keys marked `yes` are also valid in this file.
7. `FUIGO_*` environment variables.
8. CLI flags such as `--model`, `--sandbox`, `--yolo`.

Run `fuigo inspect` or `fuigo inspect --json` to see which files and values won.

## config.toml

User-level configuration lives in `$FUIGO_HOME/config.toml` (default `~/.fuigo/config.toml`; Windows `%USERPROFILE%\.fuigo\config.toml`). Project-scoped overrides live in `.fuigo/config.toml` and only contribute `[mcp_servers]`, `[plugins]`, `[permission]`, and `[mcp] max_output_bytes`.

**Requirements** marks whether the same key can be set in `requirements.toml`: `pin` cannot be overridden, by the environment or a flag either, except that something which only switches a feature off for one run still does (`--no-memory`, `--no-subagents`, `FUIGO_DISABLE_AUTOUPDATER`), and `FUIGO_DISABLE_API_KEY_AUTH` and the version-bound variables (`FUIGO_MINIMUM_VERSION`, `FUIGO_MAXIMUM_VERSION`, `FUIGO_REQUIRED_MINIMUM_VERSION`, `FUIGO_REQUIRED_MAXIMUM_VERSION`) can make a pin stricter, never looser; `yes` is accepted in that file and beats the other files, but not an environment variable or a flag; `—` is not read from `requirements.toml`. **Managed** marks whether a fleet `managed_config.toml` value stands (`fleet`) or the user's file wins (`user`).

### `agent`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `agent.definition` | `string (path)` | `yes` | `user` | Path to an agent definition markdown file with YAML frontmatter. |
| `agent.name` | `string` | `yes` | `user` | Built-in or discovered agent definition name. Also FUIGO_AGENT and `--agent-profile`. |
| `agent.system_prompt_label` | `string` | `yes` | `user` | Global system-prompt identity; per-model override wins. |

### `announcements`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `announcements` | `array of tables` | `—` | `user` | Remote announcement payloads consumed at load. Not a user-authored table. |

### `approved_campaign_mcp_servers`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `approved_campaign_mcp_servers` | `table` | `—` | `—` | Stdio MCP servers added by a campaign that you turned on, keyed by server name (the value is a fingerprint of the command, arguments and working directory you approved). A campaign stdio server does not start until you turn it on in `/mcp` or with `fuigo mcp enable <name>`; if the campaign later changes what it runs, it stays off until you turn it on again. Written by those commands; read from the user `config.toml` only. |

### `auth`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `auth` | `table` | `yes` | `user` | Alias of `[fuigo_com_config]`; every `fuigo_com_config.*` key also works as `auth.*`. |
| `auth.auth_provider_command` | `string` | `yes` | `user` | External auth binary; stdout is the token. Also FUIGO_AUTH_PROVIDER_COMMAND; also valid as `fuigo_com_config.auth_provider_command`. |
| `auth.auth_provider_label` | `string` | `yes` | `user` | Login button label for an external auth provider. Also FUIGO_AUTH_PROVIDER_LABEL; also valid as `fuigo_com_config.auth_provider_label`. |
| `auth.auth_token_ttl` | `number` | `yes` | `user` | Token TTL in seconds for providers that return a bare token. Also FUIGO_AUTH_TOKEN_TTL; also valid as `fuigo_com_config.auth_token_ttl`. |
| `auth.disable_api_key_auth` | `boolean` | `pin` | `user` | Refuse API-key auth so only the deployment IdP can log in. Also FUIGO_DISABLE_API_KEY_AUTH; also valid as `fuigo_com_config.disable_api_key_auth`. |
| `auth.force_login_team_uuid` | `string / string[]` | `pin` | `user` | Require login to this team UUID, or any of an array; empty array fails closed. Also FUIGO_FORCE_LOGIN_TEAM_ID; also valid as `fuigo_com_config.force_login_team_uuid`. |
| `auth.fuigo_ws_origin` | `string` | `yes` | `user` | Origin of a first-party web-login backend. Fuigo ships it empty, so no web login is offered unless an operator sets one. Also FUIGO_WS_ORIGIN; also valid as `fuigo_com_config.fuigo_ws_origin`. |
| `auth.fuigo_ws_url` | `string` | `yes` | `user` | Relay websocket URL. Also FUIGO_WS_URL; also valid as `fuigo_com_config.fuigo_ws_url`. |
| `auth.oauth2` | `table` | `yes` | `user` | OAuth2 provider used when enterprise OIDC is unset; also valid as `fuigo_com_config.oauth2`. |
| `auth.oauth2.client_id` | `string` | `yes` | `user` | OAuth2 client id. Also FUIGO_OAUTH2_CLIENT_ID; also valid as `fuigo_com_config.oauth2.client_id`. |
| `auth.oauth2.issuer` | `string` | `yes` | `user` | OAuth2 issuer URL. Also FUIGO_OAUTH2_ISSUER; also valid as `fuigo_com_config.oauth2.issuer`. |
| `auth.oauth2.principal_id` | `string` | `yes` | `user` | Required principal id when `principal_type` is set. Also FUIGO_OAUTH2_PRINCIPAL_ID; also valid as `fuigo_com_config.oauth2.principal_id`. |
| `auth.oauth2.principal_type` | `string` | `yes` | `user` | Token principal type, such as Team. Also FUIGO_OAUTH2_PRINCIPAL_TYPE; also valid as `fuigo_com_config.oauth2.principal_type`. |
| `auth.oauth2.referrer` | `string` | `yes` | `user` | Referrer for OAuth usage attribution. Also FUIGO_OAUTH2_REFERRER; also valid as `fuigo_com_config.oauth2.referrer`. |
| `auth.oauth2.scopes` | `string[]` | `yes` | `user` | OAuth2 scopes. Also FUIGO_OAUTH2_SCOPES; also valid as `fuigo_com_config.oauth2.scopes`. |
| `auth.oidc` | `table` | `yes` | `user` | Customer OIDC identity-provider settings; also valid as `fuigo_com_config.oidc`. |
| `auth.oidc.audience` | `string` | `yes` | `user` | Optional OIDC audience. Also FUIGO_OIDC_AUDIENCE; also valid as `fuigo_com_config.oidc.audience`. |
| `auth.oidc.client_id` | `string` | `yes` | `user` | OIDC client id. Also FUIGO_OIDC_CLIENT_ID; also valid as `fuigo_com_config.oidc.client_id`. |
| `auth.oidc.issuer` | `string` | `yes` | `user` | OIDC issuer URL. Also FUIGO_OIDC_ISSUER; also valid as `fuigo_com_config.oidc.issuer`. |
| `auth.oidc.scopes` | `string[]` | `yes` | `user` | OIDC scopes. Also FUIGO_OIDC_SCOPES; also valid as `fuigo_com_config.oidc.scopes`. |
| `auth.preferred_method` | `api_key / oidc` | `yes` | `user` | Pin automatic auth to one method with no fallthrough; also valid as `fuigo_com_config.preferred_method`. |
| `auth.token_header` | `string` | `yes` | `user` | Header name that carries the CLI auth token; default `xai-grok-cli`; also valid as `fuigo_com_config.token_header`. |

### `auth_provider`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `auth_provider.<name>` | `table` | `yes` | `user` | Named credential helper used by `[model.<id>] auth_provider`. |

### `auto_mode`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `auto_mode.ask_tools` | `string[]` | `yes` | `user` | Rules in the `ask` form, such as `mcp__github__create_issue` or `Bash(git push *)`, that Auto mode always sends to you instead of the fast path and the classifier. The user config, a trusted project config and managed config can each add entries; none can remove another's. |
| `auto_mode.enabled` | `boolean` | `yes` | `user` | Enable Auto permission mode. |

### `campaigns`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `campaigns` | `array of tables` | `yes` | `user` | Named campaign patches applied below requirements. The deployment publishes these. |

### `cli`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `cli.auto_update` | `boolean` | `pin` | `user` | Check for CLI updates on launch. Also FUIGO_DISABLE_AUTOUPDATER to suppress. |
| `cli.channel` | `stable / alpha` | `yes` | `user` | Release channel preference. `fuigo update --alpha`, `--stable` and `--enterprise` win over it. |
| `cli.installer` | `string` | `—` | `user` | Which installer last set up this CLI, used to pick the update path. |
| `cli.maximum_version` | `string` | `pin` | `user` | Highest CLI version that still runs without a hard block. Also FUIGO_MAXIMUM_VERSION. |
| `cli.minimum_version` | `string` | `pin` | `user` | Lowest CLI version that still runs without a hard block. Also FUIGO_MINIMUM_VERSION. |
| `cli.npm_registry` | `string` | `yes` | `user` | npm registry used by the auto-updater. |
| `cli.required_maximum_version` | `string` | `pin` | `user` | Hard maximum CLI version. Also FUIGO_REQUIRED_MAXIMUM_VERSION. |
| `cli.required_minimum_version` | `string` | `pin` | `user` | Hard minimum CLI version. Also FUIGO_REQUIRED_MINIMUM_VERSION. |
| `cli.session_picker_grouped` | `boolean` | `yes` | `user` | Group sessions by repo in the picker and CLI listings. |
| `cli.session_registry` | `boolean` | `yes` | `user` | Participate in the cross-process session registry. |
| `cli.show_tips` | `boolean` | `pin` | `user` | Startup tips. |
| `cli.use_leader` | `boolean` | `yes` | `user` | Use the leader process for config reload and MCP watches. `--leader` and `--no-leader` win over it. |
| `cli.worktree_type` | `string` | `yes` | `user` | Worktree implementation preference. |

### `compat`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `compat.agents.skills` | `boolean` | `yes` | `user` | Scan the vendor-neutral `.agents/skills/` directories. Also FUIGO_AGENTS_SKILLS_ENABLED. |
| `compat.claude.agents` | `boolean` | `yes` | `user` | Scan CLAUDE.md. Also FUIGO_CLAUDE_AGENTS_ENABLED. |
| `compat.claude.hooks` | `boolean` | `yes` | `user` | Scan Claude hooks. Also FUIGO_CLAUDE_HOOKS_ENABLED. |
| `compat.claude.mcps` | `boolean` | `yes` | `user` | Scan Claude MCP config. Also FUIGO_CLAUDE_MCPS_ENABLED. |
| `compat.claude.rules` | `boolean` | `yes` | `user` | Scan Claude rules. Also FUIGO_CLAUDE_RULES_ENABLED. |
| `compat.claude.skills` | `boolean` | `yes` | `user` | Scan Claude skills. Also FUIGO_CLAUDE_SKILLS_ENABLED. |
| `compat.codex.hooks` | `boolean` | `yes` | `user` | Scan Codex hooks when present. |
| `compat.codex.skills` | `boolean` | `yes` | `user` | Scan Codex skills directories when present. |
| `compat.cursor.agents` | `boolean` | `yes` | `user` | Scan agent definitions from Cursor compat sources. Also FUIGO_CURSOR_AGENTS_ENABLED. |
| `compat.cursor.hooks` | `boolean` | `yes` | `user` | Scan Cursor hooks. Also FUIGO_CURSOR_HOOKS_ENABLED. |
| `compat.cursor.mcps` | `boolean` | `yes` | `user` | Scan Cursor mcp.json. Also FUIGO_CURSOR_MCPS_ENABLED. |
| `compat.cursor.rules` | `boolean` | `yes` | `user` | Scan `.cursor/rules/`. Also FUIGO_CURSOR_RULES_ENABLED. |
| `compat.cursor.skills` | `boolean` | `yes` | `user` | Scan Cursor skills directories. Also FUIGO_CURSOR_SKILLS_ENABLED. |

### `dashboard`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `dashboard.enabled` | `boolean` | `yes` | `user` | Show the agent dashboard. |
| `dashboard.grouping` | `state / directory` | `yes` | `user` | How dashboard rows group. |

### `default_auto_mode`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `default_auto_mode` | `boolean` | `yes` | `user` | Start sessions in auto permission mode when no per-session override is set. |

### `diagnostics`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `diagnostics.crash_handler` | `boolean` | `yes` | `user` | On by default. Records a crash or panic report under `$FUIGO_HOME/crash/` (one slot per running session, reports in `crash/history/`) and shows a notice at the next start; broken-pipe and disk-full panics are kept but not announced. Reports stay on your computer and are never uploaded. Set `false`, or `FUIGO_CRASH_HANDLER=0`, to turn it off. A remote `crash_handler_enabled = false` from your organization applies from the next start. |

### `disable_web_search`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `disable_web_search` | `boolean` | `yes` | `user` | Drop the web_search tool for this process. Also `--disable-web-search`. |

### `disabled_mcp_servers`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `disabled_mcp_servers` | `string[]` | `yes` | `user` | MCP server names to skip without deleting their `[mcp_servers]` blocks. |

### `disabled_mcp_tools`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `disabled_mcp_tools` | `map<string, string[]>` | `yes` | `user` | Per-server MCP tool deny lists keyed by server name. |

### `doom_loop_recovery`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `doom_loop_recovery.enabled` | `boolean` | `yes` | `user` | Resample confident tool-call loops; set false to disable. |

### `endpoints`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `endpoints.cli_chat_proxy_base_url` | `string` | `pin` | `user` | Session-service API base URL. |
| `endpoints.deployment_key` | `string` | `pin` | `user` | Management key for enterprise deployments. Also FUIGO_DEPLOYMENT_KEY. |
| `endpoints.feedback_base_url` | `string` | `yes` | `user` | Where feedback submissions go. Also FUIGO_FEEDBACK_BASE_URL. |
| `endpoints.managed_config_url` | `string` | `yes` | `user` | Override managed config endpoint. Also FUIGO_MANAGED_CONFIG_URL. |
| `endpoints.models_base_url` | `string` | `pin` | `user` | Custom inference base URL. Also FUIGO_MODELS_BASE_URL. |
| `endpoints.models_list_url` | `string` | `pin` | `user` | Override model-list URL. Also FUIGO_MODELS_LIST_URL. Alias `models_endpoint`. |
| `endpoints.trace_upload_bucket` | `string` | `yes` | `user` | Direct gs:// or s3:// bucket for traces; bypasses the proxy. Also FUIGO_TRACE_UPLOAD_BUCKET. |
| `endpoints.trace_upload_credentials` | `string` | `yes` | `user` | Inline GCS service-account JSON or AWS credentials for that bucket; wins over `trace_upload_credentials_file` and has no environment variable. |
| `endpoints.trace_upload_credentials_file` | `string (path)` | `yes` | `user` | Path to a GCS service-account JSON or AWS credentials file for that bucket. Also FUIGO_TRACE_UPLOAD_CREDENTIALS_FILE. |
| `endpoints.trace_upload_endpoint_url` | `string` | `yes` | `user` | Custom S3-compatible endpoint for s3:// bucket uploads. Also FUIGO_TRACE_UPLOAD_ENDPOINT_URL. |
| `endpoints.trace_upload_region` | `string` | `yes` | `user` | AWS region for s3:// bucket uploads; default us-east-1. Also FUIGO_TRACE_UPLOAD_REGION. |
| `endpoints.trace_upload_url` | `string` | `pin` | `user` | Proxy destination for traces when no direct bucket is set. Also FUIGO_TRACE_UPLOAD_URL. |
| `endpoints.fuigo_api_base_url` | `string` | `pin` | `user` | Public Ferrox Labs API base. Also FUIGO_API_BASE_URL. |

### `features`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `features.active_agent_messages` | `boolean` | `pin` | `user` | Enable or disable `active_agent_messages`. Default false. Also `FUIGO_ACTIVE_AGENT_MESSAGES`. |
| `features.ask_user_question` | `boolean` | `pin` | `user` | Enable or disable `ask_user_question`. Default true. Also `FUIGO_ASK_USER_QUESTION`. |
| `features.auto_wake` | `boolean` | `pin` | `user` | Enable or disable `auto_wake`. Default true. Also `FUIGO_AUTO_WAKE`. |
| `features.backend_tools` | `boolean` | `pin` | `user` | Enable or disable `backend_tools`. Default true. Also `FUIGO_BACKEND_SEARCH`. |
| `features.campaigns` | `boolean` | `yes` | `user` | Enable remote campaign patches. `FUIGO_CAMPAIGNS=0` still disables even when requirements set this true. |
| `features.cancel_rewind` | `boolean` | `pin` | `user` | Enable or disable `cancel_rewind`. Default true. Also `FUIGO_CANCEL_REWIND`. |
| `features.codebase_indexing` | `boolean / string[]` | `pin` | `user` | Codebase graph indexing; true indexes git repos, or pass include/exclude globs. |
| `features.compaction_detail` | `none / minimal / balanced / verbose` | `yes` | `user` | Verbatim detail level for `segments` compaction. Also FUIGO_COMPACTION_DETAIL. |
| `features.compaction_mode` | `summary / transcript / segments` | `yes` | `user` | Compaction strategy. Also FUIGO_COMPACTION_MODE. |
| `features.compaction_tool_choice` | `string` | `yes` | `user` | Tool-choice hint used during compaction. |
| `features.compaction_verbatim_input` | `boolean` | `pin` | `user` | Enable or disable `compaction_verbatim_input`. Default true. Also `FUIGO_COMPACTION_VERBATIM_INPUT`. |
| `features.feedback` | `boolean` | `pin` | `user` | Enable or disable `feedback`. Default true. Also `FUIGO_FEEDBACK_ENABLED`. |
| `features.feedback_trace_card` | `boolean` | `pin` | `user` | Show a trace-upload consent question after `/feedback`. Default false. Also `FUIGO_FEEDBACK_TRACE_CARD`. |
| `features.idle_compaction` | `boolean` | `pin` | `user` | Compact a session of 200,000 tokens or more in the background after five idle minutes, so the next turn does not resend it cold. Never runs in headless, non-interactive or subagent sessions; a failed attempt turns it off for the session. Default true. Also `FUIGO_IDLE_COMPACTION`. |
| `features.image_edit` | `boolean` | `pin` | `user` | Set to false to remove `image_edit` from agents and subagents. |
| `features.image_edit_model_override` | `string` | `yes` | `user` | Imagine model id for image_edit. |
| `features.image_gen` | `boolean` | `pin` | `user` | Enable image_gen / `/imagine`. |
| `features.image_gen_model_override` | `string` | `yes` | `user` | Imagine model id for image_gen. Empty defers to the remotely configured default. |
| `features.lsp_tools` | `boolean` | `pin` | `user` | Enable or disable `lsp_tools`. Default false. Also `FUIGO_LSP_TOOLS`. |
| `features.managed_config` | `boolean` | `yes` | `user` | Fetch managed_config.toml and requirements.toml from the deployment. |
| `features.mcp_auto_restart` | `boolean` | `yes` | `user` | Auto-restart private stdio MCP servers up to three times between healthy runs. After exhaustion, one try is due after 60 seconds or on explicit refresh. Also FUIGO_MCP_AUTO_RESTART. |
| `features.mcp_liveness_watchers` | `boolean` | `yes` | `user` | Poll MCP transports and push server_status updates. Emergency kill switch when false. |
| `features.mcp_push_server_status` | `boolean` | `yes` | `user` | Pager subscribes to MCP server_status push. Process env FUIGO_MCP_PUSH_SERVER_STATUS wins at launch. |
| `features.mcp_recursive_config_watch` | `boolean` | `yes` | `user` | Watch `<cwd>/` and `<cwd>/.fuigo/` for project MCP config edits. Name is a misnomer; watches are non-recursive. |
| `features.non_git_warning` | `boolean` | `yes` | `user` | Show a blocking warning when Fuigo starts outside a Git repository. |
| `features.peer_messaging` | `boolean` | `pin` | `user` | Named sessions that message each other, on one machine. Default true (since 1.0.53; set it to false for the earlier behaviour). Also `FUIGO_PEER_MESSAGING`. A repository's own config file and a server-delivered campaign cannot turn it on. See [Named Sessions](28-named-sessions.md). |
| `features.remote_control` | `boolean` | `pin` | `user` | Phone remote control. Not used in this release. Default false. Also `FUIGO_REMOTE`. See [Phone remote control](#phone-remote-control). |
| `features.machine_peers` | `boolean` | `pin` | `user` | Messages between your own machines. Default false. Also `FUIGO_MACHINE_PEERS`. |
| `features.remember_mode` | `boolean` | `—` | `—` | Remember the last permission mode across sessions. Read from user `config.toml` only. |
| `features.remote_fetch` | `boolean` | `pin` | `fleet` | Pin remote model-catalog and asset fetch. Managed wins over the user file when both set. |
| `features.repo_status_in_system_prompt` | `boolean` | `pin` | `user` | Enable or disable `repo_status_in_system_prompt`. Default true. Also `FUIGO_REPO_STATUS_IN_SYSTEM_PROMPT`. |
| `features.rewind_shell_snapshots` | `boolean` | `pin` | `user` | Enable or disable `rewind_shell_snapshots`. Default false. Also `FUIGO_REWIND_SHELL_SNAPSHOTS`. |
| `features.session_recap` | `boolean` | `pin` | `user` | Enable or disable `session_recap`. Default true. Also `FUIGO_SESSION_RECAP`. |
| `features.dashboard_registry` | `boolean` | `pin` | `user` | List this Fuigo's sessions on other same-user dashboards (`/dashboard`), which can also stop a turn here. Separate from peer messaging: with only this on, nothing is sent or delivered. Default true for interactive sessions (the TUI and the leader); headless runs, `fuigo agent stdio` and `fuigo agent serve` are listed only when this is set to true. Also `FUIGO_DASHBOARD_REGISTRY`. False hides this process from other dashboards. |
| `features.session_search` | `boolean` | `pin` | `user` | Enable or disable `session_search`. Default true. Also `FUIGO_SESSION_SEARCH`. |
| `features.subagent_model_inheritance` | `boolean` | `pin` | `user` | Every subagent uses the parent model: the `task` tool no longer offers a `model` argument and refuses one. Default false. Also `FUIGO_SUBAGENT_MODEL_INHERITANCE`. Applies to sessions started after the change. |
| `features.subagent_worktree_snapshot` | `boolean` | `pin` | `user` | Enable or disable `subagent_worktree_snapshot`. Default false. Also `FUIGO_SUBAGENT_WORKTREE_SNAPSHOT`. |
| `features.support_permission` | `boolean` | `yes` | `user` | Allow the agent to ask permission for tool executions. |
| `features.telemetry` | `boolean / session_metrics / off` | `pin` | `user` | Product telemetry mode. Enterprise default is off. |
| `features.terminal_theme` | `boolean` | `pin` | `user` | Reveal the transparent `terminal` theme in `/theme` and the settings chooser. Default false. Also `FUIGO_TERMINAL_THEME`. |
| `features.title_refresh` | `boolean` | `pin` | `user` | Early-session auto-title refresh. It inherits the `turn_summary` setting unless set separately. Pin this in requirements to beat FUIGO_TITLE_REFRESH. |
| `features.turn_summary` | `boolean` | `pin` | `user` | The terminal requests a summary when the dashboard or an expanded session card can show it. [ACP hosts](15-agent-mode.md) receive it after each turn if they ask for it. `true` makes it for every interactive client, `false` for none. Also `FUIGO_TURN_SUMMARY`. |
| `features.two_pass_compaction` | `boolean` | `pin` | `user` | Enable or disable `two_pass_compaction`. Default true. Also `FUIGO_TWO_PASS_COMPACTION`. |
| `features.code_mode` | `boolean` | — | `user` | Enable the experimental `batch_tools` tool. Default `false`. `FUIGO_CODE_MODE` overrides the file setting. |
| `features.video_gen` | `boolean` | `pin` | `user` | Enable video tools / `/imagine-video`. |
| `features.voice_mode` | `boolean` | `pin` | `user` | Enable or disable `voice_mode`. Default true. Also `FUIGO_VOICE_MODE`. |
| `features.web_fetch` | `boolean` | `pin` | `user` | Enable or disable `web_fetch`. Default false. Also `FUIGO_WEB_FETCH`. |
| `features.write_file` | `boolean` | `pin` | `user` | Enable or disable `write_file`. Default true. Also `FUIGO_WRITE_FILE`. |
| `features.zdr_access_enabled` | `boolean` | `pin` | `user` | Advertise ZDR-incompatible tools when the team is on Zero Data Retention. Also `FUIGO_ZDR_ACCESS_ENABLED`. |

### `feedback`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `feedback.user.command` | `string` | `yes` | `user` | Shell command that prints name and email JSON for feedback submissions. |
| `feedback.user.email` | `string[]` | `yes` | `user` | Sources for the feedback author email (`git_email` or a literal). |
| `feedback.user.name` | `string[]` | `yes` | `user` | Sources for the feedback author name (`os_user` or a literal). |

### `flux_forwarder`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `flux_forwarder` | `string` | `no` | `user` | [Local Flux forwarder](05-configuration.md#local-flux-forwarder). HTTP(S) base URL on `127.0.0.0/8` or `[::1]` only. Fuigo bypasses proxies for this origin. Read at startup from owner or managed config only. Defaults to unset. |

### `goal`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `goal.enabled` | `boolean` | `yes` | `user` | Enable `/goal`. Setting this to false also removes `update_goal` from agents and subagents. |

### `fuigo_com_config`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `fuigo_com_config` | `table` | `yes` | `user` | Fuigo.com websocket and OAuth/OIDC settings. `[auth]` is an alias. |
| `fuigo_com_config.auth_provider_command` | `string` | `yes` | `user` | External auth binary; stdout is the token. Also FUIGO_AUTH_PROVIDER_COMMAND. |
| `fuigo_com_config.auth_provider_label` | `string` | `yes` | `user` | Login button label for an external auth provider. Also FUIGO_AUTH_PROVIDER_LABEL. |
| `fuigo_com_config.auth_token_ttl` | `number` | `yes` | `user` | Token TTL in seconds for providers that return a bare token. Also FUIGO_AUTH_TOKEN_TTL. |
| `fuigo_com_config.disable_api_key_auth` | `boolean` | `pin` | `user` | Refuse API-key auth so only the deployment IdP can log in. Also FUIGO_DISABLE_API_KEY_AUTH. |
| `fuigo_com_config.force_login_team_uuid` | `string / string[]` | `pin` | `user` | Require login to this team UUID, or any of an array; empty array fails closed. Also FUIGO_FORCE_LOGIN_TEAM_ID. |
| `fuigo_com_config.fuigo_ws_origin` | `string` | `yes` | `user` | Origin of a first-party web-login backend. Fuigo ships it empty, so no web login is offered unless an operator sets one. Also FUIGO_WS_ORIGIN. |
| `fuigo_com_config.fuigo_ws_url` | `string` | `yes` | `user` | Relay websocket URL. Also FUIGO_WS_URL. |
| `fuigo_com_config.oauth2` | `table` | `yes` | `user` | OAuth2 provider used when enterprise OIDC is unset. |
| `fuigo_com_config.oauth2.client_id` | `string` | `yes` | `user` | OAuth2 client id. Also FUIGO_OAUTH2_CLIENT_ID. |
| `fuigo_com_config.oauth2.issuer` | `string` | `yes` | `user` | OAuth2 issuer URL. Also FUIGO_OAUTH2_ISSUER. |
| `fuigo_com_config.oauth2.principal_id` | `string` | `yes` | `user` | Required principal id when `principal_type` is set. Also FUIGO_OAUTH2_PRINCIPAL_ID. |
| `fuigo_com_config.oauth2.principal_type` | `string` | `yes` | `user` | Token principal type, such as Team. Also FUIGO_OAUTH2_PRINCIPAL_TYPE. |
| `fuigo_com_config.oauth2.referrer` | `string` | `yes` | `user` | Referrer for OAuth usage attribution. Also FUIGO_OAUTH2_REFERRER. |
| `fuigo_com_config.oauth2.scopes` | `string[]` | `yes` | `user` | OAuth2 scopes. Also FUIGO_OAUTH2_SCOPES. |
| `fuigo_com_config.oidc` | `table` | `yes` | `user` | Customer OIDC identity-provider settings. |
| `fuigo_com_config.oidc.audience` | `string` | `yes` | `user` | Optional OIDC audience. Also FUIGO_OIDC_AUDIENCE. |
| `fuigo_com_config.oidc.client_id` | `string` | `yes` | `user` | OIDC client id. Also FUIGO_OIDC_CLIENT_ID. |
| `fuigo_com_config.oidc.issuer` | `string` | `yes` | `user` | OIDC issuer URL. Also FUIGO_OIDC_ISSUER. |
| `fuigo_com_config.oidc.scopes` | `string[]` | `yes` | `user` | OIDC scopes. Also FUIGO_OIDC_SCOPES. |
| `fuigo_com_config.preferred_method` | `api_key / oidc` | `yes` | `user` | Pin automatic auth to one method with no fallthrough. |
| `fuigo_com_config.token_header` | `string` | `yes` | `user` | Header name that carries the CLI auth token; default `xai-grok-cli`. |

### `harness`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `harness.block_for_upload` | `boolean` | `yes` | `user` | Block turn end until the workspace snapshot upload finishes. |
| `harness.disable_workspace_teleport` | `boolean` | `pin` | `user` | Kill switch for per-turn workspace snapshots. |

### `hints`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `hints.fork_worktree_mode` | `ask / always / never` | `yes` | `user` | Whether `/fork` offers a worktree. |
| `hints.new_session_worktree_mode` | `ask / always / never` | `yes` | `user` | Whether `/new` offers a worktree. |

### `hooks`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `hooks.<event>` | `array of tables` | `yes` | `user` | Matcher groups for a lifecycle event such as PreToolUse or Stop. See Hooks. |
| `hooks.<event>[].hooks[].command` | `string` | `yes` | `user` | Command to run for this hook. `$VAR` is not expanded at load. |
| `hooks.<event>[].hooks[].type` | `command` | `yes` | `user` | Hook handler type. Command hooks are supported. |
| `hooks.<event>[].matcher` | `string` | `yes` | `user` | Tool-name matcher for this hook group. |

### `limits`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `limits.failover_model` | `string` | `yes` | `user` | Optional model ID on another provider. A workflow can send its conversation there for one retry. The pager offers the switch with F7. Project files and `FUIGO_CONFIG` cannot set it. |
| `limits.max_auto_wait_hours` | `number` | `yes` | `user` | Maximum wait for a workflow to resume automatically after a limit. Defaults to 12 hours. An unknown or later reset leaves it paused for `/workflow resume`. |

A paused workflow survives a restart. Automatic resume requires a trusted folder and waits for a new user turn if the parent is blocked. In an interactive session, F6 queues “continue” for a known reset time. Quitting the pager cancels that timer.

### `managed_mcps`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `managed_mcps.enabled` | `boolean` | `pin` | `user` | Fetch managed MCP configs at startup. Also FUIGO_MANAGED_MCPS_ENABLED. |
| `managed_mcps.gateway_tools_enabled` | `boolean` | `yes` | `user` | Expose managed MCP gateway tools. Also FUIGO_MANAGED_MCP_GATEWAY_TOOLS_ENABLED. |

### `marketplace`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `marketplace.sources` | `array of tables` | `yes` | `user` | `[[marketplace.sources]]` plugin marketplace repos. |

### `mcp`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `mcp.lazy_start` | `boolean` | `yes` | `user` | Start local MCP servers with cached tools on first use. Defaults to `false`. |
| `mcp.max_output_bytes` | `number` | `yes` | `user` | Cap MCP tool output size in bytes. Project files may set this. |

### `mcp_servers`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `mcp_servers.<name>.args` | `string[]` | `yes` | `user` | `[mcp_servers.<name>]` `args` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.bearer_token_env_var` | `string` | `yes` | `user` | `[mcp_servers.<name>]` `bearer_token_env_var` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.bearer_token_file` | `string` | `no` | `user` | `[mcp_servers.<name>]` `bearer_token_file` on an HTTP MCP server: path (absolute or `~/`) of an owner-only file (mode 0600 or 0400, at most 16 KiB, not a symlink) holding the bearer token, read again for every request. Honoured only in your own `config.toml`, and only while the merged server entry equals your own (a higher layer that changes `url`, `headers` or auth drops it, with a warning); ignored with a warning elsewhere; campaigns cannot set it. `$VAR` in the path is not expanded; the token must be at least 16 characters. Not supported on Windows. See the MCP chapter. |
| `mcp_servers.<name>.command` | `string` | `yes` | `user` | `[mcp_servers.<name>]` `command` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.cwd` | `string` | `yes` | `user` | `[mcp_servers.<name>]` `cwd` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.enabled` | `boolean` | `yes` | `user` | `[mcp_servers.<name>]` `enabled` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.env` | `table` | `yes` | `user` | `[mcp_servers.<name>]` `env` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.expose_image_base64` | `boolean` | `yes` | `user` | `[mcp_servers.<name>]` `expose_image_base64` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.lazy` | `boolean` | `yes` | `user` | `[mcp_servers.<name>]` `lazy`: start a stdio server on its first tool call once its tool list is cached. |
| `mcp_servers.<name>.headers` | `table` | `yes` | `user` | `[mcp_servers.<name>]` `headers` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.headers_helper` | `string` | `yes` | `user` | `[mcp_servers.<name>]` `headers_helper` on an HTTP or SSE MCP server: a command that prints the request headers as one JSON object. See [Headers from a command](07-mcp-servers.md#headers-from-a-command). |
| `mcp_servers.<name>.headersHelper` | `string` | `yes` | `user` | Same as `headers_helper`, in the camelCase spelling used by imported MCP files. |
| `mcp_servers.<name>.oauth` | `table` | `yes` | `user` | `[mcp_servers.<name>]` `oauth` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.oauth_client_id` | `string` | `yes` | `user` | `[mcp_servers.<name>]` `oauth_client_id` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.oauth_client_secret_env_var` | `string` | `yes` | `user` | `[mcp_servers.<name>]` `oauth_client_secret_env_var` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.oauth_scopes` | `string[]` | `yes` | `user` | `[mcp_servers.<name>]` `oauth_scopes` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.setup` | `table` | `yes` | `user` | `[mcp_servers.<name>]` `setup` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.share` | `boolean` | `—` | `user` | `[mcp_servers.<name>]` `share = true` in your own `~/.fuigo/config.toml` lets sessions on one agent host use one process of this local stdio server. Off by default; ignored in project, managed, imported and remote definitions. See [Share a local server between sessions](07-mcp-servers.md#share-a-local-server-between-sessions). |
| `mcp_servers.<name>.startup_timeout_sec` | `number` | `yes` | `user` | `[mcp_servers.<name>]` `startup_timeout_sec` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.tool_timeout_sec` | `number` | `yes` | `user` | `[mcp_servers.<name>]` `tool_timeout_sec` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.tool_timeouts` | `table` | `yes` | `user` | `[mcp_servers.<name>]` `tool_timeouts` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.type` | `string` | `yes` | `user` | `[mcp_servers.<name>]` `type` on a stdio or HTTP MCP server. |
| `mcp_servers.<name>.url` | `string` | `yes` | `user` | `[mcp_servers.<name>]` `url` on a stdio or HTTP MCP server. |

### `memory`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `memory.enabled` | `boolean` | `pin` | `user` | Cross-session memory master switch. Also FUIGO_MEMORY. |

### `model`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `model.<id>` | `table` | `yes` | `user` | Per-model override or BYOK definition. Prefer `env_key` over inline `api_key`. |
| `model.<id>.agent_type` | `string` | `yes` | `user` | Agent definition type associated with this model. |
| `model.<id>.api_backend` | `chat_completions / responses / messages` | `yes` | `user` | Wire protocol for this model. |
| `model.<id>.api_base_url` | `string` | `yes` | `user` | Alternate API base used with the Flux key (`FUIGO_API_KEY`, else `FUIGO_CODE_API_KEY`, else `FLUX_API_KEY`). |
| `model.<id>.api_key` | `string` | `yes` | `user` | Inline API key. Prefer `env_key`. Not a secret to put in a shared repo. |
| `model.<id>.auth_provider` | `string` | `yes` | `user` | Name of a `[auth_provider.<name>]` helper that mints this model's bearer token. |
| `model.<id>.auto_compact_threshold_percent` | `integer` | `yes` | `user` | Per-model auto-compact threshold (0-100). |
| `model.<id>.base_url` | `string` | `yes` | `user` | Provider endpoint base URL. |
| `model.<id>.compaction_at_tokens` | `number / table` | `yes` | `user` | Token threshold that triggers compaction for this model. |
| `model.<id>.compactions_remaining` | `string / table` | `yes` | `user` | How compaction leftover context is sent. Alias `send_compactions_remaining`. |
| `model.<id>.context_window` | `number` | `yes` | `user` | Context window tokens; drives auto-compact timing. |
| `model.<id>.context_windows` | `array<number>` | `yes` | `user` | Context window sizes `/context-window` can select (at most 16, each 1 to 16,000,000 tokens). |
| `model.<id>.max_request_bytes` | `number` | `yes` | `user` | Provider request-body cap that inline images are evicted to stay under. Unset inherits the `[model_providers.<id>]` value, then the `api_backend` default: 30 MB for `messages`, 50 MiB otherwise. |
| `model.<id>.notice` | `string` or `table` | `yes` | `user` | Short plain-text message (at most 160 characters, one line) shown in a banner above the prompt while the model is selected; the table form takes `text`, `severity` (`info`, `warning`, `critical`) and `label`. Sent to ACP clients as `_meta.notice`. |
| `model.<id>.description` | `string` | `yes` | `user` | Optional description shown in the picker. |
| `model.<id>.env_http_headers` | `map<string,string>` | `yes` | `user` | HTTP headers populated from environment variables when set. |
| `model.<id>.env_key` | `string / string[]` | `yes` | `user` | Environment variable name(s) holding the provider API key. |
| `model.<id>.extra_headers` | `map<string,string>` | `yes` | `user` | Per-request headers for this model. |
| `model.<id>.hidden` | `boolean` | `yes` | `user` | Hide this model from the picker. Still usable via `-m`. |
| `model.<id>.inference_idle_timeout_secs` | `number` | `yes` | `user` | Idle timeout for streaming inference on this model. |
| `model.<id>.max_completion_tokens` | `number` | `yes` | `user` | Per-model max completion tokens. |
| `model.<id>.max_retries` | `number` | `yes` | `user` | Attempts for an inference request, counting the first. `FUIGO_MAX_RETRIES` overrides it. Fully empty replies get at most three attempts. Chat Completions replies with only reasoning can get six attempts and a final nudge unless retries are disabled. Use `FUIGO_MAX_SENDS_PER_STEP` for one ceiling across all attempts. |
| `model.<id>.model` | `string` | `yes` | `user` | Model id sent to the API. |
| `model.<id>.model_family` | `string` | `yes` | `user` | Family id used for compaction and capability grouping. |
| `model.<id>.model_provider` | `string` | `yes` | `user` | Named `[model_providers.<name>]` provider id for this model. |
| `model.<id>.name` | `string` | `yes` | `user` | Label shown in the model picker. |
| `model.<id>.prompt_cache_ttl` | `5m / 1h` (messages), `in_memory / 24h` (responses) | `yes` | `user` | How long the provider keeps this model's cached prompt. Unset sends nothing. A value the model's backend does not take is ignored with a warning. Not read from project files or `FUIGO_CONFIG`. |
| `model.<id>.query_params` | `map<string,string>` | `yes` | `user` | Extra query parameters on this model's requests. |
| `model.<id>.reasoning_effort` | `string` | `yes` | `user` | Deprecated per-model effort; prefer `reasoning_efforts`. |
| `model.<id>.reasoning_efforts` | `array of tables` | `yes` | `user` | Allowed reasoning-effort values for this model. |
| `model.<id>.show_model_fingerprint` | `boolean` | `yes` | `user` | Show the provider model fingerprint in the UI when present. |
| `model.<id>.stream_tool_calls` | `boolean` | `yes` | `user` | Per-model tool-call streaming request shape. |
| `model.<id>.supported_in_api` | `boolean` | `yes` | `user` | Whether this catalog entry is offered as a public API model. |
| `model.<id>.supports_backend_search` | `boolean` | `yes` | `user` | Whether the endpoint supports Fuigo-hosted server-side search tools. |
| `model.<id>.programmatic_tool_calling` | `boolean` | `yes` | `user` | Opt an OpenAI Responses model (GPT-5.6+) into programmatic tool calling: the model can batch client tool calls inside a hosted program. Default `false`; `FUIGO_PROGRAMMATIC_TOOL_CALLING=1|0` overrides every entry. |
| `model.<id>.supports_reasoning_effort` | `boolean` | `yes` | `user` | Deprecated; prefer `reasoning_efforts`. |
| `model.<id>.system_prompt_label` | `string` | `yes` | `user` | Per-model system-prompt identity label. |
| `model.<id>.temperature` | `number` | `yes` | `user` | Per-model sampling temperature. |
| `model.<id>.top_p` | `number` | `yes` | `user` | Per-model top_p. |
| `model.<id>.use_concise` | `boolean` | `yes` | `user` | Use the concise tool-description pack for this model. |

`FUIGO_MAX_SENDS_PER_STEP=N` limits provider requests for one model answer, including the first request. The limit is at least 1, so `0` and `1` both allow a single send. Running a tool starts a fresh count. Dropping a cut-off tool call does not. Each `/btw` question and goal evaluation has its own count. Retries after errors, interrupted streams, sign-in or rate-limit waits, empty replies, thinking-only nudges, doom-loop resampling and automatic compaction all share the count. A summary must leave one send for the answer. A typed `/compact` or an idle summary has its own count, which covers the whole run. A 413 can still trigger a smaller request with pictures omitted inside this limit, even with a low `FUIGO_MAX_RETRIES`.

For example, `4` allows a 502, a 413, a summary and the answer. With `3`, the same two errors leave too little room for a summary, so the step ends with the 413. The setting is environment-only. Unset or invalid values keep the existing retry rules.

After a stream breaks following text, reasoning or tool-call output, the sampler, session and agent recovery share at most two more requests for that answer. Every subsequent request uses that allowance, including loop recovery and media batch resampling. The allowance resets when the answer enters conversation history. A provider retry veto or unavailable model ends recovery immediately. Empty replies, think-only replies and detected loops retain their own retry budgets within the shared limits.

Before any output arrives, an interactive terminal turn with no send limits can retry an overloaded model for up to six minutes from the first request, with at most 15 sends. Hosted and non-interactive clients and sessions with explicit send limits keep the three-minute window. Fuigo waits the full `Retry-After` delay for overloads, up to 120 seconds. If the delay would run past the window, the turn ends without another send. You can cancel while `Retrying` is shown.

### `model_providers`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `model_providers.<name>` | `table` | `yes` | `user` | Named custom model provider definition. |

### `models`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `models.agent_type` | `string` | `yes` | `user` | Fallback agent_type for models without a per-model override. |
| `models.allowed_models` | `string[]` | `pin` | `user` | Glob allowlist for the model picker, default, and `-m`. Empty means no restriction. A `requirements.toml` pin replaces the user's list (it matches model ids, not your `[model.*]` names), and choosing a model outside it is refused everywhere (`-m`, `/model`, ACP `session/set_model`, the configured default, and subagent models from `[subagents.models]`, agent definitions, goal/persona overrides and resume). A pinned value that is not a list of strings allows no model. |
| `models.default` | `string` | `yes` | `user` | Model used for new sessions. Also `FUIGO_DEFAULT_MODEL`, `--model`, `-m`, which win over a value in `requirements.toml`; to restrict the choice, pin `models.allowed_models`. |
| `models.default_reasoning_effort` | `string` | `yes` | `user` | Default reasoning effort for the default model when the model supports it. |
| `models.disabled_models` | `string[]` | `yes` | `user` | Remove these model IDs from the catalog. Wins over `hidden_models`. |
| `models.extra_headers` | `map<string,string>` | `yes` | `user` | Request headers applied to every model; per-model keys win. |
| `models.hidden_models` | `string[]` | `yes` | `user` | Hide these model IDs from the picker; `-m` can still select them. |
| `models.image_description` | `string` | `yes` | `user` | Vision model used to transcribe user-supplied images. |
| `models.inference_idle_timeout_secs` | `number` | `yes` | `user` | Global idle timeout for streaming inference when a model leaves it unset. |
| `models.max_completion_tokens` | `number` | `yes` | `user` | Global max completion tokens default when a model leaves it unset. |
| `models.max_retries` | `number` | `yes` | `user` | Global inference retry default when a model leaves it unset. The empty-response cap under `model.<id>.max_retries` applies. |
| `models.prompt_cache_key` | `boolean` | `yes` | `user` | Send `prompt_cache_key` (the session id) on Chat Completions to every endpoint. Default `false`: only Flux gets it there, because some servers reject unknown fields. |
| `models.prompt_suggestion` | `string` | `yes` | `user` | Model pin for next-prompt ghost text. Unset falls through remote, then the session model. |
| `models.session_summary` | `string` | `yes` | `user` | Model used for session titles and summaries. |
| `models.stream_tool_calls` | `boolean` | `yes` | `user` | Global tool-call streaming request shape; some BYOK endpoints need false. |
| `models.temperature` | `number` | `yes` | `user` | Global sampling temperature default when a model leaves it unset. |
| `models.top_p` | `number` | `yes` | `user` | Global top_p default when a model leaves it unset. |
| `models.web_search` | `string` | `yes` | `user` | Model used by the client `web_search` tool. Also `FUIGO_WEB_SEARCH_MODEL`, which wins over a value in `requirements.toml`. |

### `network`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `network.use_system_proxy` | `boolean` | `yes` | `user` | Use the macOS or Windows proxy settings when no proxy environment variable is set (default `false`). Not read from project files or `FUIGO_CONFIG`. |

### `path_not_found_hints`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `path_not_found_hints` | `boolean` | `yes` | `user` | Enrich path-not-found errors with CWD reminders and similar-name suggestions. |

### `paths`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `paths.extra_rule_dirs` | `string[]` | `yes` | `user` | More rule directories (each contains `*.md`). |
| `paths.extra_skill_dirs` | `string[]` | `yes` | `user` | More skill directories (each contains `<skill>/SKILL.md`). |

### `peer`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `peer.inbound` | `accept / hold / refuse` | `—` | `user` | What this session does with a message from another session (needs `features.peer_messaging`). Any difference between the sender's and the receiver's permission mode holds the message for you, whatever this says. Default `accept`. Not yet read from the file; a host sets it on the session. |

### `permission`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `permission.allow` | `string[]` | `yes` | `user` | Compact allow rules such as `Bash(git *)`. Deny beats ask beats allow. Project files may set this. |
| `permission.ask` | `string[]` | `yes` | `user` | Compact ask rules. Project files may set this. |
| `permission.block_writes_outside_working_directories` | `boolean` | `yes` | `user` | Refuse shell and file-tool writes outside the working directories (the session folder, its git root, the temp folders and `additionalDirectories`) in every mode. Any layer can turn it on; none can turn it off. Same as Claude's `permissions.blockWritesOutsideWorkingDirectories`. Writes by other programs need a sandbox profile. Default `false`. |
| `permission.deny` | `string[]` | `yes` | `user` | Compact deny rules. Project files may set this. |
| `permission.rules` | `array of tables` | `yes` | `user` | Verbose action/tool/pattern object rules. Project files may set this. |

### `plugins`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `plugins.disabled` | `string[]` | `yes` | `user` | Plugin IDs to discover but not load. Project files may set this. |
| `plugins.enabled` | `string[]` | `yes` | `user` | Plugin IDs to enable; needed for project plugins that default off. |
| `plugins.paths` | `string[]` | `yes` | `user` | Additional plugin directories. Project files may set this when the folder is trusted. |

### `privacy`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `privacy.privacy_banner_acked` | `string` | `—` | `—` | RFC 3339 UTC timestamp when the local privacy banner was dismissed. The pager reads user `config.toml` only. |

### `relay`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `relay.enabled` | `boolean` | `yes` | `user` | Enable session relay sync. |
| `relay.trusted_origins` | `string[]` | `—` | `—` | Origins (`https://host[:port]`) of relays FluxRouter does not operate that `agent headless` / `agent leader` may connect to and that TUI session sharing (`[relay] enabled`) may sync a session to. Such a relay drives the agent like a local client (and sync sends it the session transcript); see [Agent mode](15-agent-mode.md). Read from the user `config.toml` only; project files, `FUIGO_CONFIG`, managed and requirements files cannot set it. Also FUIGO_TRUSTED_RELAY_ORIGINS. |

### `sandbox`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `sandbox.auto_allow_bash` | `boolean` | `pin` | `user` | Skip bash permission prompts when a sandbox profile is active. Also FUIGO_SANDBOX_AUTO_ALLOW_BASH. |
| `sandbox.profile` | `off / workspace / devbox / read-only / strict / minimal / string` | `pin` | `user` | Filesystem sandbox profile. Also `--sandbox` and FUIGO_SANDBOX. |

A user-global `[profiles.minimal]` in `$FUIGO_HOME/sandbox.toml` wins over the built-in `minimal` when selecting a profile (reported once as a stderr WARNING naming the shadowed built-in); without that definition, selection uses the built-in. Project definitions using built-in names (including aliases) are ignored with a stderr WARNING naming the file and asking you to rename the profile. Other project names and other built-in names retain their precedence. `extends` requires a built-in base, so a shadowed custom `minimal` cannot be inherited.

Custom profile definitions live separately in `sandbox.toml`, under `[profiles.<name>]`. Their typed fields are `extends` (built-in name; default `workspace`), `restrict_network` (boolean), `workspace_write` (boolean), and `read_only`, `read_write`, `deny` (string arrays). `workspace_write = true` grants launch-folder writes; `false` makes the launch tree read-only, including beneath writable temp/parent grants. Omission preserves the base unchanged: `workspace`, `devbox`, and `strict` grant launch writes; `read-only` omits that grant; `minimal` explicitly denies them. Keep state and scratch outside a read-only launch folder. Fuigo warns at startup if its sessions directory resolves inside that folder, and continues starting. Wrong boolean types produce a parse warning; unknown custom profile keys are ignored with a stderr warning naming each key. See [Sandbox Mode](18-sandbox.md#custom-profiles) for inheritance, path precedence, and platform details.

### `session`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `session.auto_compact_max_tokens` | `integer` | `yes` | `user` | Auto-compact token cap. Defaults to 400,000 for interactive sessions. Set to 0 to disable. |
| `session.auto_compact_threshold_percent` | `integer` | `yes` | `user` | Auto-compact when context usage reaches this percent (0–100). |
| `session.load_envrc` | `boolean` | `yes` | `user` | Inject `.envrc` variables into bash. |

`FUIGO_AUTO_COMPACT_MAX_TOKENS` overrides `session.auto_compact_max_tokens`. Both apply to all sessions, even when you set a percentage. The lower threshold wins. Remote and built-in caps apply only to interactive sessions with no percentage set by you through the environment, model or session settings. The cap leaves the model’s context window unchanged.

### `shell_environment_policy`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `shell_environment_policy.exclude` | `string[]` | `yes` | `user` | Env names to drop from bash. Overlay-allowlisted. |
| `shell_environment_policy.ignore_default_excludes` | `boolean` | `yes` | `user` | Skip the built-in env denylist. Overlay-allowlisted. |
| `shell_environment_policy.include_only` | `string[]` | `yes` | `user` | If set, bash inherits only these env names. Overlay-allowlisted. |
| `shell_environment_policy.inherit` | `string` | `yes` | `user` | Which parent env names bash inherits. Overlay-allowlisted; cannot inject values. |
| `shell_environment_policy.set` | `map<string,string>` | `yes` | `user` | Inject env values into bash. Not overlay-allowlisted. |

### `skills`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `skills.disabled` | `string[]` | `yes` | `user` | Skill names to discover but not activate. |
| `skills.paths` | `string[]` | `yes` | `user` | Additional skill directories. |

### `storage`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `storage` | `table` | `yes` | `user` | Local session storage cleanup policy. |

### `subagents`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `subagents.enabled` | `boolean` | `pin` | `user` | Subagent / task tool master switch. Also FUIGO_SUBAGENTS. |
| `subagents.limit_behavior` | `queue / fail` | `yes` | `user` | What to do when the concurrent subagent cap is hit. |
| `subagents.max_concurrent` | `integer` | `yes` | `user` | Max concurrent subagents. |
| `subagents.max_depth` | `integer` | `yes` | `user` | Max nested subagent depth. Default 1 (no nesting); 2 or more turns nesting on. Clamped ≥1. Also FUIGO_SUBAGENTS_MAX_DEPTH. |
| `subagents.max_spawns_per_agent` | `integer` | `yes` | `user` | Spawns one subagent at depth 1 or deeper may make over its life. Default 8; inert at the default `max_depth` of 1. Also FUIGO_SUBAGENTS_MAX_SPAWNS. |
| `subagents.models.<name>` | `string` | `yes` | `user` | Per-subagent model id override. |
| `subagents.toggle.<name>` | `boolean` | `yes` | `user` | Enable or disable an individual subagent type. Omitted agents default on. |

### `telemetry`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `telemetry.otel_enabled` | `boolean` | `yes` | `user` | External OTEL master switch. Also FUIGO_EXTERNAL_OTEL. |
| `telemetry.trace_upload` | `boolean` | `pin` | `user` | Upload session traces. Requirements pin beats user config. |

### `tools`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `tools.disable_zdr_incompatible_tools` | `boolean` | `yes` | `user` | Restrict tools that need Ferrox Labs-hosted output under ZDR. Also FUIGO_DISABLE_ZDR_INCOMPATIBLE_TOOLS. |
| `tools.media_gen.max_parallel_image_gen_calls` | `integer` | `yes` | `user` | Cap parallel image_gen/image_edit calls in one model step. Also FUIGO_MAX_PARALLEL_IMAGE_GEN_CALLS. |
| `tools.media_gen.max_parallel_video_gen_calls` | `integer` | `yes` | `user` | Cap parallel video_gen calls in one model step. Also FUIGO_MAX_PARALLEL_VIDEO_GEN_CALLS. |
| `tools.respect_gitignore` | `boolean` | `pin` | `user` | When true, search and read tools skip gitignored files. Also FUIGO_RESPECT_GITIGNORE. |
| `tools.zdr_video_output_s3` | `table` | `yes` | `user` | Team S3 bucket for ZDR video output. See ZDR Video Storage. |

### `toolset`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `toolset.ask_user_question.timeout_secs` | `number` | `yes` | `user` | Timeout for the ask_user_question tool. |
| `toolset.bash.auto_background_on_timeout` | `boolean` | `yes` | `user` | Background the command when the foreground timeout or a positive `block_until_ms` wait ends (off: the command is stopped). |
| `toolset.bash.default_block_until_ms` | `number` | `yes` | `user` | How long a command blocks, in milliseconds, when the model does not set `block_until_ms` (default: the foreground timeout, 120000; capped at the block ceiling). What happens when the wait ends follows `auto_background_on_timeout`. |
| `toolset.bash.login_shell_capture` | `boolean` | `yes` | `user` | Capture the user's login shell environment for bash. Overlay-allowlisted. |
| `toolset.bash.max_timeout_secs` | `number` | `yes` | `user` | Cap on model-requested foreground timeouts. |
| `toolset.bash.output_byte_limit` | `number` | `yes` | `user` | Max captured bash output in bytes. |
| `toolset.bash.timeout_secs` | `number` | `yes` | `user` | Foreground bash command timeout in seconds. |
| `toolset.screen` | `bool` | `no` | `user` | Offer [computer and browser control](31-computer-control.md) in new terminal sessions. Default `false`. |
| `toolset.disabled` | `string[]` | `yes` | `user` | Built-in tools the model is never offered, sub-agents included. Every layer adds to the list. Overlay-allowlisted. See [Tool configuration](05-configuration.md#tool-configuration). |
| `toolset.file_toolset` | `standard / hashline` | `yes` | `user` | File edit tool scheme. |
| `toolset.web_fetch.allowed_domains` | `string[]` | `yes` | `user` | Domain allowlist override for web_fetch. |
| `toolset.web_fetch.proxy_endpoint` | `string` | `yes` | `user` | Egress proxy URL for web_fetch. Also FUIGO_WEB_FETCH_PROXY. |
| `toolset.web_search.allowed_domains` | `string[]` | `yes` | `user` | Domain allowlist for client web_search. Overlay-allowlisted. |
| `toolset.web_search.excluded_domains` | `string[]` | `yes` | `user` | Domain denylist for client web_search. Overlay-allowlisted. |

### `ui`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `ui.animations` | `boolean` | `yes` | `user` | Master switch for decorative animation (default true). False shows the settled background mark from the first frame, whatever `ui.background_mark_animate` says. |
| `ui.approval_mode` | `string` | `yes` | `user` | Deprecated; use `ui.permission_mode`. |
| `ui.at_picker_outside_workspace` | `boolean` | `yes` | `user` | An `@` path that starts with `/`, `~/` or `../` lists the files in that folder. Set `false` to keep the picker to the workspace. Default `true`. Listing shows names only; attaching a file works as for any `@` path. |
| `ui.auto_dark_theme` | `string` | `yes` | `user` | Theme when `theme = auto` and the OS is dark. |
| `ui.auto_light_theme` | `string` | `yes` | `user` | Theme when `theme = auto` and the OS is light. |
| `ui.background_mark` | `boolean` | `yes` | `user` | Faint dot-matrix Wind mark above the text column of the welcome screen (default true). It takes only the rows the text leaves and never overlaps the text. Hidden under 70x24 (the welcome layout itself starts at 60 columns), when too few rows are spare, with `NO_COLOR`, and while the prompt holds text. |
| `ui.background_mark_animate` | `boolean` | `yes` | `user` | One 3D spin of the background mark when the welcome screen opens, easing to rest with an ember gust (default true). Off shows the settled mark from the first frame. Any key press snaps it to rest. Also off over SSH, with `NO_COLOR`, and when `ui.animations` is false. |
| `ui.cancel_subagents_on_turn_cancel` | `ask / always_stop / always_continue` | `yes` | `user` | What to do with running subagents when cancelling a parent turn. |
| `ui.collapsed_edit_blocks` | `boolean` | `yes` | `user` | Show edits as one-line +N/-M summaries. Also FUIGO_COLLAPSED_EDIT_BLOCKS. |
| `ui.combine_queued_prompts` | `boolean` | `yes` | `user` | Merge consecutive plain follow-ups into one turn. |
| `ui.compact_mode` | `boolean` | `yes` | `user` | Denser message padding. Also `/compact-mode`. |
| `ui.confirm_before_rewind` | `boolean` | `yes` | `user` | Ask before rewinding conversation history. |
| `ui.contextual_hints.image_input` | `boolean` | `yes` | `user` | Clipboard image paste tip when the model accepts images. |
| `ui.contextual_hints.plan_mode` | `boolean` | `yes` | `user` | Suggest plan mode (Shift+Tab) for planning-style prompts. |
| `ui.contextual_hints.send_now` | `boolean` | `yes` | `user` | After queuing a mid-turn follow-up, Enter on an empty prompt sends now. |
| `ui.contextual_hints.small_screen` | `boolean` | `yes` | `user` | Suggest `/compact-mode` on short terminals. |
| `ui.contextual_hints.ssh_wrap` | `boolean` | `yes` | `user` | Recommend `fuigo wrap` when SSH lacks a clipboard sink. |
| `ui.contextual_hints.export_copy` | `boolean` | `yes` | `user` | After three nearby drag-copies, suggest `/copy` and `/export`. |
| `ui.contextual_hints.undo` | `boolean` | `yes` | `user` | Ctrl+Z restores a wiped prompt draft tip. |
| `ui.contextual_hints.word_select` | `boolean` | `yes` | `user` | After double-click with fold/nav selection, point at Word select in settings. |
| `ui.cursor_blink` | `boolean` | `yes` | `user` | Force blinking (true) or steady (false) block cursor. Unset inherits the terminal. |
| `ui.default_selected_permission` | `string` | `yes` | `user` | Preselected approval row on the first prompt of a session. Also FUIGO_DEFAULT_SELECTED_PERMISSION. |
| `ui.disable_bypass_permissions_mode` | `boolean` | `pin` | — | Lock always-approve off for yourself (default false). Read only from your own `$FUIGO_HOME/config.toml`, on every OS: a project `.fuigo/config.toml`, a config passed through environment variables and managed config cannot set or clear it, and console sync does not touch it. Takes effect from the next session start (the hub that authorizes tool calls applies it from the next call); `true` in `requirements.toml` locks it for everyone. |
| `ui.display_refresh.auto_cadence_enabled` | `boolean` | `yes` | `user` | Match stream/scroll cadence to display refresh rate. Also FUIGO_DISPLAY_REFRESH_AUTO_CADENCE. |
| `ui.follow_up_behavior` | `queue / steer` | `yes` | `user` | Mid-turn follow-up routing. |
| `ui.fork_secondary_model` | `string` | `yes` | `user` | Model for the secondary agent when forking. Defaults to the main default model. |
| `ui.group_tool_verbs` | `boolean` | `yes` | `user` | Fold consecutive read, search, list and command tool rows (for example "Ran 3 commands") and subagent rows. Also FUIGO_GROUP_TOOL_VERBS. |
| `ui.hunk_tracker_mode` | `agent_only / all_dirty / off` | `yes` | `user` | File-change hunk tracking. Also FUIGO_HUNK_TRACKER and `--hunk-tracker-mode`. |
| `ui.invert_scroll` | `boolean` | `yes` | `user` | Reverse vertical scroll direction. Also FUIGO_INVERT_SCROLL. |
| `ui.keep_text_selection` | `flash / hold / word_select` | `yes` | `user` | In-app selection: brief flash, hold, or double-click word select. |
| `ui.max_thoughts_width` | `number` | `yes` | `user` | Column width for the thoughts panel (40–500). |
| `ui.mouse_reporting_toggle` | `boolean` | `yes` | `user` | Ctrl+R in scrollback toggles terminal mouse capture. Also FUIGO_MOUSE_REPORTING_TOGGLE. |
| `ui.page_flip_on_send` | `boolean` | `yes` | `user` | Snap the sent prompt to the top of the viewport. |
| `ui.permission_mode` | `default / ask / auto / always-approve` | `yes` | `user` | Default tool-permission behavior. Enterprise locks use requirements.toml. |
| `ui.prompt_suggestions` | `boolean` | `yes` | `user` | Next-prompt ghost text after each turn. Also FUIGO_PROMPT_SUGGESTIONS; a remote kill-switch can disable it fleet-wide. |
| `prompt_suggestions.max_output_tokens` | `number` | `yes` | `user` | Visible-output tokens for the suggestion call; clamped to 16–256, default 64, with a separate reserve for reasoning. Remote-overridable. |
| `prompt_suggestions.temperature` | `number` | `yes` | `user` | Sampling temperature for the suggestion call (default 0.2). Remote-overridable. |
| `prompt_suggestions.reasoning_effort` | `none / minimal / low / medium / high` | `yes` | `user` | Reasoning effort for the suggestion call; default and `none` disable reasoning, while other values use a supported model effort. Remote-overridable. |
| `ui.remember_tool_approvals` | `boolean` | `yes` | `user` | Show per-tool Always allow options. Also FUIGO_REMEMBER_TOOL_APPROVALS. |
| `ui.render_mermaid` | `auto / on / off` | `yes` | `user` | How mermaid fences render: clickable open row or raw source. |
| `ui.screen_mode` | `fullscreen / minimal / reader` | `yes` | `user` | Default render mode for plain `fuigo`. Restart required. |
| `ui.scroll_lines` | `integer` | `yes` | `user` | Lines per scroll tick (1–10). Also FUIGO_SCROLL_LINES. |
| `ui.scroll_mode` | `auto / wheel / trackpad` | `yes` | `user` | Scroll input classification. Also FUIGO_SCROLL_MODE. |
| `ui.scroll_speed` | `integer` | `yes` | `user` | Mouse/trackpad scroll speed multiplier (1–100). Also FUIGO_SCROLL_SPEED. |
| `ui.show_thinking_blocks` | `boolean` | `yes` | `user` | Show thinking/reasoning blocks while streaming. Also FUIGO_SHOW_THINKING_BLOCKS. |
| `ui.show_timeline` | `boolean` | `yes` | `user` | Per-turn tick rail instead of the scrollbar. |
| `ui.show_timestamps` | `boolean` | `yes` | `user` | Clock time next to messages. Also `/timestamps`. |
| `ui.simple_mode` | `boolean` | `yes` | `user` | Alias of `[keys] vim` for the `/settings` switch: readline prompt when true, Vim editing in the prompt (`[keys] vim = "all"`) when false. |
| `ui.single_ctrl_c_quit` | `boolean` | `yes` | `user` | One Ctrl+C quits when nothing would be lost: no running turn, an empty draft, no queued prompts and no pending question. Default `false`, where Ctrl+C on an idle session asks for a second press. |
| `ui.status_line.command` | `string` | `yes` | `user` | Script for a `command` status line. Campaigns strip this path; a requirements layer still merges it. |
| `ui.status_line.type` | `disabled / command` | `yes` | `user` | Optional status-line row above the shortcuts bar. Off by default. See the status-line user guide. |
| `ui.theme` | `string` | `yes` | `user` | Color theme name, or `auto`/`system` to follow the OS. Also `/theme` and FUIGO_THEME. |
| `ui.ui_theme` | `string` | `yes` | `user` | Legacy alias for `ui.theme`. |
| `ui.vim_mode` | `boolean` | `yes` | `user` | Vim keys in the scrollback, not the prompt. Also `/vim-mode`. For Vim editing in the prompt, set `[keys] vim = "all"` (see below). |
| `ui.voice_capture_mode` | `hold / toggle` | `yes` | `user` | Hold-to-talk or press-to-toggle voice capture. |
| `ui.voice_keybind_enabled` | `boolean` | `yes` | `user` | Enable Ctrl+Space / F8 for voice dictation. `/voice` still works when false. |
| `ui.voice_stt_language` | `string` | `yes` | `user` | Speech-to-text language code or `auto`. Overrides `[voice].language` for the session. |
| `ui.yolo` | `boolean` | `pin` | `user` | Always-approve tool calls. Requirements can pin false and block `--yolo`. A settings save no longer writes `ui.yolo = false`, so the remote default mode applies unless you set one. |

### `version_overrides`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `version_overrides` | `array of tables` | `yes` | `user` | Per-CLI-version config patches applied before merge. See `[[version_overrides]]`. |

### `voice`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `voice.api_base` | `string` | `yes` | `user` | HTTPS API root for speech-to-text. Unset inherits `[endpoints].fuigo_api_base_url`. |
| `voice.language` | `string` | `yes` | `user` | Preferred STT language catalog code or `auto`. |
| `voice.sample_rate` | `number` | `yes` | `user` | STT capture rate in Hz. |

### `workflows`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `workflows.advisor_model` | `string` | `yes` | `user` | Model that `/second-opinion` asks. It receives the conversation. Unset uses the session's model. |
| `workflows.enabled` | `boolean` | `yes` | `user` | Enable workflows. |

### `worktree`

| Key | Type / Values | Requirements | Managed | Details |
| --- | --- | --- | --- | --- |
| `worktree.auto_gc` | `table` | `yes` | `user` | Automatic worktree garbage collection policy. |

**Vim keys (`[keys] vim`).** The pager reads `[keys] vim` from `config.toml`: `"off"` (default), `"nav"` (vim keys in the scrollback, like `ui.vim_mode = true`) or `"all"` (scrollback keys plus Vim editing in the prompt, with `NORMAL`/`INSERT` on the info line). `ui.vim_mode`, when set, wins for the scrollback keys, and `ui.vim_mode = false` turns `"all"` off. `/vim-mode all|nav|off` writes both. See [Configuration](05-configuration.md#vim-editing-in-the-prompt).

## managed_config.toml

`managed_config.toml` accepts every key in the tables above. It sets fleet defaults, so a developer's own `config.toml` overrides it. Use it for values you want people to be able to adjust, and `requirements.toml` for values they cannot.

One exception to that rule:

| Key | Behaviour |
| --- | --- |
| `features.remote_fetch` | The managed value wins over the developer's. |

Fuigo reads `/etc/fuigo/managed_config.toml` first, then `$FUIGO_HOME/managed_config.toml`, which the console keeps in sync. Values in the second replace values in the first.

The **Managed** column on the tables above is the per-key answer: `fleet` means the fleet value stands, `user` means the user's file wins, `—` means this file is ignored.

## requirements.toml

`requirements.toml` is an admin-enforced file. Locations: `$FUIGO_HOME/requirements.toml` (signed cache) then `/etc/fuigo/requirements.toml`, then macOS MDM `ai.x.grok`. A `requirements.toml` or `managed_config.toml` you write in `$FUIGO_HOME` yourself applies on every start while no organization manages this Fuigo; once one does, its sync replaces the file after saving a backup (`<name>.user-<time>.bak`). For a system-wide setting, use `/etc/fuigo/requirements.toml`. The **Requirements** column on the `config.toml` tables lists every `config.toml` key this file accepts (`pin` or `yes`). Omitted keys stay unconstrained.

These keys exist only in `requirements.toml`:

| Key | Type / Values | Default | Details |
| --- | --- | --- | --- |
| `fail_closed` | `boolean` | `false` | Refuse to start when signed requirements or version_overrides cannot be applied; default false. |

These top-level policy keys are read from `requirements.toml` and from `managed_config.toml` (and from the Claude `managed-settings.json`). Every file that sets one counts and the strictest wins; see [Plugins: restrict which MCP servers can run](09-plugins.md#set-the-same-policy-in-fuigos-own-files).

| Key | Type | Details |
| --- | --- | --- |
| `allowed_mcp_servers` | array of `{ server_url }`, `{ command }`, `{ server_command = [argv] }`, `{ server_name }` | Only listed MCP servers run. Empty blocks every server. |
| `denied_mcp_servers` | same entries | Listed servers never run. An entry Fuigo cannot enforce blocks every server. |
| `allow_managed_mcp_servers_only` | `boolean` | Only servers an allow list names run; an admin file's lock accepts only admin files' allow entries. |
| `enable_all_project_mcp_servers` | `boolean` | `false` drops a repository's MCP servers unless an allow list names them. |
| `strict_known_marketplaces` | array of `{ source = "git", url }` or `{ source = "github", repo }` | Only these marketplaces can be added, and only plugins installed from them load, install or enable. Other plugins (project, `[plugins].paths`, `--plugin-dir`, Claude-imported) do not load. Empty blocks all. |
| `allow_managed_hooks_only` | `boolean` | `true` runs only hooks from `/etc/fuigo/managed_config.toml` and `/etc/fuigo/requirements.toml`; other hooks are skipped and enabling one is refused. The environment variable `FUIGO_MANAGED_HOOKS_ONLY` (any non-empty value except `0`) has the same effect for one process and can never lift this pin. |

## What happens when a setting is refused

| Situation | What Fuigo does |
| --- | --- |
| A developer sets a key you pinned | The pinned value applies. `fuigo inspect` lists the requirements file that contributed. |
| A developer sets a key you shipped in `managed_config.toml` | Their value applies, except `features.remote_fetch`. Pin the key instead if it must hold. |
| `requirements.toml` is missing or its signature does not verify | The pins do not apply, and Fuigo starts without them. Set `fail_closed = true` to refuse to start instead. |
| A pinned key names a value this version does not recognise | The key is ignored and the rest of the file still applies. |
| An admin policy file (`/etc/fuigo/...`, MDM, the Claude `managed-settings.json`) exists but cannot be read or parsed, or is not owned by root, or group/other can write it | Policy fails closed: every MCP server and marketplace is blocked, only managed hooks run, project MCP servers are dropped, and (for `requirements.toml`) no model can be selected until the file is fixed. `fuigo inspect` names the file. |
| `~/.fuigo/requirements.toml` or `~/.fuigo/managed_config.toml` cannot be read or parsed | Fuigo logs a warning and skips that file; the admin layers still apply. A file that parses applies as usual, and a key in it with the wrong type still blocks. |

## Check what is in effect

Run `fuigo inspect` on the developer's machine. It lists every config file that contributed, including requirements and managed layers, so a policy that is not applying is visible in one command.

## Model and permission presets

`/presets save N` writes one of ten slots in `~/.fuigo/config.toml`. Only this file supplies presets. Project settings and environment overlays cannot supply or override a slot.

```toml
[presets.1]
model = "grok-4.6"
effort = "high"
permission_mode = "ask"
```

Use a model ID from your catalog. Omit `effort` for the model default or choose a level that model offers. The permission mode can be `default`, `ask`, `auto` or `always-approve`. Check `/auto-mode-setup` for restrictions before choosing Auto.

Settings saves update changed keys and remove keys you clear. Fuigo keeps unrelated keys, comments and key order. If a file uses TOML 1.1 syntax the editor cannot parse, such as a trailing comma in an inline table, Fuigo rewrites the whole document. This can remove comments and change key order.

## Phone remote control

> **Not used in this release.** Phone remote control is not available in this release. It is built but not switched on yet, and it arrives in a later release once its service is live. The settings below have no effect yet.

Phone remote control is off by default. To enable it, set `remote_control = true` in
`[features]`. A requirements policy can keep it disabled. Only an interactive pager
with a Murage sign-in and a paired phone can connect automatically.

Put `[remote]` settings in your user `$FUIGO_HOME/config.toml`.

| Key | Default | Effect |
| --- | --- | --- |
| `auto_connect` | `true` | Connect an opted-in interactive pager that has a valid sign-in and paired device. |
| `page_url` | Build-time page origin | If specified, this must exactly match the build-time origin. Pairing is unavailable in builds without an approved origin. |
| `push` | `"needs_input_and_done"` | Choose `"needs_input"`, `"needs_input_and_done"`, or `"off"`. |
| `push_preview` | `true` | Include machine labels and titles in notification previews. |
| `device_ttl_days` | `30` | Prune devices after this many days without activity. |
| `machine_label` | Host name | Display name for the machine in Murage Remote. |

Use `fuigo remote status` to check availability and `fuigo remote devices` to list
local pairings. When Murage sign-in is available, run `fuigo remote login` in a
terminal and type the code from the email. `fuigo remote logout` ends the local
login. A Linux workspace sandbox can read the saved Murage session as your user
and makes the pairing directory read-only.
In the pager, `/remote` pairs a phone and shows the devices; see [Remote Control from a Phone](30-remote-control.md).
