use super::*;

impl SessionActor {
    /// Execute a built-in slash command (e.g. `/compact`, `/yolo`).
    pub(super) async fn execute_builtin_slash_command(
        self: &Arc<Self>,
        action: BuiltinAction,
        peer_terminal: Option<u64>,
    ) -> PromptTurnResult {
        // Builtin turns carry no user message, so a send-now may cancel from the start.
        self.mark_front_message_committed().await;
        fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::SlashCommandUsed {
            command: action.command_name().to_string(),
            args_provided: action.args_provided(),
        });
        match action {
            BuiltinAction::Compact { user_context } => {
                self.run_compact(user_context).await?;
                ok_end_turn(0, None)
            }
            BuiltinAction::SetYolo { enabled } => {
                let was = self.permissions.is_yolo_mode();
                // F3-SNAP-14 (R-99): the one mode setter, so the change is stored in order with every other.
                self.set_permission_mode(Some(super::run_loop::PermissionModeChange::Yolo(
                    enabled,
                )))
                .await;
                // Report the ACTUAL state: the manager clamps a requested ON to OFF under the always-approve pin
                // Echoing `enabled` would report a turn-on (event, telemetry, and the log line) that never happened
                let actual = self.permissions.is_yolo_mode();
                if let Some(actual) = yolo_toggle_report(was, actual) {
                    self.emit_event(crate::session::events::Event::YoloToggled { enabled: actual });
                    fuigo_telemetry::session_ctx::log_event(fuigo_telemetry::events::YoloToggled {
                        enabled: actual,
                        previous_state: was,
                        trigger: fuigo_telemetry::events::YoloTrigger::SlashCommand,
                    });
                    tracing::info_span!(
                        "session.permission_mode_changed",
                        from_mode = crate::session::telemetry::permission_mode_label(was),
                        to_mode = crate::session::telemetry::permission_mode_label(actual),
                        trigger = "slash_command",
                        enabled = actual,
                    )
                    .in_scope(|| {});
                }
                let status = if actual { "enabled" } else { "disabled" };
                tracing::info!(
                    session_id = %self.session_info.id.0,
                    requested = enabled,
                    enabled = actual,
                    "YOLO mode {status} via /yolo slash command",
                );
                ok_end_turn(0, None)
            }
            BuiltinAction::FlushMemory => {
                if self.memory.is_enabled() {
                    let did_flush = self.run_memory_flush("slash_command", None).await;
                    if !did_flush {
                        tracing::info!(
                            session_id = %self.session_info.id.0,
                            "memory flush skipped via /flush: another flush already in progress",
                        );
                    }
                } else {
                    tracing::warn!(
                        session_id = %self.session_info.id.0,
                        "memory flush skipped via /flush: memory not enabled for this session",
                    );
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::Dream => {
                // An explicit `/dream` reports its result or why it could not run (user guide, 13-memory.md);
                // background dreams stay silent (P150: it used to say nothing at all here).
                let result = if self.memory.is_enabled() {
                    self.run_dream_slash_command().await
                } else {
                    tracing::warn!(
                        session_id = %self.session_info.id.0,
                        "dream skipped via /dream: memory not enabled for this session",
                    );
                    "skipped: memory is not enabled for this session (turn it on with /memory on)"
                        .to_owned()
                };
                self.send_host_turn_slash_command_output(&format!("Dream: {result}"))
                    .await;
                ok_end_turn(0, None)
            }
            BuiltinAction::ContextInfo => ok_end_turn(0, None),
            BuiltinAction::HooksTrust => {
                let (result, grant) = Self::do_hooks_trust_project(&self.session_info.cwd);
                let msg = match result {
                    Ok((root, note)) => {
                        fuigo_telemetry::session_ctx::log_event(
                            fuigo_telemetry::events::HookTrusted { success: true },
                        );
                        // The same reconciliation as the `/hooks` modal's Trust: the now-admitted repo hooks load without a restart
                        let reload_msg = self.reload_hooks_impl().await;
                        self.reload_mcp_servers_beside();
                        let note = note.map(|n| format!("{n}\n")).unwrap_or_default();
                        format!("Trusted: {}.\n{note}{reload_msg}", root.display())
                    }
                    Err(e) => {
                        fuigo_telemetry::session_ctx::log_event(
                            fuigo_telemetry::events::HookTrusted { success: false },
                        );
                        e
                    }
                };
                self.send_host_turn_slash_command_output(&msg).await;
                self.report_folder_trust_grant(grant);
                ok_end_turn(0, None)
            }
            BuiltinAction::HooksList => {
                let text = match &*self.hook_registry.borrow() {
                    Some(registry) => {
                        let hooks = registry.all_hooks();
                        if hooks.is_empty() {
                            "No hooks loaded for this session.".to_string()
                        } else {
                            let mut lines = vec![format!("Loaded hooks ({}):", hooks.len())];
                            for spec in &hooks {
                                let matcher_str = spec
                                    .configured_matcher
                                    .as_ref()
                                    .map(|m| format!("  matcher: {m}"))
                                    .unwrap_or_default();
                                let target = if let Some(ref cmd) = spec.command {
                                    format!("command: {}", cmd.display())
                                } else if let Some(ref url) = spec.url {
                                    format!("url: {url}")
                                } else {
                                    "target: <none>".to_string()
                                };
                                lines.push(format!(
                                    "  {}{}  {}  timeout: {}s",
                                    spec.name,
                                    matcher_str,
                                    target,
                                    spec.timeout_ms / 1000,
                                ));
                            }
                            lines.join("\n")
                        }
                    }
                    None => "No hooks loaded for this session.".to_string(),
                };
                self.send_host_turn_slash_command_output(&text).await;
                ok_end_turn(0, None)
            }
            BuiltinAction::HooksAdd { path } => {
                if path.is_empty() {
                    self.send_host_turn_slash_command_output(
                        "Usage: /hooks add <path>\nProvide a path to a hook JSON file or directory under ~/.fuigo/.",
                    )
                    .await;
                } else {
                    // CWE-427: Use shared add_hooks_path() which validates
                    // paths are under ~/.fuigo/ to prevent hook path injection.
                    match crate::config::off_reactor({
                        let path = path.to_string();
                        move || crate::config::add_hooks_path(&path)
                    })
                    .await
                    {
                        Ok(()) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::HookAdded { success: true },
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "Added hook path: {path}\n\
                                 Restart session to load hooks from this path."
                            ))
                            .await;
                        }
                        Err(e) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::HookAdded { success: false },
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "Failed to add hook path: {e}"
                            ))
                            .await;
                        }
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::HooksRemove { path } => {
                if path.is_empty() {
                    self.send_host_turn_slash_command_output(
                        "Usage: /hooks-remove <path>\nProvide the path to remove from hooks-paths.",
                    )
                    .await;
                } else {
                    match crate::config::off_reactor({
                        let path = path.to_string();
                        move || crate::config::remove_hooks_path(&path)
                    })
                    .await
                    {
                        Ok(true) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::HookRemoved { success: true },
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "Removed hook path: {path}\nRestart session to stop loading hooks from this path."
                            ))
                            .await;
                        }
                        Ok(false) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::HookRemoved { success: false },
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "{path} is not a user-registered hook directory; \
                                 config-defined hook sources cannot be removed from here."
                            ))
                            .await;
                        }
                        Err(e) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::HookRemoved { success: false },
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "Failed to remove hook path: {e}"
                            ))
                            .await;
                        }
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::HooksUntrust => {
                let msg = match self.do_hooks_untrust_project().await {
                    // Either way this session drops what the folder gate no longer admits, as the `/hooks` modal's Untrust does
                    Ok((root, was_trusted, note)) => {
                        let reload_msg = self.reload_hooks_impl().await;
                        self.reload_mcp_servers().await;
                        let effect = super::hooks_plugins::untrust_effect(
                            note.is_none(),
                            self.startup_hints.headless_session,
                        );
                        let note = note.map(|n| format!("{n}\n")).unwrap_or_default();
                        let head = if was_trusted {
                            "Untrusted"
                        } else {
                            "Not trusted (now declined)"
                        };
                        format!(
                            "{head}: {}. Shell commands here ask unless your approval or grant covers them. \
                             {effect}\n{note}{reload_msg}",
                            root.display()
                        )
                    }
                    Err(e) => e,
                };
                self.send_host_turn_slash_command_output(&msg).await;
                ok_end_turn(0, None)
            }
            BuiltinAction::Peers { args } => {
                // S6.1: the human exit. Only a typed human command reaches here (peer and model origins resolve to inert/denied).
                let owned_msg: String;
                let new_cmd = !self.startup_hints.is_subagent
                    && matches!(args.as_str(), "list" | "status")
                    && crate::session::peer_message::peer_messaging_enabled();
                let verb = args.split_whitespace().next().unwrap_or("");
                let admin_cmd = matches!(verb, "held" | "release" | "refuse");
                let msg = if admin_cmd
                    && !self.startup_hints.is_subagent
                    && crate::session::peer_message::peer_messaging_enabled()
                {
                    // Human-typed only: model and peer origins never reach this arm, and a subagent is refused below.
                    owned_msg = self.peers_human_admin(&args, peer_terminal).await;
                    owned_msg.as_str()
                } else if new_cmd {
                    owned_msg =
                        crate::peer_inbox::tool_host::peers_command(&args, &*self.peer_host())
                            .await;
                    owned_msg.as_str()
                } else if self.startup_hints.is_subagent {
                    // A subagent's task prompt is model-authored text: it must never lift the parent's guard, whatever its origin.
                    "Refused: /peers clear-influence acts only in the session the human is typing in."
                } else if args != "clear-influence" {
                    if crate::session::peer_message::peer_messaging_enabled() {
                        "Usage: /peers list | status | held | release <id> | refuse <id> | clear-influence"
                    } else {
                        "Usage: /peers clear-influence"
                    }
                } else {
                    use super::peer_admit::PeerClear;
                    match self.clear_peer_influence().await {
                        PeerClear::Outstanding => {
                            "Refused: this session still has peer messages queued, held or running. Clear the influence after \
                             they are answered or removed."
                        }
                        PeerClear::Cleared => {
                            "Peer-influenced state cleared: protected files can be edited again. Denials carried from released \
                             messages are forgotten, and senders your model refused are no longer held."
                        }
                        PeerClear::Reflagged => {
                            "Not cleared: a new peer message arrived while clearing, so this session is peer-influenced \
                             again. Protected files stay guarded, and carried denials and refused senders are kept. Run \
                             /peers clear-influence again once that message is answered or refused."
                        }
                        PeerClear::NotRecorded => {
                            "Refused: the clear could not be recorded in the session history, so the session stays \
                             peer-influenced. Try again."
                        }
                    }
                };
                self.send_host_turn_slash_command_output(msg).await;
                ok_end_turn(0, None)
            }
            BuiltinAction::PluginsList => {
                let text = match &*self.plugin_registry.borrow() {
                    Some(registry) if !registry.is_empty() => {
                        let mut lines = Vec::new();
                        for plugin in registry.list() {
                            let status = if !plugin.enabled {
                                " [disabled]"
                            } else if !plugin.trusted {
                                " [untrusted]"
                            } else {
                                ""
                            };
                            let version = plugin
                                .version
                                .as_deref()
                                .map(|v| format!(" v{v}"))
                                .unwrap_or_default();
                            lines.push(format!(
                                "  {}{} ({}{})",
                                plugin.name, version, plugin.scope, status,
                            ));
                            let mut components = Vec::new();
                            if plugin.skill_count > 0 {
                                components.push(format!("{} skills", plugin.skill_count));
                            }
                            if plugin.agent_count > 0 {
                                components.push(format!("{} agents", plugin.agent_count));
                            }
                            if plugin.has_hooks {
                                components.push(if plugin.has_inline_hooks_only {
                                    "hooks: active (inline)".into()
                                } else if plugin.trusted {
                                    "hooks: active".into()
                                } else {
                                    "hooks: blocked".into()
                                });
                            }
                            if plugin.mcp_server_count > 0 {
                                components.push(if plugin.has_inline_mcp_only {
                                    format!("{} MCP servers (inline)", plugin.mcp_server_count)
                                } else if plugin.trusted {
                                    format!("{} MCP servers", plugin.mcp_server_count)
                                } else {
                                    format!("{} MCP servers: blocked", plugin.mcp_server_count)
                                });
                            }
                            if !components.is_empty() {
                                lines.push(format!("    {}", components.join(", ")));
                            }
                            if !plugin.trusted {
                                lines.push(format!(
                                    "    Run: /plugins trust {}",
                                    plugin.root.display()
                                ));
                            }
                        }
                        format!(
                            "Installed plugins ({}):\n{}",
                            registry.len(),
                            lines.join("\n")
                        )
                    }
                    _ => "No plugins installed.".to_string(),
                };
                self.send_host_turn_slash_command_output(&text).await;
                ok_end_turn(0, None)
            }
            BuiltinAction::PluginsReload => {
                match &self.plugin_registry_handle {
                    Some(handle) => {
                        // An explicit user reload forces a full re-copy of locally installed plugins
                        let msg = self.reload_plugins_impl(handle, true).await;
                        fuigo_telemetry::session_ctx::log_event(
                            fuigo_telemetry::events::PluginReloaded { success: true },
                        );
                        self.send_host_turn_slash_command_output(&msg).await;
                    }
                    None => {
                        fuigo_telemetry::session_ctx::log_event(
                            fuigo_telemetry::events::PluginReloaded { success: false },
                        );
                        self.send_host_turn_slash_command_output(
                            "No plugin registry handle available. Start a new session to discover plugins.",
                        )
                        .await;
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::PluginsTrust => {
                self.send_host_turn_slash_command_output(
                    "Trust/untrust has been replaced by enable/disable. Use /plugins enable <id> instead.",
                )
                .await;
                ok_end_turn(0, None)
            }
            BuiltinAction::SessionInfo => {
                let info = self.build_session_info().await;

                let model = info.model.unwrap_or_else(|| "unknown".to_string());
                let model_line = if let Some(ref resolved) = info.resolved_model_id {
                    if resolved != &model {
                        format!("**Model:** {} ({})", model, resolved)
                    } else {
                        format!("**Model:** {}", model)
                    }
                } else {
                    format!("**Model:** {}", model)
                };
                let model_hash_line = if info.show_model_fingerprint {
                    info.model_fingerprint
                        .as_deref()
                        .map(|fp| format!("\n\n**Model Hash:** {fp}"))
                        .unwrap_or_default()
                } else {
                    String::new()
                };

                let ctx = &info.context;
                let context_pct = fuigo_token_estimation::usage_percentage(ctx.used, ctx.total);

                let summary_path = crate::session::persistence::session_dir(&self.session_info)
                    .join("summary.json");
                let title = tokio::task::spawn_blocking(move || {
                    std::fs::read_to_string(&summary_path)
                        .ok()
                        .and_then(|raw| {
                            serde_json::from_str::<crate::session::persistence::Summary>(&raw).ok()
                        })
                        .map(|s| s.session_summary)
                        .filter(|s| !s.is_empty())
                })
                .await
                .ok()
                .flatten();

                let title_line = match &title {
                    Some(t) => format!("**Title:** {t}\n\n"),
                    None => String::new(),
                };

                let text = format!(
                    "{}**Session ID:** {}\n\n\
                     **Working directory:** {}\n\n\
                     {}{}\n\n\
                     **Turn:** {}\n\n\
                     **Context:** {} / {} tokens ({:.0}%){}{}",
                    title_line,
                    self.session_info.id.0,
                    self.session_info.cwd_path().display(),
                    model_line,
                    model_hash_line,
                    info.turn_index,
                    ctx.used,
                    ctx.total,
                    context_pct,
                    status_sandbox_warning_block(fuigo_sandbox::unavailable_warning().as_deref()),
                    status_bwrap_block(fuigo_sandbox::bwrap_status_line().as_deref()),
                );
                self.send_host_turn_slash_command_output(&text).await;
                ok_end_turn(0, None)
            }
            BuiltinAction::PluginsAdd { path } => {
                if path.is_empty() {
                    self.send_host_turn_slash_command_output(
                        "Usage: /plugins add <path>\n\
                         Provide the path to a plugin directory to add.",
                    )
                    .await;
                } else {
                    let resolved = {
                        let p = std::path::Path::new(&path);
                        if p.is_relative() {
                            self.session_info.cwd_path().join(p)
                        } else {
                            p.to_path_buf()
                        }
                    };
                    let path_str = resolved.to_string_lossy().to_string();
                    match crate::config::off_reactor({
                        let path_str = path_str.to_string();
                        move || crate::config::add_plugin_path(&path_str)
                    })
                    .await
                    {
                        Ok(()) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::PluginAdded {
                                    source: fuigo_telemetry::events::PluginSource::LocalPath,
                                    success: true,
                                },
                            );
                            let msg = format!("Added plugin path: {path_str}");
                            self.send_host_turn_slash_command_output(&msg).await;
                            if let Some(ref handle) = self.plugin_registry_handle {
                                let reload_msg = self.reload_plugins_impl(handle, false).await;
                                self.send_host_turn_slash_command_output(&reload_msg).await;
                            }
                        }
                        Err(e) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::PluginAdded {
                                    source: fuigo_telemetry::events::PluginSource::LocalPath,
                                    success: false,
                                },
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "Failed to add plugin path: {e}"
                            ))
                            .await;
                        }
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::PluginsRemove { path } => {
                if path.is_empty() {
                    self.send_host_turn_slash_command_output(
                        "Usage: /plugins remove <path>\n\
                         Provide the path to a plugin directory to remove.",
                    )
                    .await;
                } else {
                    let resolved = {
                        let p = std::path::Path::new(&path);
                        if p.is_relative() {
                            self.session_info.cwd_path().join(p)
                        } else {
                            p.to_path_buf()
                        }
                    };
                    let path_str = resolved.to_string_lossy().to_string();
                    match crate::config::off_reactor({
                        let path_str = path_str.to_string();
                        move || crate::config::remove_plugin_path(&path_str)
                    })
                    .await
                    {
                        Ok(()) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::PluginRemoved { success: true },
                            );
                            let msg = format!("Removed plugin path: {path_str}");
                            self.send_host_turn_slash_command_output(&msg).await;
                            if let Some(ref handle) = self.plugin_registry_handle {
                                let reload_msg = self.reload_plugins_impl(handle, false).await;
                                self.send_host_turn_slash_command_output(&reload_msg).await;
                            }
                        }
                        Err(e) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::PluginRemoved { success: false },
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "Failed to remove plugin path: {e}"
                            ))
                            .await;
                        }
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::PluginsInstall { source, trust } => {
                if source.is_empty() {
                    self.send_host_turn_slash_command_output(
                        "Usage: /plugins install <source>\n\
                         Source can be a git URL or local path.\n\
                         Examples:\n\
                           /plugins install https://github.com/user/my-plugin\n\
                           /plugins install https://github.com/user/repo@v1.0\n\
                           /plugins install ./local-plugin",
                    )
                    .await;
                } else {
                    let cwd: &std::path::Path = &self.session_info.cwd_path();

                    if !trust {
                        let install_source =
                            fuigo_agent::plugins::git_install::parse_install_source(&source, cwd);
                        let source_desc = match &install_source {
                            fuigo_agent::plugins::git_install::InstallSource::Git {
                                url, ..
                            } => {
                                format!("remote git repo: {url}")
                            }
                            fuigo_agent::plugins::git_install::InstallSource::Local {
                                path,
                                ..
                            } => {
                                format!("local directory: {}", path.display())
                            }
                        };
                        self.send_host_turn_slash_command_output(&format!(
                            "About to install plugin from: {source_desc}\n\
                             \n\
                             This will clone/link the source and activate all executable surfaces:\n\
                               - Hook scripts will run on tool use events\n\
                               - MCP servers will be started\n\
                               - Skills will be available to the model\n\
                             \n\
                             To proceed, re-run with --trust:\n\
                               /plugins install {source} --trust"
                        ))
                        .await;
                    } else {
                        // Off the reactor: the install clones, and its auto-enable
                        // waits on the config.toml lock (see `config::off_reactor`).
                        let installed = tokio::task::spawn_blocking({
                            let source = source.to_string();
                            let cwd = std::path::PathBuf::from(cwd);
                            move || crate::plugin::install_plugin(&source, &cwd)
                        })
                        .await
                        .unwrap_or_else(|e| {
                            Err(fuigo_agent::plugins::install_registry::InstallError::Io {
                                path: std::path::PathBuf::from(cwd),
                                source: std::io::Error::other(format!("install task failed: {e}")),
                            })
                        });
                        match installed {
                            Ok(outcome) => {
                                for w in &outcome.warnings {
                                    tracing::warn!("{w}");
                                }
                                let kind = if outcome.is_local {
                                    fuigo_telemetry::events::InstallKind::Local
                                } else {
                                    fuigo_telemetry::events::InstallKind::Git
                                };
                                fuigo_telemetry::session_ctx::log_event(
                                    fuigo_telemetry::events::PluginInstalled {
                                        install_kind: kind,
                                        success: true,
                                        trust: true,
                                        error_category: None,
                                    },
                                );
                                tracing::info_span!(
                                    "plugin.installed",
                                    success = true,
                                    install_kind = kind.as_str(),
                                    plugin_count = outcome.plugin_names.len() as i64,
                                    plugin_name = %outcome.plugin_names.join(","),
                                )
                                .in_scope(|| {});
                                self.send_host_turn_slash_command_output(&format!(
                                    "Installed {} plugin(s) from {source}: {}\n\
                                     Run /plugins reload to activate.",
                                    outcome.plugin_names.len(),
                                    outcome.plugin_names.join(", "),
                                ))
                                .await;
                            }
                            Err(e) => {
                                let error_category = Self::classify_install_error(&e);
                                let kind = if crate::plugin::install_source_is_local(&source, cwd) {
                                    fuigo_telemetry::events::InstallKind::Local
                                } else {
                                    fuigo_telemetry::events::InstallKind::Git
                                };
                                tracing::info_span!(
                                    "plugin.installed",
                                    success = false,
                                    install_kind = kind.as_str(),
                                    error_category = %error_category,
                                )
                                .in_scope(|| {});
                                fuigo_telemetry::session_ctx::log_event(
                                    fuigo_telemetry::events::PluginInstalled {
                                        install_kind: kind,
                                        success: false,
                                        trust: true,
                                        error_category: Some(error_category),
                                    },
                                );
                                self.send_host_turn_slash_command_output(&format!(
                                    "Failed to install plugin: {e}"
                                ))
                                .await;
                            }
                        }
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::PluginsUninstall { name, confirm } => {
                if name.is_empty() {
                    self.send_host_turn_slash_command_output(
                        "Usage: /plugins uninstall <name>\n\
                         Provide the name of an installed plugin to remove.",
                    )
                    .await;
                } else {
                    use crate::plugin::UninstallError;
                    match crate::plugin::uninstall_plugin(&name, confirm, false) {
                        Ok(outcome) => {
                            fuigo_telemetry::session_ctx::log_event(
                                fuigo_telemetry::events::PluginUninstalled {
                                    confirmed: true,
                                    success: true,
                                },
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "Uninstalled repo \"{}\" ({} plugin(s): {})",
                                outcome.repo_key,
                                outcome.removed_plugins.len(),
                                outcome.removed_plugins.join(", "),
                            ))
                            .await;
                        }
                        Err(UninstallError::NeedsConfirm {
                            name,
                            repo_key,
                            other_plugins,
                            total,
                        }) => {
                            self.send_host_turn_slash_command_output(&format!(
                                "Plugin \"{name}\" belongs to repo \"{repo_key}\" which also contains:\n\
                                 {}\n\
                                 \n\
                                 Uninstalling will remove all {total} plugin(s). To proceed:\n\
                                   /plugins uninstall {name} --confirm\n\
                                 \n\
                                 To disable a single plugin without removing the repo, add to config.toml:\n\
                                   [plugins]\n\
                                   disabled = [\"{name}\"]",
                                other_plugins.iter().map(|p| format!("  - {p}")).collect::<Vec<_>>().join("\n"),
                            ))
                            .await;
                        }
                        Err(UninstallError::NotFound { name }) => {
                            self.send_host_turn_slash_command_output(&format!(
                                "Plugin \"{name}\" not found in install registry.\n\
                                 Use /plugins list to see installed plugins."
                            ))
                            .await;
                        }
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::PluginsUpdate { name } => {
                use crate::plugin::RepoUpdateOutcome;

                match crate::plugin::update_plugins(name.as_deref()) {
                    Ok(outcomes) if outcomes.is_empty() => {
                        self.send_host_turn_slash_command_output("No installed plugins to update.")
                            .await;
                    }
                    Ok(outcomes) => {
                        fn short(c: Option<&str>) -> &str {
                            c.map(|s| &s[..7.min(s.len())]).unwrap_or("?")
                        }
                        let messages: Vec<String> = outcomes
                            .iter()
                            .map(|o| match o {
                                RepoUpdateOutcome::Updated { repo_key, old_commit, new_commit } => {
                                    format!(
                                        "{repo_key}: updated ({} -> {})",
                                        short(old_commit.as_deref()),
                                        short(new_commit.as_deref()),
                                    )
                                }
                                RepoUpdateOutcome::AlreadyUpToDate { repo_key } => {
                                    format!("{repo_key}: already up to date")
                                }
                                RepoUpdateOutcome::Pinned { repo_key, ref_name } => {
                                    format!("{repo_key}: pinned to {ref_name} (use /plugins install <url>@<new-ref> to switch)")
                                }
                                RepoUpdateOutcome::LiveLocal { repo_key } => {
                                    format!("{repo_key}: local symlink (already live, no update needed)")
                                }
                                RepoUpdateOutcome::Failed { repo_key, error } => {
                                    format!("{repo_key}: update failed: {error}")
                                }
                            })
                            .collect();
                        self.send_host_turn_slash_command_output(&messages.join("\n"))
                            .await;
                    }
                    Err(e) => {
                        self.send_host_turn_slash_command_output(&format!("{e}"))
                            .await;
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::Feedback { text } => self.execute_feedback_command(text).await,
            BuiltinAction::MemoryBrowse => {
                // `storage()` clones the handle out of the `RefCell` so no borrow spans the awaits below.
                let storage = self.memory.storage();
                let file_infos = if let Some(storage) = storage.as_ref() {
                    match storage.list_memory_files() {
                        Ok(files) => files
                            .into_iter()
                            .map(|path| {
                                let meta = match std::fs::metadata(&path) {
                                    Ok(m) => Some(m),
                                    Err(e) => {
                                        tracing::debug!(
                                            path = %path.display(),
                                            error = %e,
                                            "skipping memory file with unreadable metadata",
                                        );
                                        None
                                    }
                                };
                                crate::extensions::notification::MemoryFileInfo {
                                    source: storage.classify_source(&path).to_string(),
                                    path: path.display().to_string(),
                                    size_bytes: meta.as_ref().map(|m| m.len()).unwrap_or(0),
                                    modified_epoch_secs: meta
                                        .and_then(|m| m.modified().ok())
                                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                                        .map(|d| d.as_secs()),
                                }
                            })
                            .collect(),
                        Err(e) => {
                            tracing::warn!(
                                session_id = %self.session_info.id.0,
                                error = %e,
                                "failed to list memory files",
                            );
                            self.send_host_turn_slash_command_output(&format!(
                                "Failed to list memory files: {e}"
                            ))
                            .await;
                            vec![]
                        }
                    }
                } else {
                    self.send_host_turn_slash_command_output(
                        "Memory is not enabled for this session.",
                    )
                    .await;
                    vec![]
                };
                tracing::info!(
                    session_id = %self.session_info.id.0,
                    file_count = file_infos.len(),
                    "memory browse: listing files",
                );
                self.send_fuigo_notification(FuigoSessionUpdate::MemoryFiles { files: file_infos })
                    .await;
                ok_end_turn(0, None)
            }
            BuiltinAction::MemoryToggle { enabled } => {
                use fuigo_tools::implementations::memory::{
                    MEMORY_GET_TOOL_NAME, MEMORY_SEARCH_TOOL_NAME,
                };
                tracing::info!(
                    session_id = %self.session_info.id.0,
                    enabled,
                    "memory toggle via /memory slash command",
                );
                let msg = if enabled && !self.memory.is_enabled() {
                    if let Some(ref params) = self.memory.backend_params {
                        let storage = self
                            .memory
                            .suspended_storage
                            .borrow()
                            .clone()
                            .unwrap_or_else(|| {
                                crate::session::memory::MemoryStorage::new(
                                    &self.session_info.cwd_path(),
                                    None,
                                )
                                .with_global_enabled(false)
                            });
                        if let Err(e) = storage.ensure_initialized() {
                            tracing::warn!(error = %e, "failed to initialize memory storage on re-enable");
                            format!("Memory could not be enabled: {e}")
                        } else {
                            let backend =
                                crate::session::memory::MemoryBackendImpl::from_session_params(
                                    storage.clone(),
                                    params,
                                );
                            *self.memory.search_counter.borrow_mut() =
                                Some(backend.search_counter.clone());
                            let backend: std::sync::Arc<
                                dyn fuigo_tools::types::memory_backend::MemoryBackend,
                            > = std::sync::Arc::new(backend);
                            let bridge = self.agent.borrow().tool_bridge().clone();
                            bridge.update_resource(backend.clone()).await;
                            if let Err(e) = self.register_memory_tools(&bridge).await {
                                tracing::warn!(error = %e, "memory tool registration failed during toggle");
                            }
                            *self.memory.storage.borrow_mut() = Some(storage);
                            let missing: Vec<_> = [MEMORY_SEARCH_TOOL_NAME, MEMORY_GET_TOOL_NAME]
                                .into_iter()
                                .filter(|name| bridge.tool_kind(name).is_none())
                                .collect();
                            if missing.is_empty() {
                                "Memory enabled for this session.".to_owned()
                            } else {
                                format!(
                                    "Memory storage enabled. These tools are unavailable ({}).",
                                    missing.join(", ")
                                )
                            }
                        }
                    } else {
                        "Memory cannot be enabled (not configured for this session).".to_owned()
                    }
                } else if !enabled && self.memory.is_enabled() {
                    let bridge = self.agent.borrow().tool_bridge().clone();
                    if !bridge.unregister_tool_by_name(MEMORY_SEARCH_TOOL_NAME) {
                        tracing::debug!("memory_search tool was not registered during unregister");
                    }
                    if !bridge.unregister_tool_by_name(MEMORY_GET_TOOL_NAME) {
                        tracing::debug!("memory_get tool was not registered during unregister");
                    }
                    *self.memory.suspended_storage.borrow_mut() =
                        self.memory.storage.borrow_mut().take();
                    *self.memory.search_counter.borrow_mut() = None;
                    "Memory disabled for this session.".to_owned()
                } else {
                    let state = if enabled { "enabled" } else { "disabled" };
                    format!("Memory is already {state}.")
                };
                self.send_host_turn_slash_command_output(&msg).await;
                self.refresh_goal_harness_enabled().await;
                // `/flush` and `memoryEnabled` both follow the memory state; tell clients it changed
                self.send_available_commands_update().await;
                ok_end_turn(0, None)
            }
            // GoalSet is handled directly in handle_prompt, before this function is called
            // The turn then flows through to model inference instead of ending immediately
            BuiltinAction::GoalSet { .. } => {
                unreachable!("GoalSet is intercepted in handle_prompt")
            }
            BuiltinAction::DeepResearch { query } => {
                if query.is_empty() {
                    self.send_host_turn_slash_command_output(
                        "Usage: /deep-research <query>\nResearch with bounded parallel agents, \
                         independently cross-check the evidence, and write a concise cited report.",
                    )
                    .await;
                    return ok_end_turn(0, None);
                }
                let resolved = match crate::session::workflow::registry::resolve_by_name(
                    "deep-research",
                    None,
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        self.send_host_turn_slash_command_output(&format!(
                            "deep-research workflow unavailable: {e}"
                        ))
                        .await;
                        return ok_end_turn(0, None);
                    }
                };
                let spec = crate::session::workflow::manager::LaunchSpec {
                    objective: query.clone(),
                    args: serde_json::json!({ "query": query }),
                    agent_budget: None,
                    effort: None,
                    resume_run_id: None,
                    // Design A7: a slash-command launch runs in the user's prompt turn.
                    origin_prompt_id:
                        fuigo_tools::implementations::fuigo_build::task::types::current_origin_prompt_id(),
                };
                let launched = self.workflow_manager.lock().await.launch(resolved, spec);
                match launched {
                    Ok((run_id, outcome_rx)) => {
                        let (display, objective) = self
                            .workflow_tracker()
                            .await
                            .lock()
                            .get(&run_id)
                            .map(|r| (r.name.clone(), r.objective.clone()))
                            .unwrap_or_else(|| ("deep-research".to_string(), String::new()));
                        self.push_workflow_launch_reminder(
                            &display,
                            &run_id,
                            &objective,
                            &format!("/deep-research {objective}"),
                            false,
                        );
                        self.send_host_turn_slash_command_output(&format!(
                            "Deep research '{display}' started in the background. It will \
                             cross-check candidate claims and return a concise cited report here. \
                             Use /workflow runs to follow progress."
                        ))
                        .await;
                        tokio::spawn(async move {
                            if let Ok(outcome) = outcome_rx.await {
                                tracing::info!(run_id, ?outcome, "deep-research finished");
                            }
                        });
                    }
                    Err(e) => {
                        self.send_host_turn_slash_command_output(&format!(
                            "Could not start deep research: {e}"
                        ))
                        .await;
                    }
                }
                ok_end_turn(0, None)
            }
            BuiltinAction::WorkflowManage { run_id, op } => {
                let msg = self.manage_workflow_run(&run_id, &op).await;
                self.send_host_turn_slash_command_output(&msg).await;
                ok_end_turn(0, None)
            }
            BuiltinAction::WorkflowLaunch { name, input } => {
                let (registry, _) = self.named_workflow_snapshot();
                let msg = self.launch_named_workflow(&registry, &name, &input).await;
                self.send_host_turn_slash_command_output(&msg).await;
                ok_end_turn(0, None)
            }
            BuiltinAction::GoalStatus => {
                let current_tokens = self.chat_state_handle.get_total_tokens().await as i64;
                self.refresh_goal_spend().await;
                let goal_tokens = self.goal_tokens_used(current_tokens);
                let planning = if self.goal_planner_enabled {
                    "\nPlanning counts only its final context size."
                } else {
                    ""
                };
                let msg = {
                    let mut tracker = self.goal_tracker.lock();
                    tracker.account_elapsed();
                    match tracker.snapshot() {
                        Some(goal) => format!(
                            "Goal: {}\nStatus: {:?} | Phase: {:?}\nGoal tokens used: {}{} (all input sent, cached input included, plus output){}\nElapsed: {}",
                            goal.objective,
                            goal.status,
                            goal.phase,
                            goal_tokens,
                            goal.token_budget
                                .map(|budget| format!(" of {budget}"))
                                .unwrap_or_default(),
                            planning,
                            crate::session::goal_orchestrator::format_elapsed(goal.elapsed_ms),
                        ),
                        None => "No goal is currently set. Use /goal <objective> to start one."
                            .to_string(),
                    }
                };
                self.send_host_turn_slash_command_output(&msg).await;
                ok_end_turn(0, None)
            }
            BuiltinAction::GoalPause => {
                let current_tokens = self.chat_state_handle.get_total_tokens().await as i64;
                use crate::session::goal_tracker::{GoalPauseReason, GoalStatus};
                let (msg, changed) = {
                    let mut tracker = self.goal_tracker.lock();
                    match tracker.status() {
                        Some(GoalStatus::Active) => {
                            tracker.pause(GoalPauseReason::User);
                            ("Goal paused. Use /goal resume to continue.", true)
                        }
                        Some(status) if status.is_paused() => ("Goal is already paused.", false),
                        Some(GoalStatus::Complete) => ("Goal is already complete.", false),
                        Some(GoalStatus::BudgetLimited) => ("Goal is budget-limited.", false),
                        None => ("No goal is currently set.", false),
                        Some(_) => ("Goal is not active.", false),
                    }
                };
                if changed {
                    self.clear_pending_classifier_completions();
                    self.refresh_goal_spend().await;
                    let (tokens_used, finished) = self.goal_tokens(current_tokens);
                    self.goal_notify_sender().emit_goal_updated(
                        &mut self.goal_tracker.lock(),
                        tokens_used,
                        finished,
                    );
                }
                self.send_host_turn_slash_command_output(msg).await;
                ok_end_turn(0, None)
            }
            // GoalResume is intercepted in handle_prompt (like GoalSet) so a successful resume flows through to inference; see `resume_goal`
            BuiltinAction::GoalResume => {
                unreachable!("GoalResume is intercepted in handle_prompt")
            }
            BuiltinAction::GoalClear => {
                let (respond_to, deleted) = tokio::sync::oneshot::channel();
                if self
                    .notifications
                    .persistence_tx
                    .send(PersistenceMsg::DeleteGoalModeState { respond_to })
                    .is_err()
                    || !matches!(deleted.await, Ok(Ok(())))
                {
                    self.send_host_turn_slash_command_output(
                        "Could not durably clear the goal. The goal remains loaded; retry /goal clear.",
                    )
                    .await;
                    return ok_end_turn(0, None);
                }
                self.goal_tracker.lock().clear();
                self.goal_continuation_streak
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                self.goal_blocked_streak
                    .store(0, std::sync::atomic::Ordering::Relaxed);
                self.goal_turn_task_ids.lock().clear();
                self.subagent_token_records.lock().clear();
                self.clear_pending_classifier_completions();
                self.send_fuigo_notification(
                    crate::session::goal_orchestrator::build_goal_cleared(),
                )
                .await;
                self.send_host_turn_slash_command_output("Goal cleared.")
                    .await;
                ok_end_turn(0, None)
            }
        }
    }

    async fn execute_feedback_command(self: &Arc<Self>, text: String) -> PromptTurnResult {
        if text.is_empty() {
            self.send_host_turn_slash_command_output("Usage: /feedback <text>")
                .await;
            return ok_end_turn(0, None);
        }

        let (sampling_config, model_metadata, credentials) = tokio::join!(
            self.chat_state_handle.get_sampling_config(),
            self.chat_state_handle.get_last_model_metadata(),
            self.chat_state_handle.get_credentials(),
        );
        let model_id = sampling_config.map(|c| c.model);
        let resolved_model_id = model_metadata.resolved_model_id;
        let client_version = credentials.client_version;

        use crate::session::feedback_manager::{SessionFeedbackData, SubmitOutcome};
        let outcome = self
            .feedback_manager
            .submit_text_feedback(
                text,
                SessionFeedbackData {
                    model_id,
                    resolved_model_id,
                    client_version,
                    session_cwd: self.session_info.cwd.clone(),
                },
                Some(&self.notifications.persistence_tx),
                self.telemetry_enabled,
            )
            .await;

        match outcome {
            SubmitOutcome::Submitted => {
                self.send_host_turn_slash_command_output("Feedback submitted. Thank you!")
                    .await;
            }
            SubmitOutcome::LocalOnly => {
                self.send_host_turn_slash_command_output(
                    "Feedback saved locally; no feedback server is configured for this session.",
                )
                .await;
            }
            SubmitOutcome::Failed(err) => {
                tracing::warn!(error = %err, "feedback submission failed");
                self.send_host_turn_slash_command_output(
                    "Feedback saved locally; submitting to the server failed (see logs).",
                )
                .await;
            }
        }

        ok_end_turn(0, None)
    }
}

/// The `/status` (alias of `/session-info`) block for "a sandbox profile is set but this platform cannot enforce it":
/// a `Sandbox warning` line, or nothing when there is no warning (profile `off`, Linux, macOS).
fn status_sandbox_warning_block(warning: Option<&str>) -> String {
    warning
        .map(|w| format!("\n\n**Sandbox warning:** {w}"))
        .unwrap_or_default()
}

/// The `/status` line naming the `bwrap` that launched the sandbox; empty when the process did not start through one.
fn status_bwrap_block(line: Option<&str>) -> String {
    line.map(|l| format!("\n\n**Sandbox launcher (bwrap):** {l}"))
        .unwrap_or_default()
}

#[cfg(test)]
mod status_sandbox_warning_tests {
    use super::{status_bwrap_block, status_sandbox_warning_block};

    #[test]
    fn status_shows_the_bwrap_launcher_line_only_when_there_is_one() {
        assert_eq!(status_bwrap_block(None), "");
        assert_eq!(
            status_bwrap_block(Some("/usr/bin/bwrap")),
            "\n\n**Sandbox launcher (bwrap):** /usr/bin/bwrap"
        );
    }

    #[test]
    fn status_shows_the_sandbox_warning_line_only_when_there_is_one() {
        let w = fuigo_sandbox::unavailable_warning_for("workspace", true).unwrap();
        let block = status_sandbox_warning_block(Some(&w));
        assert_eq!(block, format!("\n\n**Sandbox warning:** {w}"));
        assert!(block.contains("sandboxing is not available on Windows"));
        assert_eq!(status_sandbox_warning_block(None), "");
        assert_eq!(
            status_sandbox_warning_block(
                fuigo_sandbox::unavailable_warning_for("off", true).as_deref()
            ),
            ""
        );
    }
}
