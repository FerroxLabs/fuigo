#![cfg_attr(rustfmt, rustfmt::skip)]
    use super::*;

    // ── apply_session_event ────────────────────────────────────────────

    #[test]
    fn apply_compaction_started_sets_activity() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.in_flight_prompt = Some(InFlightPrompt {
            text: "hi".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(1),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        let update = FuigoSessionUpdate::AutoCompactStarted {
            tokens_used: 90000,
            context_window: 131072,
            percentage: 85,
            reason: "threshold".into(),
        };
        assert!(apply_session_event(&update, &mut session, &mut scrollback, false));
        assert!(
            session.in_flight_prompt.is_none(),
            "compaction start implies server activity — cancel must not rewind prompt"
        );
        assert_eq!(
            session.compact_held_prompt.as_ref().map(|p| p.text.as_str()),
            Some("hi"),
            "hold prompt text for re-auth auto-resubmit if compact fails with auth"
        );
    }

    /// Compact failure keeps the hold; the reauth gate in the PromptResponse handler decides whether to stash it.
    #[test]
    fn apply_compaction_failed_keeps_held_prompt() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.compact_held_prompt = Some(InFlightPrompt {
            text: "retry after login".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(1),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        for error in [
            "authentication problem — re-authenticate using /login and retry.",
            "this conversation is too large to compact.",
        ] {
            let update = FuigoSessionUpdate::AutoCompactFailed {
                error: error.into(),
            };
            assert!(apply_session_event(&update, &mut session, &mut scrollback, false));
            assert_eq!(
                session.compact_held_prompt.as_ref().map(|p| p.text.as_str()),
                Some("retry after login"),
            );
        }
    }

    /// `ImageDropped` joins notes with `\n` and pushes a system block.
    /// Pin the `\n` separator so a `notes.join(" ")` regression is caught.
    #[test]
    fn apply_image_dropped_pushes_scrollback_block() {
        use crate::scrollback::block::RenderBlock;
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        let before = scrollback.len();
        let notes = vec![
            "Image 1 was dropped: corrupt.".to_string(),
            "Image 2 was dropped: too small (4×3).".to_string(),
        ];
        let update = FuigoSessionUpdate::ImageDropped {
            notes: notes.clone(),
        };
        let changed = apply_session_event(&update, &mut session, &mut scrollback, false);
        assert!(changed);
        assert_eq!(scrollback.len(), before + 1);
        let entry = scrollback.entries_mut().last().expect("entry pushed");
        match &entry.block {
            RenderBlock::System(b) => {
                assert!(b.text.contains(&notes[0]));
                assert!(b.text.contains(&notes[1]));
                assert!(
                    b.text.contains('\n'),
                    "expected \\n separator between dropped notes, got: {:?}",
                    b.text
                );
            }
            other => panic!("expected System block, got {other:?}"),
        }
    }

    /// The load-time history repair note (P96) is shown as its own plain system note, word for word.
    /// It used to travel as `ImageDropped`, which logged it as "Image dropped: ...".
    #[test]
    fn history_repaired_is_shown_as_a_plain_system_note() {
        use crate::scrollback::block::RenderBlock;
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        let before = scrollback.len();
        let message = "Session history repaired: removed 2 tool results that had lost their tool calls. \
                       Backup of the file as it was: /s/chat_history.jsonl.pre-repair."
            .to_string();
        let update = FuigoSessionUpdate::HistoryRepaired {
            message: message.clone(),
        };
        let changed = apply_session_event(&update, &mut session, &mut scrollback, false);
        assert!(changed);
        assert_eq!(scrollback.len(), before + 1);
        let entry = scrollback.entries_mut().last().expect("entry pushed");
        match &entry.block {
            RenderBlock::System(b) => {
                assert_eq!(b.text, message, "the note is rendered as sent");
                assert!(!b.text.to_lowercase().contains("image"));
            }
            other => panic!("expected System block, got {other:?}"),
        }
        // On the wire it has its own name, and a client that predates it decodes it without an error.
        let wire = serde_json::to_value(&update).expect("serialize");
        assert_eq!(wire["sessionUpdate"], "history_repaired");
        assert_eq!(wire["message"], message.as_str());
    }

    /// P133: a refused reference to the saved API key is shown as a plain system note, word for word.
    #[test]
    fn config_notice_is_shown_as_a_plain_system_note() {
        use crate::scrollback::block::RenderBlock;
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        let before = scrollback.len();
        let message = "/w/repo/.fuigo/config.toml: `mcp_servers.s.env.T` names FUIGO_API_KEY, the saved API key, and was ignored."
            .to_string();
        let update = FuigoSessionUpdate::ConfigNotice {
            message: message.clone(),
        };
        assert!(apply_session_event(&update, &mut session, &mut scrollback, false));
        assert_eq!(scrollback.len(), before + 1);
        match &scrollback.entries_mut().last().expect("entry pushed").block {
            RenderBlock::System(b) => assert_eq!(b.text, message),
            other => panic!("expected System block, got {other:?}"),
        }
        let wire = serde_json::to_value(&update).expect("serialize");
        assert_eq!(wire["sessionUpdate"], "config_notice");
    }

    /// A successful compression needs no user action: log-only, no toast, no scrollback block, no redraw.
    /// The same holds live and on session replay.
    #[test]
    fn image_compressed_is_invisible_in_tui() {
        for replay in [false, true] {
            let mut agent = make_agent(Some("s1"));
            agent.session.loading_replay = replay;
            assert!(!apply_image_compressed(
                &mut agent,
                &[compressed_entry(1), compressed_entry(2)],
                "Compressed Image 1: 4.2 MB (3024x1964) \u{2192} 780 KB (1568x1018)",
            ));
            assert!(agent.toast.is_none(), "no toast (replay={replay})");
            assert_eq!(agent.scrollback.len(), 0, "no block (replay={replay})");
        }
    }

    /// The re-encode fallback (empty `images`) means the oversized original was kept.
    /// That warrants a persistent warning line, not a transient toast.
    #[test]
    fn image_compressed_fallback_warning_stays_in_scrollback() {
        use crate::scrollback::block::RenderBlock;
        let mut agent = make_agent(Some("s1"));
        let msg = "Image 1 could not be re-encoded under the 1.5 MB limit; the original attachment was kept.";
        assert!(apply_image_compressed(&mut agent, &[], msg));
        assert!(agent.toast.is_none(), "warning must not be transient");
        let entry = agent.scrollback.entries_mut().last().expect("block pushed");
        match &entry.block {
            RenderBlock::System(b) => assert_eq!(b.text, msg),
            other => panic!("expected System block, got {other:?}"),
        }
    }

    #[test]
    fn apply_retry_state_retrying_clears_in_flight_prompt() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.in_flight_prompt = Some(InFlightPrompt {
            text: "retry me".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(2),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        let retry = RetryState::Retrying {
            attempt: 1,
            max_retries: 3,
            reason: "rate limited".into(),
            error_type: None,
            upstream: Default::default(),
            verdicts: None,
            discard_emitted: false,
            message_id: None,
            stream_start_ms: None,
        };
        apply_retry_state(&retry, &mut session, &mut scrollback, false);
        assert!(
            session.in_flight_prompt.is_none(),
            "RetryState bypasses session/update in_flight hook"
        );
    }

    /// P188: `retry_state` with `discardEmitted` drops the dead attempt's streamed row; without it nothing is dropped.
    #[test]
    fn p188_apply_retry_state_discard_drops_the_streamed_attempt() {
        for discard_emitted in [true, false] {
            let mut session = make_session(Some("s1"));
            let mut scrollback = ScrollbackState::new();
            let chunk = agent_client_protocol::SessionUpdate::AgentMessageChunk(
                agent_client_protocol::ContentChunk::new(agent_client_protocol::ContentBlock::Text(
                    agent_client_protocol::TextContent::new("A1".to_string()),
                )),
            );
            session.tracker.handle_update(
                chunk,
                &crate::acp::meta::NotificationMeta::default(),
                &mut scrollback,
            );
            assert_eq!(scrollback.len(), 1);
            let retry = RetryState::Retrying {
                attempt: 1,
                max_retries: 15,
                reason: "stream ended early".into(),
                error_type: Some("api".into()),
                upstream: Default::default(),
                verdicts: None,
                discard_emitted,
                message_id: None,
                stream_start_ms: None,
            };
            apply_retry_state(&retry, &mut session, &mut scrollback, false);
            assert_eq!(
                scrollback.len(),
                usize::from(!discard_emitted),
                "discardEmitted={discard_emitted}"
            );
        }
    }

    #[test]
    fn retry_exhausted_rate_limited_sets_flag() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();

        assert!(!session.rate_limited);
        apply_retry_state(
            &RetryState::Exhausted {
                attempts: 3,
                reason: "rate limited".into(),
                is_rate_limited: true,
                error_type: None,
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            session.rate_limited,
            "rate_limited flag must be set when is_rate_limited is true"
        );
    }

    #[test]
    fn retry_exhausted_rate_limited_empty_reason_uses_oauth_fallback() {
        use fuigo_shell::sampling::error::RATE_LIMITED_USER_MESSAGE_OAUTH;

        let empty = RetryState::Exhausted {
            attempts: 3,
            reason: "".into(),
            is_rate_limited: true,
            error_type: None,
            upstream: Default::default(),
            verdicts: None,
        };

        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(&empty, &mut session, &mut scrollback, false);
        match last_session_event(&scrollback) {
            Some(SessionEvent::RetryFailed { error, .. }) => {
                assert_eq!(error, RATE_LIMITED_USER_MESSAGE_OAUTH);
            }
            other => panic!("expected empty-rate-limit RetryFailed, got {other:?}"),
        }
    }

    /// Production `RetryState::Exhausted.reason` is `SamplingError::Api`'s Display: `API error (status 429 Too Many Requests): …`.
    #[test]
    fn retry_exhausted_rate_limited_surfaces_server_detail() {
        let body = "The model is currently at capacity due to high demand. Please try again.";
        let reason = format!("API error (status 429 Too Many Requests): {body}");
        let exhausted = RetryState::Exhausted {
            attempts: 3,
            reason: reason.clone(),
            is_rate_limited: true,
            error_type: None,
            upstream: Default::default(),
            verdicts: None,
        };

        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(&exhausted, &mut session, &mut scrollback, false);
        match last_session_event(&scrollback) {
            Some(SessionEvent::RetryFailed { error, .. }) => {
                assert_eq!(error, body);
                assert!(!error.contains("API error (status"));
            }
            other => panic!("expected detail RetryFailed, got {other:?}"),
        }
    }

    /// The retry rail is the third place the provider's 429 body reaches the screen (after
    /// `format_acp_error` and the wake rail). It must suppress the consumer-subscription pitch in
    /// BOTH auth modes: this test only covered `is_api_key_auth = true`, which is exactly how the
    /// default user kept seeing it.
    #[test]
    fn retry_exhausted_api_key_rewrites_consumer_subscription_upsell() {
        use fuigo_shell::sampling::error::{
            RATE_LIMITED_USER_MESSAGE_API_KEY, RATE_LIMITED_USER_MESSAGE_OAUTH,
        };

        let rpm = RetryState::Exhausted {
            attempts: 2,
            reason: "API error (status 429 Too Many Requests): \
                     Some resource has been exhausted: You are sending requests too quickly. \
                     Please slow down, or upgrade to a Fuigo subscription for higher limits: \
                     https://grok.com/supergrok"
                .into(),
            is_rate_limited: true,
            error_type: None,
            upstream: Default::default(),
            verdicts: None,
        };

        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(&rpm, &mut session, &mut scrollback, true);
        match last_session_event(&scrollback) {
            Some(SessionEvent::RetryFailed { error, .. }) => {
                assert_eq!(error, RATE_LIMITED_USER_MESSAGE_API_KEY);
                assert!(!error.contains("grok.com/supergrok"));
            }
            other => panic!("expected API-key rate-limit RetryFailed, got {other:?}"),
        }

        // The default user is not on an API key.
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(&rpm, &mut session, &mut scrollback, false);
        match last_session_event(&scrollback) {
            Some(SessionEvent::RetryFailed { error, .. }) => {
                assert_eq!(error, RATE_LIMITED_USER_MESSAGE_OAUTH);
                assert!(!error.contains("grok.com/supergrok"));
            }
            other => panic!("expected session rate-limit RetryFailed, got {other:?}"),
        }
    }

    #[test]
    fn retry_exhausted_non_rate_limited_does_not_set_flag() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();

        apply_retry_state(
            &RetryState::Exhausted {
                attempts: 3,
                reason: "server error".into(),
                is_rate_limited: false,
                error_type: None,
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            !session.rate_limited,
            "rate_limited flag must not be set when is_rate_limited is false"
        );
    }

    /// A rate-limit exhaustion whose flattened reason carries the free-usage code sets both flags and pushes NO generic block.
    /// The driver shows the paywall modal on PromptResponse; viewers keep no marker.
    #[test]
    fn retry_exhausted_free_usage_sets_paywall_flag_without_marker() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.in_flight_prompt = Some(InFlightPrompt {
            text: "try me again".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(2),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });

        apply_retry_state(
            &RetryState::Exhausted {
                attempts: 0,
                reason: "API error (status 429 Too Many Requests): \
                         subscription:free-usage-exhausted: You have used all your free usage."
                    .into(),
                is_rate_limited: true,
                error_type: None,
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            session.rate_limited,
            "free-usage keeps rate_limited (TurnFailed/toast suppression)"
        );
        assert!(session.free_usage_blocked);
        assert_eq!(
            scrollback.len(),
            0,
            "no RetryFailed marker — the paywall modal shows instead"
        );
        assert!(
            session.in_flight_prompt.is_none(),
            "free-usage exhaustion clears in_flight_prompt like other failures"
        );
    }

    /// The empty-response exhaustion this release exists to explain reaches the banner as
    /// "Empty response", not the generic "Request failed".
    ///
    /// The pager half of a two-ended pin on `RetryState::Exhausted.error_type`. It asserts that
    /// `apply_retry_state` hands the kind to `format_request_failure`; the shell half
    /// (`reasoning_only_storm_is_capped_and_mirrored_on_session_update`) asserts the shell stamps
    /// `SamplingErrorKind::EmptyResponse` on the exhaustion it sends. No single test walks a
    /// `retry_state` frame from one into the other -- what the pair guarantees is that NEITHER END
    /// CAN BE DELETED SILENTLY, with `SamplingErrorKind::as_str()` as the shared vocabulary.
    /// Drop the field or stop forwarding it and the user who watched "(1/3)" and "(2/3)" climb is
    /// told only that the request failed.
    #[test]
    fn retry_exhausted_empty_response_headlines_the_kind_that_ran_out_of_budget() {
        use fuigo_shell::sampling::error::SamplingErrorKind;
        let reason = "empty response from model (reasoning_only)";
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Exhausted {
                attempts: 3,
                reason: reason.into(),
                is_rate_limited: false,
                error_type: Some(SamplingErrorKind::EmptyResponse.as_str().to_string()),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback,
            false,
        );
        match last_session_event(&scrollback) {
            Some(SessionEvent::RequestFailed { status, headline, detail }) => {
                assert_eq!(status, None, "an empty response carries no HTTP status");
                assert_eq!(
                    headline, "Empty response",
                    "the exhaustion keeps the kind the shell classified"
                );
                assert_eq!(detail, "The model returned no content. Try sending again.");
            }
            other => panic!("expected an empty-response RequestFailed, got {other:?}"),
        }
    }

    /// The same exhaustion without the kind is the pre-`error_type` shape: it degrades to the
    /// generic banner. Pins what the field buys, so a wiring change cannot look like a no-op.
    #[test]
    fn retry_exhausted_without_a_kind_falls_back_to_the_generic_banner() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Exhausted {
                attempts: 3,
                reason: "empty response from model (reasoning_only)".into(),
                is_rate_limited: false,
                error_type: None,
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback,
            false,
        );
        match last_session_event(&scrollback) {
            Some(SessionEvent::RequestFailed { headline, .. }) => {
                assert_ne!(headline, "Empty response");
            }
            other => panic!("expected a RequestFailed, got {other:?}"),
        }
    }

    #[test]
    fn apply_retry_state_disk_full_pushes_session_event() {
        use fuigo_shell::extensions::notification::{
            DISK_FULL_ERROR_TYPE, DISK_FULL_USER_MESSAGE,
        };
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Failed {
                error_type: DISK_FULL_ERROR_TYPE.into(),
                message: DISK_FULL_USER_MESSAGE.into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback,
            false,
        );
        match scrollback.last().map(|e| &e.block) {
            Some(RenderBlock::SessionEvent(ev)) => {
                assert!(matches!(ev.event, SessionEvent::DiskFull));
                assert_eq!(ev.event.message(), DISK_FULL_USER_MESSAGE);
            }
            other => panic!("expected DiskFull session event, got {other:?}"),
        }
    }

    #[test]
    fn apply_retry_state_credit_limit_exhausted_preserves_in_flight_prompt() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.in_flight_prompt = Some(InFlightPrompt {
            text: "stash me".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(2),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        apply_retry_state(
            &RetryState::Exhausted {
                attempts: 3,
                reason: "status 403: run out of credits".into(),
                is_rate_limited: false,
                error_type: None,
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            session.credit_limit_blocked,
            "credit_limit_blocked must be set for credit-limit 403"
        );
        assert!(
            session.in_flight_prompt.is_some(),
            "in_flight_prompt must be preserved so PromptResponse handler can stash it"
        );
        assert_eq!(session.in_flight_prompt.unwrap().text.text, "stash me");
    }

    #[test]
    fn apply_retry_state_credit_limit_failed_preserves_in_flight_prompt() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.in_flight_prompt = Some(InFlightPrompt {
            text: "stash me too".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(3),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        apply_retry_state(
            &RetryState::Failed {
                error_type: "api".into(),
                message: "status 403: run out of credits".into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            session.credit_limit_blocked,
            "credit_limit_blocked must be set for credit-limit 403"
        );
        assert!(
            session.in_flight_prompt.is_some(),
            "in_flight_prompt must be preserved so PromptResponse handler can stash it"
        );
        assert_eq!(session.in_flight_prompt.unwrap().text.text, "stash me too");
    }

    #[test]
    fn apply_retry_state_pool_402_sets_credit_limit_blocked() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.in_flight_prompt = Some(InFlightPrompt {
            text: "pool blocked".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(5),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        apply_retry_state(
            &RetryState::Failed {
                error_type: "api".into(),
                message:
                    "API error (status 402 Payment Required): Fuigo usage balance exhausted"
                        .into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            session.credit_limit_blocked,
            "credit_limit_blocked must be set for pool 402 balance exhausted"
        );
        assert!(session.in_flight_prompt.is_some());
    }

    #[test]
    fn apply_retry_state_non_credit_limit_failed_clears_in_flight_prompt() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.in_flight_prompt = Some(InFlightPrompt {
            text: "gone".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(4),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        apply_retry_state(
            &RetryState::Failed {
                error_type: "api".into(),
                message: "internal server error".into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            !session.credit_limit_blocked,
            "credit_limit_blocked must NOT be set for non-credit-limit errors"
        );
        assert!(
            session.in_flight_prompt.is_none(),
            "in_flight_prompt must be cleared for non-credit-limit errors"
        );
    }

    #[test]
    fn is_reauthable_failure_matrix() {
        assert!(is_reauthable_failure(Some("auth"), "Unauthorized (401)"));
        assert!(is_reauthable_failure(
            Some("api"),
            "Unauthorized (401) from https://proxy/v1/responses"
        ));
        assert!(is_reauthable_failure(None, "Unauthorized (401)"));
        // legacy_auth carries its own migration guidance, so it is excluded
        assert!(!is_reauthable_failure(
            Some("legacy_auth"),
            "Unauthorized (401) ... deprecated authentication method"
        ));
        // auth_transient means the shell says the failure self-heals (refreshable credential, no sticky verdict, e.g. a post-wake network gap).
        // Even with a 401 in the message, the `/login` banner must not fire
        assert!(!is_reauthable_failure(
            Some("auth_transient"),
            "Unauthorized (401)\n\nAuthentication is temporarily unavailable"
        ));
        // Unrelated failures must not be treated as re-authable.
        assert!(!is_reauthable_failure(
            Some("api"),
            "internal server error"
        ));
        assert!(!is_reauthable_failure(Some("api"), "model not found"));
    }

    /// A 401 with `error_type == "auth"` shows the actionable re-auth prompt instead of the raw "Retry failed: Unauthorized (401) …" dump.
    #[test]
    fn apply_retry_state_auth_failure_pushes_reauth_prompt() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Failed {
                upstream: Default::default(),
                error_type: "auth".into(),
                message: "Unauthorized (401) from https://cli-chat-proxy.grok.com/v1/messages: \
                          no auth context"
                    .into(),
                          verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            matches!(
                last_session_event(&scrollback),
                Some(SessionEvent::ReAuthRequired)
            ),
            "auth 401 must surface the actionable re-auth prompt"
        );
        assert!(!session.credit_limit_blocked);
    }

    /// A recoverable auth failure preserves `in_flight_prompt` so the PromptResponse handler can stash it for auto-resubmit after re-auth.
    #[test]
    fn apply_retry_state_auth_failure_preserves_in_flight_prompt() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.in_flight_prompt = Some(InFlightPrompt {
            text: "retry after login".into(),
            images: Vec::new(),
            scrollback_entry: EntryId::new(5),
            combined_scrollback_entries: Vec::new(),
            chip_elements: Vec::new(),
        });
        apply_retry_state(
            &RetryState::Failed {
                error_type: "auth".into(),
                message: "Unauthorized (401) from https://proxy/v1/messages".into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            session.in_flight_prompt.is_some(),
            "in_flight_prompt must be preserved on a recoverable auth failure"
        );
        assert_eq!(session.in_flight_prompt.unwrap().text.text, "retry after login");
    }

    /// A 401 reported with a non-auth `error_type` but an "Unauthorized (401)" message (the `SamplingErrorKind::Api` path) also prompts.
    #[test]
    fn apply_retry_state_401_message_without_auth_type_prompts_reauth() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Failed {
                error_type: "api".into(),
                message: "Unauthorized (401) from https://proxy/v1/responses: invalid credentials"
                    .into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(matches!(
            last_session_event(&scrollback),
            Some(SessionEvent::ReAuthRequired)
        ));
    }

    /// Legacy WebLogin auth keeps its verbose message (with `fuigo logout` / `fuigo login` guidance), not the generic re-auth prompt.
    #[test]
    fn apply_retry_state_legacy_auth_keeps_detailed_message() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Failed {
                error_type: "legacy_auth".into(),
                message: "Unauthorized (401) ... deprecated authentication method (WebLogin) ... \
                          run `fuigo logout` then `fuigo login`"
                    .into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(matches!(
            last_session_event(&scrollback),
            Some(SessionEvent::RetryFailed { .. })
        ));
    }

    /// Non-auth terminal failures render the formatted RequestFailed banner (same visual treatment as 401 re-auth), not a raw RetryFailed dump.
    #[test]
    fn apply_retry_state_generic_failure_shows_request_failed_banner() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Failed {
                error_type: "api".into(),
                message: r#"API error (status 500 Internal Server Error): {"error":"upstream exploded"}"#.into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        match last_session_event(&scrollback) {
            Some(SessionEvent::RequestFailed {
                status,
                headline,
                detail,
            }) => {
                assert_eq!(status, Some(500));
                assert_eq!(headline, "Server error (500)");
                assert_eq!(
                    detail,
                    "Something went wrong on our side. Wait a minute and send again."
                );
            }
            other => panic!("expected RequestFailed, got {other:?}"),
        }
    }

    #[test]
    fn apply_retry_state_403_shows_clean_denied_banner() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Failed {
                error_type: "api".into(),
                message: "API error (status 403 Forbidden): Access to the chat endpoint is denied"
                    .into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback,
            false,
        );
        match last_session_event(&scrollback) {
            Some(SessionEvent::RequestFailed {
                status,
                headline,
                detail,
            }) => {
                assert_eq!(status, Some(403));
                assert_eq!(headline, "Request denied (403)");
                assert_eq!(detail, "Access to the chat endpoint is denied");
            }
            other => panic!("expected RequestFailed, got {other:?}"),
        }
    }

    /// A context overflow shows the actionable `ContextTooLarge` prompt (not the raw `RetryFailed`).
    /// `PromptResponse` then suppresses the redundant `TurnFailed`.
    #[test]
    fn apply_retry_state_context_length_shows_context_too_large() {
        use fuigo_shell::extensions::notification::CONTEXT_LENGTH_ERROR_TYPE;
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Failed {
                upstream: Default::default(),
                error_type: CONTEXT_LENGTH_ERROR_TYPE.into(),
                message: "API error (status 500): the prompt is too long for this model's \
                          context window"
                    .into(),
                          verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            matches!(
                last_session_event(&scrollback),
                Some(SessionEvent::ContextTooLarge)
            ),
            "context overflow must surface the actionable ContextTooLarge prompt"
        );
    }

    /// A message worded like an overflow but without `error_type=context_length` must not take the ContextTooLarge path.
    /// The shell is what tags overflow.
    #[test]
    fn apply_retry_state_overflow_copy_without_type_is_not_context_too_large() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        apply_retry_state(
            &RetryState::Failed {
                upstream: Default::default(),
                error_type: "api".into(),
                message: "API error (status 500): the prompt is too long for this model's \
                          context window"
                    .into(),
                          verdicts: None,
            },
            &mut session,
            &mut scrollback,
            false,
        );
        assert!(
            matches!(
                last_session_event(&scrollback),
                Some(SessionEvent::RequestFailed { .. })
            ),
            "without error_type=context_length this is a generic banner, not overflow UX"
        );
    }

    /// The compaction handler may already have shown its "too large to compact" message.
    /// The overflow path then does NOT stack a second `ContextTooLarge` prompt on top.
    #[test]
    fn apply_retry_state_context_length_does_not_duplicate_compaction_failed() {
        use fuigo_shell::extensions::notification::CONTEXT_LENGTH_ERROR_TYPE;
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        scrollback.push_block(RenderBlock::session_event(SessionEvent::CompactionFailed {
            error: "this conversation is too large to compact.".into(),
        }));
        apply_retry_state(
            &RetryState::Failed {
                error_type: CONTEXT_LENGTH_ERROR_TYPE.into(),
                message: "the prompt is too long for this model's context window".into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            matches!(
                last_session_event(&scrollback),
                Some(SessionEvent::CompactionFailed { .. })
            ),
            "must not push a duplicate prompt on top of CompactionFailed"
        );
    }

    #[test]
    fn apply_compaction_completed_defers_message_until_turn_end() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        session.set_compaction_activity(Some(TurnActivity::AutoCompacting));
        let update = FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(858_000),
            tokens_after: 66_000,
            elapsed_ms: Some(500),
            summary_preview: None,
        };
        assert!(apply_session_event(&update, &mut session, &mut scrollback, false));
        assert_eq!(
            scrollback.len(),
            0,
            "live compaction completion must be deferred, not pushed immediately"
        );

        session.note_context_used(43_000);

        session.finish_turn(&mut scrollback,
        );
        match last_session_event(&scrollback) {
            Some(SessionEvent::CompactionCompleted {
                tokens_before,
                tokens_after,
                ..
            }) => {
                assert_eq!(tokens_before, Some(858_000));
                assert_eq!(
                    tokens_after, 43_000,
                    "must flush the model-confirmed count, not the 66k estimate"
                );
            }
            other => panic!("expected deferred CompactionCompleted, got {other:?}"),
        }
    }

    #[test]
    fn apply_compaction_completed_falls_back_to_estimate_without_confirmation() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        // Announced, so the line is deferred to the turn's end: the case whose fallback this test covers. An unannounced
        // Completed is the idle one, shown at once (idle_compaction_completed_without_started_shows_at_once...).
        session.set_compaction_activity(Some(TurnActivity::AutoCompacting));
        let update = FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(90_000),
            tokens_after: 20_000,
            elapsed_ms: Some(500),
            summary_preview: None,
        };
        assert!(apply_session_event(&update, &mut session, &mut scrollback, false));
        session.finish_turn(&mut scrollback,
        );
        match last_session_event(&scrollback) {
            Some(SessionEvent::CompactionCompleted { tokens_after, .. }) => {
                assert_eq!(
                    tokens_after, 20_000,
                    "fallback to estimate when unconfirmed"
                );
            }
            other => panic!("expected fallback CompactionCompleted, got {other:?}"),
        }
    }

    /// R-436 (2): an idle compaction sends Completed without Started while no turn runs. Its line shows at once with
    /// its own count; a later turn's count and answer never land on it, and the draft being typed stays as it is.
    #[test]
    fn idle_compaction_completed_without_started_shows_at_once_with_its_own_count() {
        let mut app = make_app_with_agent("sess-1");
        let draft_cursor = {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            assert!(agent.session.state.is_idle());
            agent.prompt.set_text("half-typed draft");
            agent.todo.update_todos(vec![fuigo_shell::tools::TodoItem {
                content: "finish the review".into(),
                priority: Default::default(),
                status: fuigo_shell::tools::TodoStatus::Pending,
                meta: None,
            }]);
            agent.session.compact_held_prompt = Some(InFlightPrompt {
                text: "held".into(),
                images: Vec::new(),
                scrollback_entry: EntryId::new(1),
                combined_scrollback_entries: Vec::new(),
                chip_elements: Vec::new(),
            });
            agent.prompt.cursor()
        };
        let _ = handle(
            make_ext_session_notification(
                "sess-1",
                FuigoSessionUpdate::AutoCompactCompleted {
                    tokens_before: Some(240_000),
                    tokens_after: 31_000,
                    elapsed_ms: Some(9_000),
                    summary_preview: None,
                },
            ),
            &mut app,
        );
        let agent = app.agents.get_mut(&AgentId(0)).unwrap();
        match last_session_event(&agent.scrollback) {
            Some(SessionEvent::CompactionCompleted {
                tokens_before,
                tokens_after,
                ..
            }) => {
                assert_eq!(tokens_before, Some(240_000));
                assert_eq!(tokens_after, 31_000, "its own count");
            }
            other => panic!("expected the idle compaction line at once, got {other:?}"),
        }
        assert_eq!(agent.prompt.text(), "half-typed draft", "the draft is untouched");
        assert_eq!(agent.prompt.cursor(), draft_cursor);
        assert_eq!(agent.todo.counts().pending, 1, "REVIEW-2 item 11: the todo pane stays");
        assert!(agent.session.compact_held_prompt.is_some(), "REVIEW-2 item 11: the held prompt stays");
        // The next turn: its count and its end add no compaction line, and its answer lands below.
        agent.session.state = AgentState::TurnRunning;
        agent.session.note_context_used(52_000);
        agent.scrollback.push_block(RenderBlock::system("the later answer".to_string()));
        agent.session.finish_turn(&mut agent.scrollback);
        let compaction_lines: Vec<usize> = (0..agent.scrollback.len())
            .filter(|&i| {
                agent.scrollback.get(i).is_some_and(|e| {
                    matches!(&e.block, RenderBlock::SessionEvent(ev) if matches!(ev.event, SessionEvent::CompactionCompleted { .. }))
                })
            })
            .collect();
        let answer = (0..agent.scrollback.len())
            .find(|&i| {
                agent
                    .scrollback
                    .get(i)
                    .is_some_and(|e| matches!(&e.block, RenderBlock::System(_)))
            })
            .expect("the later answer");
        assert_eq!(compaction_lines.len(), 1, "one compaction line, never a second one with the later count");
        assert!(compaction_lines[0] < answer, "the line stays above the later answer");
    }

    #[test]
    fn apply_compaction_completed_renders_immediately_during_replay() {
        let mut session = make_session(Some("s1"));
        session.loading_replay = true;
        let mut scrollback = ScrollbackState::new();
        let update = FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(90_000),
            tokens_after: 20_000,
            elapsed_ms: Some(500),
            summary_preview: None,
        };
        assert!(apply_session_event(&update, &mut session, &mut scrollback, false));
        match last_session_event(&scrollback) {
            Some(SessionEvent::CompactionCompleted { tokens_after, .. }) => {
                assert_eq!(
                    tokens_after, 20_000,
                    "replay renders the recorded count immediately"
                );
            }
            other => panic!("expected immediate CompactionCompleted on replay, got {other:?}"),
        }
    }

    #[test]
    fn deferred_compaction_flushes_confirmed_count_over_estimate_refresh() {
        let mut agent = make_agent(Some("s1"));
        agent
            .session
            .set_compaction_activity(Some(TurnActivity::AutoCompacting));

        let update = FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(858_000),
            tokens_after: 66_000,
            elapsed_ms: Some(500),
            summary_preview: None,
        };
        assert!(apply_session_event(
            &update,
            &mut agent.session,
            &mut agent.scrollback, false));

        refresh_context_used(&mut agent, 66_000);
        confirm_context_used(&mut agent, 43_000);

        agent.session.finish_turn(&mut agent.scrollback,
        );
        match last_session_event(&agent.scrollback) {
            Some(SessionEvent::CompactionCompleted {
                tokens_before,
                tokens_after,
                ..
            }) => {
                assert_eq!(tokens_before, Some(858_000));
                assert_eq!(
                    tokens_after, 43_000,
                    "deferred line must flush the confirmed 43k, not the 66k \
                     estimate refresh that updated the bar first"
                );
            }
            other => panic!("expected deferred CompactionCompleted, got {other:?}"),
        }
    }

    #[test]
    fn compaction_lifecycle_refreshes_context_bar_from_trigger_counts() {
        // Started refreshes with the count the trigger fired on; the banner percentage derives from it
        // Completed refreshes with the post-compact count
        // Failed/Cancelled carry no count; the next meta.totalTokens restamps
        let started = FuigoSessionUpdate::AutoCompactStarted {
            tokens_used: 460_231,
            context_window: 500_000,
            percentage: 92,
            reason: "threshold".into(),
        };
        assert_eq!(compaction_context_refresh(&started), Some(460_231));
        let completed = FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(460_231),
            tokens_after: 21_502,
            elapsed_ms: Some(500),
            summary_preview: None,
        };
        assert_eq!(compaction_context_refresh(&completed), Some(21_502));
        let failed = FuigoSessionUpdate::AutoCompactFailed { error: "e".into() };
        assert_eq!(compaction_context_refresh(&failed), None);
        let cancelled = FuigoSessionUpdate::AutoCompactCancelled {
            reason: fuigo_shell::extensions::notification::AutoCompactCancelReason::UserCancelled,
        };
        assert_eq!(compaction_context_refresh(&cancelled), None);
    }

    #[test]
    fn apply_unhandled_event_returns_false() {
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();
        let update = FuigoSessionUpdate::MemoryFlushStarted;
        assert!(!apply_session_event(&update, &mut session, &mut scrollback, false));
    }

    // ── handle_child_session_notification ──────────────────────────────

    #[test]
    fn child_compact_completed_updates_subagent_info() {
        let mut agent = make_agent(Some("root-sess"));
        let child_sid = "child-sess-1";
        agent
            .subagent_sessions
            .insert(child_sid.into(), make_subagent_info(child_sid));
        let child_view = make_agent(Some(child_sid));
        agent
            .subagent_views
            .insert(child_sid.into(), Box::new(child_view));

        let update = FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(90000),
            tokens_after: 25000,
            elapsed_ms: Some(300),
            summary_preview: None,
        };
        let changed = handle_child_session_notification(update, child_sid, None, &mut agent, false);
        assert!(changed);

        let info = agent.subagent_sessions.get(child_sid).unwrap();
        assert_eq!(info.tokens_used, Some(25000));
        // 25000 tokens of the default 131072 window rounds to 19 percent
        assert_eq!(info.context_usage_pct, Some(19));

        // The child view's context_state.used (context-bar numerator) must also be reset; see handle_child_session_notification
        let child_view = agent.subagent_views.get(child_sid).unwrap();
        assert_eq!(
            child_view.context_state.as_ref().map(|c| c.used),
            Some(25000)
        );
    }

    #[test]
    fn child_compact_started_refreshes_context_used() {
        // Started carries the count the trigger fired on; the child view must refresh like the root path so the subagent bar matches the banner
        let mut agent = make_agent(Some("root-sess"));
        let child_sid = "child-sess-3";
        agent
            .subagent_sessions
            .insert(child_sid.into(), make_subagent_info(child_sid));
        let mut child_view = make_agent(Some(child_sid));
        child_view.context_state = Some(fuigo_shell::session::ContextInfo::from_notification(
            90_000, 131_072,
        ));
        agent
            .subagent_views
            .insert(child_sid.into(), Box::new(child_view));

        let update = FuigoSessionUpdate::AutoCompactStarted {
            tokens_used: 95_000,
            context_window: 131_072,
            percentage: 72,
            reason: "threshold".into(),
        };
        let _ = handle_child_session_notification(update, child_sid, None, &mut agent, false);

        let child_view = agent.subagent_views.get(child_sid).unwrap();
        assert_eq!(
            child_view.context_state.as_ref().map(|c| c.used),
            Some(95_000)
        );
    }

    #[test]
    fn child_notification_without_view_returns_false() {
        let mut agent = make_agent(Some("root-sess"));
        // No child view is registered
        let update = FuigoSessionUpdate::AutoCompactStarted {
            tokens_used: 90000,
            context_window: 131072,
            percentage: 85,
            reason: "threshold".into(),
        };
        let changed = handle_child_session_notification(update, "unknown-child", None, &mut agent, false);
        assert!(!changed);
    }

    #[test]
    fn child_compact_completed_without_view_returns_false() {
        let mut agent = make_agent(Some("root-sess"));
        let child_sid = "child-sess-2";
        // SubagentInfo exists but no child view (race between notification and spawn).
        agent
            .subagent_sessions
            .insert(child_sid.into(), make_subagent_info(child_sid));

        let update = FuigoSessionUpdate::AutoCompactCompleted {
            tokens_before: Some(90000),
            tokens_after: 25000,
            elapsed_ms: Some(300),
            summary_preview: None,
        };
        let changed = handle_child_session_notification(update, child_sid, None, &mut agent, false);
        // No child_view means nothing visible changed, so it must not trigger a redraw
        assert!(!changed);
        // SubagentInfo is still updated for data correctness even though nothing redraws
        let info = agent.subagent_sessions.get(child_sid).unwrap();
        assert_eq!(info.tokens_used, Some(25000));
        assert_eq!(info.context_usage_pct, Some(19));
    }

    #[test]
    fn child_unknown_event_returns_false() {
        let mut agent = make_agent(Some("root-sess"));
        let update = FuigoSessionUpdate::MemoryFlushStarted;
        let changed = handle_child_session_notification(update, "child-1", None, &mut agent, false);
        assert!(!changed);
    }

    #[test]
    fn tool_call_delta_chunk_sets_writing_activity() {
        let mut app = make_app_with_agent("sess-1");
        app.agents.get_mut(&AgentId(0)).unwrap().session.state = AgentState::TurnRunning;

        let changed = handle(
            make_ext_session_notification(
                "sess-1",
                FuigoSessionUpdate::ToolCallDeltaChunk {
                    tool_call_id: Some("call_1".into()),
                    tool_index: 0,
                    name: Some("spawn_subagent".into()),
                    arguments_delta: None,
                },
            ),
            &mut app,
        );
        assert!(changed, "first delta must request a redraw");
        let agent = app.agents.get(&AgentId(0)).unwrap();
        let Some(TurnActivity::WritingToolCall(writing)) = agent.session.tracker.activity() else {
            panic!("expected WritingToolCall activity");
        };
        assert_eq!(writing.label(), "Writing subagent prompt…");
    }

    /// A delta-first turn still counts as first activity: the rewind stash drops and the TTFA timestamp is stamped.
    #[test]
    fn tool_call_delta_chunk_clears_in_flight_prompt() {
        let mut app = make_app_with_agent("sess-1");
        let started = Instant::now();
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.session.state = AgentState::TurnRunning;
            agent.turn_started_at = Some(started);
            agent.session.in_flight_prompt = Some(InFlightPrompt {
                text: "hi".into(),
                images: Vec::new(),
                scrollback_entry: EntryId::new(1),
                combined_scrollback_entries: Vec::new(),
                chip_elements: Vec::new(),
            });
        }

        let _ = handle(
            make_ext_session_notification(
                "sess-1",
                FuigoSessionUpdate::ToolCallDeltaChunk {
                    tool_call_id: Some("call_1".into()),
                    tool_index: 0,
                    name: Some("write".into()),
                    arguments_delta: None,
                },
            ),
            &mut app,
        );
        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert!(
            agent.session.in_flight_prompt.is_none(),
            "first activity on the delta rail must drop the rewind stash"
        );
        assert_eq!(
            agent.first_activity_logged_for,
            Some(started),
            "TTFA must be stamped for a delta-first turn"
        );
    }

    /// Hook / image-intake diagnostics must not consume the Ctrl+C rewind stash.
    #[test]
    fn hook_and_image_intake_notifications_keep_in_flight_prompt() {
        let updates = [
            FuigoSessionUpdate::HookExecution {
                event_name: "user_prompt_submit".into(),
                tool_name: None,
                tool_call_id: None,
                prompt_id: Some("p1".into()),
                runs: vec![],
            },
            FuigoSessionUpdate::ImageCompressed {
                images: vec![],
                message: "resized".into(),
            },
            FuigoSessionUpdate::ImageDropped { notes: vec![] },
            FuigoSessionUpdate::HistoryRepaired {
                message: "Session history repaired: test".into(),
            },
        ];
        for update in updates {
            let label = format!("{update:?}");
            let mut app = make_app_with_agent("sess-1");
            {
                let agent = app.agents.get_mut(&AgentId(0)).unwrap();
                agent.session.state = AgentState::TurnRunning;
                agent.turn_started_at = Some(Instant::now());
                agent.session.in_flight_prompt = Some(InFlightPrompt {
                    text: "hi".into(),
                    images: Vec::new(),
                    scrollback_entry: EntryId::new(1),
                    combined_scrollback_entries: Vec::new(),
                    chip_elements: Vec::new(),
                });
            }

            let _ = handle(make_ext_session_notification("sess-1", update), &mut app);

            let agent = app.agents.get(&AgentId(0)).unwrap();
            assert!(
                agent.session.in_flight_prompt.is_some(),
                "intake diagnostic must not eat the rewind stash: {label}"
            );
        }
    }

    /// Deltas carry no prompt id, so while a wake turn is in flight the chunk is dropped whole.
    /// That means no tracker write, no rewind-stash consumption, no TTFA stamp.
    #[test]
    fn wake_gated_delta_chunk_is_fully_inert() {
        let mut app = make_app_with_agent("sess-1");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.session.state = AgentState::TurnRunning;
            agent.turn_started_at = Some(Instant::now());
            agent.session.in_flight_prompt = Some(InFlightPrompt {
                text: "hi".into(),
                images: Vec::new(),
                scrollback_entry: EntryId::new(1),
                combined_scrollback_entries: Vec::new(),
                chip_elements: Vec::new(),
            });
            agent
                .session
                .tracker
                .set_retry_activity(Some(crate::acp::tracker::TurnActivity::Retrying {
                    attempt: 1,
                    max_retries: 3,
                    reason: "overloaded".into(),
                    error_type: None,
                    verdicts: None,
                }));
            agent.running_wake_turn = Some(crate::app::agent_view::RunningWakeTurn {
                prompt_id: "task-completed-1".into(),
                cancel_sent: false,
            });
        }

        let changed = handle(
            make_ext_session_notification(
                "sess-1",
                FuigoSessionUpdate::ToolCallDeltaChunk {
                    tool_call_id: Some("call_1".into()),
                    tool_index: 0,
                    name: Some("write".into()),
                    arguments_delta: None,
                },
            ),
            &mut app,
        );
        assert!(!changed);
        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert!(
            agent.session.in_flight_prompt.is_some(),
            "a dropped delta must not eat the rewind stash"
        );
        assert_eq!(agent.first_activity_logged_for, None);
        assert!(
            matches!(
                agent.session.tracker.activity(),
                Some(TurnActivity::Retrying { .. })
            ),
            "wake-attributable delta must not clear the local turn's retry override"
        );
    }

    /// Defense-in-depth: the shell never emits replay-marked deltas.
    #[test]
    fn tool_call_delta_chunk_ignored_during_replay() {
        let mut app = make_app_with_agent("sess-1");
        {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.session.state = AgentState::TurnRunning;
            agent.session.loading_replay = true;
            agent.session.in_flight_prompt = Some(InFlightPrompt {
                text: "hi".into(),
                images: Vec::new(),
                scrollback_entry: EntryId::new(1),
                combined_scrollback_entries: Vec::new(),
                chip_elements: Vec::new(),
            });
        }

        let (tx, _rx) = tokio::sync::oneshot::channel();
        let payload = SessionNotification {
            session_id: acp::SessionId::new("sess-1"),
            update: FuigoSessionUpdate::ToolCallDeltaChunk {
                tool_call_id: Some("call_1".into()),
                tool_index: 0,
                name: Some("write".into()),
                arguments_delta: Some("{".into()),
            },
            meta: Some(serde_json::json!({ "isReplay": true })),
        };
        let raw = serde_json::value::to_raw_value(&payload).unwrap();
        let request = acp::ExtNotification::new("fuigo/session_notification", raw.into());
        let changed = handle(
            AcpClientMessage::ExtNotification(fuigo_acp_lib::AcpArgs {
                request,
                response_tx: tx,
            }),
            &mut app,
        );
        assert!(!changed);
        let agent = app.agents.get(&AgentId(0)).unwrap();
        assert_eq!(
            agent.session.tracker.activity(),
            None,
            "replayed delta must not set a writing label"
        );
        assert!(
            agent.session.in_flight_prompt.is_some(),
            "a dropped delta must not eat the rewind stash"
        );
    }

    // ── apply_retry_state ─────────────────────────────────────────────

    #[test]
    fn retry_failed_encrypted_content_sets_model_incompatible() {
        use fuigo_shell::extensions::notification::RetryState;
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();

        assert!(!session.model_incompatible);
        apply_retry_state(
            &RetryState::Failed {
                error_type: "encrypted_content_mismatch".into(),
                message: "incompatible history".into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            session.model_incompatible,
            "encrypted_content_mismatch should set model_incompatible flag"
        );
    }

    #[test]
    fn retry_failed_other_type_does_not_set_model_incompatible() {
        use fuigo_shell::extensions::notification::RetryState;
        let mut session = make_session(Some("s1"));
        let mut scrollback = ScrollbackState::new();

        apply_retry_state(
            &RetryState::Failed {
                error_type: "api_400".into(),
                message: "bad request".into(),
                upstream: Default::default(),
                verdicts: None,
            },
            &mut session,
            &mut scrollback, false);
        assert!(
            !session.model_incompatible,
            "non-encrypted_content error types must not set model_incompatible"
        );
    }

    fn summary_generated_ext(
        session_id: &str,
        title: &str,
        title_is_manual: bool,
    ) -> acp::ExtNotification {
        let meta = if title_is_manual {
            Some(fuigo_shell::extensions::notification::title_is_manual_meta())
        } else {
            None
        };
        let notif = SessionNotification {
            session_id: acp::SessionId::new(session_id),
            update: FuigoSessionUpdate::SessionSummaryGenerated {
                session_summary: title.into(),
            },
            meta,
        };
        let raw = serde_json::value::to_raw_value(&notif).unwrap();
        acp::ExtNotification::new("fuigo/session_notification", std::sync::Arc::from(raw))
    }

    #[test]
    fn manual_title_notification_sets_display_name_without_entity_decode() {
        let mut app = make_app_with_agent("sess-1");
        let changed = handle_session_notification(
            &summary_generated_ext("sess-1", "a &amp; b", true),
            &mut app,
        );
        assert!(changed);
        let agent = &app.agents[&AgentId(0)];
        assert_eq!(
            agent.display_name.as_deref(),
            Some("a &amp; b"),
            "manual meta must set display_name from the raw title"
        );
        assert_eq!(
            agent.generated_session_title.as_deref(),
            Some("a &amp; b"),
            "manual meta must skip HTML-entity decode"
        );
    }

    #[test]
    fn auto_title_blank_after_sanitize_does_not_clear_existing() {
        let mut app = make_app_with_agent("sess-1");
        app.agents.get_mut(&AgentId(0)).unwrap().generated_session_title =
            Some("Keep Me".into());
        assert!(handle_session_notification(
            &summary_generated_ext("sess-1", "\u{1b}\u{07}", false),
            &mut app,
        ));
        assert_eq!(
            app.agents[&AgentId(0)]
                .generated_session_title
                .as_deref(),
            Some("Keep Me"),
            "control-only auto replay must not wipe an existing title"
        );
    }

    #[test]
    fn auto_title_notification_does_not_set_display_name() {
        let mut app = make_app_with_agent("sess-1");
        let changed = handle_session_notification(
            &summary_generated_ext("sess-1", "a &amp; b", false),
            &mut app,
        );
        assert!(changed);
        let agent = &app.agents[&AgentId(0)];
        assert!(
            agent.display_name.is_none(),
            "auto titles must not promote to display_name"
        );
        assert_eq!(
            agent.generated_session_title.as_deref(),
            Some("a & b"),
            "auto titles still HTML-entity-decode"
        );
    }

    #[test]
    fn auto_title_notification_does_not_clobber_existing_display_name() {
        let mut app = make_app_with_agent("sess-1");
        app.agents.get_mut(&AgentId(0)).unwrap().display_name = Some("Pinned".into());
        let changed = handle_session_notification(
            &summary_generated_ext("sess-1", "a &amp; b", false),
            &mut app,
        );
        assert!(changed);
        let agent = &app.agents[&AgentId(0)];
        assert_eq!(agent.display_name.as_deref(), Some("Pinned"));
        assert_eq!(agent.generated_session_title.as_deref(), Some("a & b"));
    }

    #[test]
    fn manual_meta_false_clears_display_name() {
        let mut app = make_app_with_agent("sess-1");
        app.agents.get_mut(&AgentId(0)).unwrap().display_name = Some("Pinned".into());
        app.agents.get_mut(&AgentId(0)).unwrap().generated_session_title =
            Some("Pinned".into());
        let n = SessionNotification {
            session_id: acp::SessionId::new("sess-1"),
            update: FuigoSessionUpdate::SessionSummaryGenerated {
                session_summary: String::new(),
            },
            meta: Some(serde_json::json!({ "fuigo/titleIsManual": false })),
        };
        let raw = serde_json::value::to_raw_value(&n).unwrap();
        let notif = acp::ExtNotification::new("fuigo/session_notification", std::sync::Arc::from(raw));
        assert!(handle_session_notification(&notif, &mut app));
        let agent = &app.agents[&AgentId(0)];
        assert!(
            agent.display_name.is_none(),
            "explicit unpin meta must clear display_name"
        );
        assert!(
            agent.generated_session_title.is_none(),
            "empty unpin summary must drop the follower's manual generated title"
        );
    }

    #[test]
    fn manual_meta_false_empty_summary_keeps_leftover_auto_title() {
        let mut app = make_app_with_agent("sess-1");
        app.agents.get_mut(&AgentId(0)).unwrap().display_name = Some("Pinned".into());
        app.agents.get_mut(&AgentId(0)).unwrap().generated_session_title =
            Some("Auto".into());
        let n = SessionNotification {
            session_id: acp::SessionId::new("sess-1"),
            update: FuigoSessionUpdate::SessionSummaryGenerated {
                session_summary: String::new(),
            },
            meta: Some(serde_json::json!({ "fuigo/titleIsManual": false })),
        };
        let raw = serde_json::value::to_raw_value(&n).unwrap();
        let notif = acp::ExtNotification::new("fuigo/session_notification", std::sync::Arc::from(raw));
        assert!(handle_session_notification(&notif, &mut app));
        let agent = &app.agents[&AgentId(0)];
        assert!(
            agent.display_name.is_none(),
            "explicit unpin meta must still clear display_name"
        );
        assert_eq!(
            agent.generated_session_title.as_deref(),
            Some("Auto"),
            "empty unpin fan-out must not wipe a leftover auto title"
        );
    }

    #[test]
    fn auto_title_notification_strips_controls_and_caps() {
        use fuigo_shell::session::persistence::MAX_TITLE_SCALARS;
        let mut app = make_app_with_agent("sess-1");
        let dirty = format!(
            "ok\u{1b}]0;PWNED\u{07}{}",
            "é".repeat(MAX_TITLE_SCALARS + 5)
        );
        assert!(handle_session_notification(
            &summary_generated_ext("sess-1", &dirty, false),
            &mut app,
        ));
        const PREFIX: &str = "ok";
        let expected = format!(
            "{PREFIX}{}",
            "é".repeat(MAX_TITLE_SCALARS - PREFIX.chars().count())
        );
        let agent = &app.agents[&AgentId(0)];
        assert!(
            agent.display_name.is_none(),
            "auto titles must not promote to display_name"
        );
        assert_eq!(
            agent.generated_session_title.as_deref(),
            Some(expected.as_str())
        );
    }

    #[test]
    fn manual_title_notification_strips_controls_and_caps() {
        use fuigo_shell::session::persistence::MAX_TITLE_SCALARS;
        let mut app = make_app_with_agent("sess-1");
        let dirty = format!("ok\u{1b}]0;PWNED\u{07}{}", "é".repeat(MAX_TITLE_SCALARS + 5));
        assert!(handle_session_notification(
            &summary_generated_ext("sess-1", &dirty, true),
            &mut app,
        ));
        const PREFIX: &str = "ok";
        let expected = format!(
            "{PREFIX}{}",
            "é".repeat(MAX_TITLE_SCALARS - PREFIX.chars().count())
        );
        let agent = &app.agents[&AgentId(0)];
        assert_eq!(agent.display_name.as_deref(), Some(expected.as_str()));
        assert_eq!(
            agent.generated_session_title.as_deref(),
            Some(expected.as_str())
        );
    }

    // ── HooksChanged (fuigo/session/update push) ─────────────────────────

    fn hooks_changed_ext(
        session_id: &str,
        hooks: Vec<fuigo_hooks_plugins_types::HookInfo>,
    ) -> acp::ExtNotification {
        let notif = SessionNotification {
            session_id: acp::SessionId::new(session_id),
            update: FuigoSessionUpdate::HooksChanged {
                hooks,
                project_trusted: true,
                load_errors: Vec::new(),
            },
            meta: None,
        };
        let raw = serde_json::value::to_raw_value(&notif).unwrap();
        acp::ExtNotification::new("fuigo/session_notification", std::sync::Arc::from(raw))
    }

    fn push_hook(name: &str, source_dir: &str) -> fuigo_hooks_plugins_types::HookInfo {
        fuigo_hooks_plugins_types::HookInfo {
            name: name.to_string(),
            event: fuigo_hooks_plugins_types::HookEvent::PreToolUse,
            handler_type: fuigo_hooks_plugins_types::HookHandlerType::Command,
            matcher: None,
            command: Some("/bin/true".to_string()),
            url: None,
            timeout_ms: 10_000,
            source_dir: source_dir.to_string(),
            disabled: false,
            pinned: false,
            removable: false,
            health: Default::default(),
            source_file: None,
            prompt_preview: None,
            model: None,
            handler_kind: None,
        }
    }

    /// The `HooksChanged` push is the channel late-arriving hooks come through.
    /// Driven end-to-end through `handle_session_notification`: an empty first
    /// push must not finish group-collapse seeding, the first non-empty push
    /// applies the collapsed default, and later pushes preserve expand state.
    #[test]
    fn hooks_changed_push_seeds_group_collapse_on_first_non_empty_delivery() {
        use crate::views::extensions_modal::{ExtensionsModalState, ExtensionsTab, TabDataState};

        let mut app = make_app_with_agent("sess-1");
        app.agents.get_mut(&AgentId(0)).unwrap().extensions_modal =
            Some(ExtensionsModalState::new(ExtensionsTab::Hooks));

        // Empty first push: loads data but must leave seeding open.
        assert!(handle_session_notification(
            &hooks_changed_ext("sess-1", Vec::new()),
            &mut app,
        ));
        {
            let modal = app.agents[&AgentId(0)].extensions_modal.as_ref().unwrap();
            assert!(matches!(modal.hooks_data, TabDataState::Loaded(_)));
            assert!(
                modal.hooks_collapsed_groups.is_empty(),
                "empty first push must not seed any collapsed groups"
            );
        }

        // First non-empty push: every source group gets the collapsed default.
        let hooks = vec![push_hook("a", "/src1"), push_hook("b", "/src2")];
        assert!(handle_session_notification(
            &hooks_changed_ext("sess-1", hooks.clone()),
            &mut app,
        ));
        {
            let modal = app.agents[&AgentId(0)].extensions_modal.as_ref().unwrap();
            assert!(modal.hooks_collapsed_groups.contains("/src1"));
            assert!(modal.hooks_collapsed_groups.contains("/src2"));
        }

        // User expands /src1; a later push must not re-collapse it.
        app.agents
            .get_mut(&AgentId(0))
            .unwrap()
            .extensions_modal
            .as_mut()
            .unwrap()
            .hooks_collapsed_groups
            .remove("/src1");
        assert!(handle_session_notification(
            &hooks_changed_ext("sess-1", hooks),
            &mut app,
        ));
        let modal = app.agents[&AgentId(0)].extensions_modal.as_ref().unwrap();
        assert!(!modal.hooks_collapsed_groups.contains("/src1"));
        assert!(modal.hooks_collapsed_groups.contains("/src2"));
    }


    #[test]
    fn r367_key_budget_refusal_toast_names_the_spend_limit() {
        let shows_spend_toast = |upstream, message: &str| {
            let mut app = make_app_with_agent("sess-1");
            let notif = SessionNotification {
                session_id: acp::SessionId::new("sess-1"),
                update: FuigoSessionUpdate::RetryState(RetryState::Failed {
                    error_type: "api".into(),
                    message: message.into(),
                    upstream,
                    verdicts: None,
                }),
                meta: None,
            };
            let raw = serde_json::value::to_raw_value(&notif).unwrap();
            handle_session_notification(
                &acp::ExtNotification::new("fuigo/session_notification", std::sync::Arc::from(raw)),
                &mut app,
            );
            let agent = &app.agents[&AgentId(0)];
            agent.toast.as_ref().is_some_and(|t| t.0 == "API key monthly spend limit reached")
        };
        let fixtures = include_str!(
            "../../../../../fuigo-sampling-types/tests/fixtures/busyloop_expected_v21.tsv"
        );
        for (id, expected) in [("X8", false), ("X6", true)] {
            let row = fixtures.lines().find(|line| line.starts_with(&format!("{id}\t"))).unwrap();
            let fields: Vec<_> = row.split('\t').collect();
            let body: serde_json::Value = serde_json::from_str(fields[5]).unwrap();
            let upstream = fuigo_sampling_types::refusal::fuigo_upstream(
                fields[3].parse().unwrap(),
                &serde_json::from_str(fields[4]).unwrap(),
                &body,
            );
            assert_eq!(shows_spend_toast(upstream, body["error"]["message"].as_str().unwrap()), expected, "{id}");
        }
        for limit in ["monthly_spend", "monthly_tokens", "bot_monthly_spend"] {
            let upstream = serde_json::from_value(serde_json::json!({
                "code": "key_budget_reached", "limit": limit,
            }))
            .unwrap();
            assert_eq!(shows_spend_toast(upstream, "refused"), limit == "monthly_spend");
        }
    }

    /// F3-SNAP-13 (P-31): a session-save failure that is not disk-full is one toast. It is not a failed-request banner,
    /// and the turn's rewind stash stays.
    #[test]
    fn session_save_failed_is_a_toast_not_a_banner() {
        let mut app = make_app_with_agent("sess-1");
        let message = "Part of this session could not be saved (updates.jsonl): permission denied";
        let before = {
            let agent = app.agents.get_mut(&AgentId(0)).unwrap();
            agent.session.in_flight_prompt = Some(InFlightPrompt {
                text: "hi".into(),
                images: Vec::new(),
                scrollback_entry: EntryId::new(1),
                combined_scrollback_entries: Vec::new(),
                chip_elements: Vec::new(),
            });
            agent.scrollback.len()
        };
        let notif = SessionNotification {
            session_id: acp::SessionId::new("sess-1"),
            update: FuigoSessionUpdate::RetryState(RetryState::Failed {
                error_type: "session_save_failed".into(),
                message: message.into(),
                upstream: Default::default(),
                verdicts: None,
            }),
            meta: None,
        };
        let raw = serde_json::value::to_raw_value(&notif).unwrap();
        handle_session_notification(
            &acp::ExtNotification::new("fuigo/session_notification", std::sync::Arc::from(raw)),
            &mut app,
        );
        let agent = &app.agents[&AgentId(0)];
        assert_eq!(agent.toast.as_ref().map(|t| t.0.as_str()), Some(message));
        assert_eq!(agent.scrollback.len(), before, "no banner");
        assert!(agent.session.in_flight_prompt.is_some(), "the turn is not failed");
    }

    fn notify(app: &mut AppView, session: &str, update: FuigoSessionUpdate) -> bool {
        let notif = SessionNotification {
            session_id: acp::SessionId::new(session),
            update,
            meta: None,
        };
        let raw = serde_json::value::to_raw_value(&notif).unwrap();
        handle_session_notification(
            &acp::ExtNotification::new("fuigo/session_notification", std::sync::Arc::from(raw)),
            app,
        )
    }

    /// A startup notice (a config notice, a hook load notice) lands in the home session created behind the welcome
    /// screen, whose scrollback is off screen: each one also goes on the welcome banner, once, and the newest says how
    /// many there are. A session on screen shows its notices itself, so the banner is left alone.
    #[test]
    fn a_startup_notice_for_the_hidden_home_session_shows_on_the_welcome_screen() {
        let mut app = make_app_with_agent("sess-1");
        app.agents.insert(AgentId(5), make_agent(Some("home")));
        app.home_session_agent = Some(AgentId(5));
        app.active_view = ActiveView::Welcome;
        let first = "/w/p/.claude/settings.json is not valid JSON (key must be a string at line 1 column 2), so its permission rules did not load.";
        assert!(notify(&mut app, "home", FuigoSessionUpdate::ConfigNotice { message: first.into() }), "the welcome screen redraws");
        assert_eq!(app.startup_warnings.len(), 1);
        assert_eq!(app.startup_warnings[0].message, first);
        assert_eq!(app.startup_warnings[0].action.as_deref(), Some("Start typing to see it in the session."));
        // A working hook's own message is for the session only: it is not a problem to put on the banner.
        assert!(!notify(&mut app, "home", FuigoSessionUpdate::HookAnnotation { message: "12 memories loaded".into() }));
        assert_eq!(app.startup_warnings.len(), 1, "a healthy hook's message stays off the banner");
        let second = "1 hook load error (those hooks won't run): failed to parse hook file /h/hooks.json: bad. /hooks for details.";
        assert!(notify(&mut app, "home", FuigoSessionUpdate::HookAnnotation { message: second.into() }));
        assert_eq!(app.startup_warnings.len(), 2, "every notice on the banner");
        assert_eq!(app.startup_warnings[0].action, None, "one action line, on the newest");
        assert_eq!(app.startup_warnings[1].message, second);
        assert_eq!(app.startup_warnings[1].action.as_deref(), Some("Start typing to see all 2 notices in the session."));
        // The notices are still in the session itself, for when it opens.
        assert_eq!(app.agents[&AgentId(5)].scrollback.len(), 3);
        // A session on screen shows its notices itself.
        switch_active_to(&mut app, AgentId(0));
        assert!(notify(&mut app, "sess-1", FuigoSessionUpdate::ConfigNotice { message: "later".into() }));
        assert_eq!(app.startup_warnings.len(), 2);
    }
