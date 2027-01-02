use agent_client_protocol as acp;
use fuigo_tools::types::TaskSnapshot;

use crate::session::feedback::FeedbackRequest as FeedbackRequestData;

pub use crate::session::goal_tracker::GoalClassifierVerdict;

/// Retained for wire backwards compatibility; always empty in the simplified goal model (no deliverables).
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct GoalDeliverableInfo {
    pub id: u32,
    pub title: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowPhaseInfo {
    pub title: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WorkflowAgentInfo {
    pub agent_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: String,
    #[serde(default)]
    pub tokens_used: u64,
    #[serde(default)]
    pub duration_ms: u64,
}

/// `_meta` key on rename fan-out (`SessionSummaryGenerated` and ACP `SessionInfoUpdate`). Old clients ignore unknown meta.
pub const TITLE_IS_MANUAL_META_KEY: &str = "fuigo/titleIsManual";

/// `_meta` object carried on a manual-rename fan-out.
pub fn title_is_manual_meta() -> serde_json::Value {
    serde_json::json!({ TITLE_IS_MANUAL_META_KEY: true })
}

/// `_meta` object carried on `/rename --auto` fan-out.
/// Distinct from *absent* meta: an auto title must not clobber `display_name`.
pub fn title_is_unpinned_meta() -> serde_json::Value {
    serde_json::json!({ TITLE_IS_MANUAL_META_KEY: false })
}

/// Ferrox Labs-specific session notification (parallel to acp::SessionNotification).
/// This wraps an FuigoSessionUpdate with session context for persistence and replay.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionNotification {
    /// The ID of the session this update pertains to.
    pub session_id: acp::SessionId,
    /// The actual update content.
    pub update: SessionUpdate,
    /// Extension point for implementations
    #[serde(skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<serde_json::Value>,
}

pub const NATIVE_STORE_TIMEOUT_NOTICE: &str = "Fuigo couldn't read this computer's certificates in time and started without them. If you need a company certificate, restart Fuigo.";

pub(crate) static NATIVE_STORE_NOTICE_SENT: std::sync::Mutex<bool> = std::sync::Mutex::new(false);

pub(crate) fn send_native_store_notice(
    sent: &std::sync::Mutex<bool>,
    session_id: acp::SessionId,
    send: impl FnOnce(SessionNotification) -> bool,
) -> bool {
    let mut sent = sent.lock().unwrap_or_else(|error| error.into_inner());
    if !*sent {
        let mut meta = acp::Meta::new();
        fuigo_acp_lib::prompt_scope::PromptScope::session().stamp(&mut meta);
        *sent = send(SessionNotification {
            session_id,
            update: SessionUpdate::ConfigNotice {
                message: NATIVE_STORE_TIMEOUT_NOTICE.into(),
            },
            meta: Some(serde_json::Value::Object(meta)),
        });
    }
    *sent
}

pub(crate) fn native_store_notice_line(notice: SessionNotification) -> String {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "_fuigo/session_notification",
        "params": { "method": "fuigo/session_notification", "params": notice },
    })
    .to_string()
}

pub(crate) fn notify_native_store_timeout(
    gateway: &fuigo_acp_lib::AcpAgentGatewaySender,
    session_id: acp::SessionId,
    sent: &std::sync::Mutex<bool>,
) {
    send_native_store_notice(sent, session_id, |notice| {
        serde_json::value::to_raw_value(&notice).is_ok_and(|params| {
            gateway.forward_fire_and_forget(acp::ExtNotification::new(
                "fuigo/session_notification",
                params.into(),
            ))
        })
    });
}

/// Wire usage for ACP `_meta.usage` and `TurnCompleted.usage`.
///
/// # Wire contract (ACP vs headless)
///
/// | Surface | `input_tokens` / `inputTokens` | Cost |
/// |---------|--------------------------------|------|
/// | **ACP** (`PromptUsage`) | **Full** prompt sum (includes cache reads) | `costUsdTicks` (1e10 ticks = $1), scrubbed when partial/incomplete |
/// | **Headless** ([`project_result_usage`]) | **Uncached only** (`full − cache_read`) | Float `total_cost_usd` + exact `total_cost_usd_ticks`, only when complete |
/// | ACP `_meta` sibling fields | **Last model call only** (not whole-prompt) | — |
///
/// Trust cost only when present **and** not `usageIsIncomplete` **and** not
/// `costIsPartial`. Absence of cost means untrustworthy or unknown, not free.
///
/// A client that sets [`PARTIAL_COST_CAPABILITY`] gets another form for a bill with a cut model call (it began a
/// response and ended without a usage report): both flags, the known tokens and the known cost. Every other client
/// gets the form without cut calls. See [`Self::cut_calls`].
///
/// Mixed headless shape is frozen for external-tool compatibility: snake_case
/// on totals (`usage.input_tokens`, `total_cost_usd`) and camelCase under
/// `modelUsage` (`inputTokens`, `costUSD`). Per-model rows are a reduced
/// schema (no reasoning/duration on the wire).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PromptUsage {
    #[serde(flatten)]
    pub totals: PromptUsageModel,
    #[serde(
        default,
        rename = "modelUsage",
        skip_serializing_if = "indexmap::IndexMap::is_empty"
    )]
    pub model_usage: indexmap::IndexMap<String, PromptUsageModel>,
    /// Main-agent loop rounds (same unit as `--max-turns`).
    #[serde(default, rename = "numTurns")]
    pub num_turns: u64,
    /// Bill may under-count (open subagents, usage not applied, or drain timeout).
    #[serde(
        default,
        rename = "usageIsIncomplete",
        skip_serializing_if = "std::ops::Not::not"
    )]
    pub usage_is_incomplete: bool,
    /// Internal: the form for a client that reads partial costs, set when a model call was cut. Each client connection
    /// swaps it in or drops it ([`fit_partial_cost`]), so it never reaches a client, and it is never stored.
    #[serde(
        default,
        rename = "fuigo/cutCalls",
        skip_serializing_if = "Option::is_none"
    )]
    pub cut_calls: Option<Box<CutCallsUsage>>,
}

/// See [`PromptUsage::cut_calls`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CutCallsUsage {
    usage: PromptUsage,
    /// There is nothing to report without the cut calls: other clients get no usage object.
    only: bool,
}

/// The `clientCapabilities._meta` key with which a client says, on `initialize`, that it reads a partial cost.
pub const PARTIAL_COST_CAPABILITY: &str = "fuigo/partialCost";

/// Whether a client's `clientCapabilities._meta` says it reads a partial cost: only an explicit `true` does.
pub(crate) fn partial_cost_wanted(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
) -> bool {
    meta.and_then(|m| m.get(PARTIAL_COST_CAPABILITY)) == Some(&serde_json::Value::Bool(true))
}

/// Fit the usage in one outgoing JSON-RPC line to its client (see [`PromptUsage::cut_calls`]). `None`: send the line
/// as it is.
pub(crate) fn fit_partial_cost(line: &str, wanted: bool) -> Option<String> {
    // Inside a JSON string the key's quotes are escaped, so text cannot match
    if !line.contains("\"fuigo/cutCalls\":") {
        return None;
    }
    let mut json: serde_json::Value = serde_json::from_str(line).ok()?;
    for (parent, key) in [
        ("/result/_meta", "usage"),
        ("/result", "usage"),
        ("/error/data", "promptUsage"),
        ("/params/update", "usage"),
        ("/params/params/update", "usage"),
    ] {
        let Some(holder) = json.pointer_mut(parent).and_then(|v| v.as_object_mut()) else {
            continue;
        };
        let Some(mut cut) = holder
            .get_mut(key)
            .and_then(|usage| usage.as_object_mut())
            .and_then(|usage| usage.shift_remove("fuigo/cutCalls"))
        else {
            continue;
        };
        if wanted {
            holder.insert(key.to_owned(), cut["usage"].take());
        } else if cut["only"] == true {
            holder.shift_remove(key);
        }
    }
    Some(json.to_string())
}

impl PromptUsage {
    /// Project a ledger snapshot for the wire. Always scrubs untrustworthy costs.
    /// Returns `Some` whenever `incomplete` is set (even if `ledger` is `None`) so the flag is never dropped by omission.
    pub(crate) fn project_from_ledger(
        ledger: Option<&fuigo_chat_state::UsageLedger>,
        incomplete: bool,
    ) -> Option<Self> {
        let usage = match ledger.filter(|ledger| !ledger.is_only_cut()) {
            Some(ledger) => {
                let mut usage = Self::without_cut_calls(ledger);
                if incomplete {
                    usage.usage_is_incomplete = true;
                }
                usage.scrub_untrustworthy_costs();
                Some(usage)
            }
            None if incomplete => Some(Self {
                usage_is_incomplete: true,
                ..Default::default()
            }),
            None => None,
        };
        Self::add_cut_calls(usage, ledger, incomplete)
    }

    /// The bill as if cut calls had left no trace.
    fn without_cut_calls(ledger: &fuigo_chat_state::UsageLedger) -> Self {
        let mut usage = Self {
            totals: PromptUsageModel::from(&ledger.totals),
            model_usage: ledger
                .by_model
                .iter()
                .filter(|(_, v)| !v.is_only_cut())
                .map(|(k, v)| (k.clone(), PromptUsageModel::from(v)))
                .collect(),
            num_turns: ledger.main_loop_model_calls,
            usage_is_incomplete: ledger.incomplete,
            cut_calls: None,
        };
        usage.scrub_untrustworthy_costs();
        usage
    }

    /// Attach the form that counts cut calls, if there are any. `incomplete`: the bill may under-count for another reason
    /// too, and then no cost is trusted.
    fn add_cut_calls(
        usage: Option<Self>,
        ledger: Option<&fuigo_chat_state::UsageLedger>,
        incomplete: bool,
    ) -> Option<Self> {
        let Some(ledger) = ledger.filter(|ledger| ledger.totals.cut.is_some()) else {
            return usage;
        };
        let known = |totals: &fuigo_chat_state::UsageTotals| {
            let mut row = PromptUsageModel::from(&totals.with_cut());
            row.cost_is_partial |= totals.cut.is_some();
            if incomplete || ledger.incomplete {
                row.cost_usd_ticks = None;
            }
            row
        };
        let counting = Self {
            totals: known(&ledger.totals),
            model_usage: ledger
                .by_model
                .iter()
                .map(|(k, v)| (k.clone(), known(v)))
                .collect(),
            num_turns: ledger.main_loop_model_calls,
            usage_is_incomplete: true,
            cut_calls: None,
        };
        let only = usage.is_none();
        Some(Self {
            cut_calls: Some(Box::new(CutCallsUsage {
                usage: counting,
                only,
            })),
            ..usage.unwrap_or_default()
        })
    }

    /// The form stored with the session: without cut calls.
    pub(crate) fn into_stored(mut self) -> Option<Self> {
        match self.cut_calls.take() {
            Some(cut) if cut.only => None,
            _ => Some(self),
        }
    }

    /// On the error path any open ledger is always incomplete (it may under-count without a freeze drain).
    /// `may_undercount` only matters when the ledger is empty.
    pub(crate) fn for_error_path(
        ledger: Option<&fuigo_chat_state::UsageLedger>,
        may_undercount: bool,
    ) -> Option<Self> {
        let usage = match (
            ledger.filter(|ledger| !ledger.is_only_cut()),
            may_undercount,
        ) {
            (Some(l), _) => Self::project_from_ledger(Some(l), true),
            (None, true) => Self::project_from_ledger(None, true),
            (None, false) => None,
        };
        Self::add_cut_calls(usage, ledger, may_undercount)
    }

    /// Drop cost ticks when partial or incomplete so all wire surfaces fail closed.
    /// Incomplete bills clear ticks even when `cost_is_partial` is false.
    pub(crate) fn scrub_untrustworthy_costs(&mut self) {
        if !(self.usage_is_incomplete || self.totals.cost_is_partial) {
            return;
        }
        self.totals.cost_usd_ticks = None;
        for m in self.model_usage.values_mut() {
            m.cost_usd_ticks = None;
            if self.totals.cost_is_partial {
                m.cost_is_partial = true;
            }
        }
    }

    fn is_token_empty(&self) -> bool {
        // Exhaustive destructure: a new token field must decide whether it counts as "billed something" here
        let PromptUsageModel {
            input_tokens,
            output_tokens,
            total_tokens: _, // derived from input + output
            cached_read_tokens,
            cache_creation_tokens, // subset of input_tokens on the wire
            reasoning_tokens: _,   // subset of output_tokens
            model_calls,
            api_duration_ms: _, // timing, not tokens
            cost_usd_ticks: _,  // cost without usage cannot occur
            cost_is_partial: _,
            cost_missing_calls: _,
        } = self.totals;
        model_calls == 0
            && input_tokens == 0
            && output_tokens == 0
            && cached_read_tokens == 0
            && cache_creation_tokens == 0
            && self.model_usage.is_empty()
    }
}

#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PromptUsageModel {
    /// Full prompt input tokens including cache reads (ACP identity).
    /// Headless projects uncached only; see [`project_result_usage`].
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
    #[serde(default)]
    pub cached_read_tokens: u64,
    /// Cache-creation prompt tokens, folded into `input_tokens` on the ACP wire
    /// but projected as a disjoint bucket in the headless shape.
    #[serde(default)]
    pub cache_creation_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
    #[serde(default)]
    pub model_calls: u64,
    #[serde(default)]
    pub api_duration_ms: u64,
    /// Server cost in USD ticks (`USD_TICKS_PER_USD` is 1e10 ticks per $1). Absent when scrubbed, missing, or zero on the wire.
    /// Headless projects the totals as float `total_cost_usd` (plus exact `total_cost_usd_ticks`) and per-model rows as float `costUSD`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd_ticks: Option<i64>,
    /// Some folded calls lacked cost, so any cost shown is a partial sum.
    /// After a scrub of a partial bill, complete per-model rows are also stamped `true`.
    /// The flag means "do not trust this row's cost", not "this row's own cost was partial".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cost_is_partial: bool,
    /// How many calls reported usage but no cost.
    /// Internal accounting for `cost_is_partial` only; never on the public ACP wire.
    #[serde(default, skip_serializing)]
    pub cost_missing_calls: u64,
}

/// One model call's token usage: the four Messages API `message.usage` fields plus `reasoning_tokens`.
/// `input_tokens` is the uncached prompt portion.
/// Distinct from [`PromptUsageModel`], which sums the whole prompt.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ResponseUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl From<&fuigo_chat_state::UsageTotals> for PromptUsageModel {
    fn from(t: &fuigo_chat_state::UsageTotals) -> Self {
        // Exhaustive destructure: a new ledger field cannot silently miss the wire
        // When one is added here, also extend `project_result_usage`
        let fuigo_chat_state::UsageTotals {
            input_tokens,
            output_tokens,
            cached_read_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            model_calls,
            api_duration_ms,
            cost_usd_ticks,
            cost_missing_calls,
            cut: _, // reported apart, see `PromptUsage::cut_calls`
        } = *t;
        Self {
            input_tokens,
            output_tokens,
            total_tokens: t.total_tokens(),
            cached_read_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            model_calls,
            api_duration_ms,
            cost_usd_ticks,
            cost_is_partial: t.cost_is_partial(),
            cost_missing_calls,
        }
    }
}

impl From<&fuigo_chat_state::UsageLedger> for PromptUsage {
    fn from(ledger: &fuigo_chat_state::UsageLedger) -> Self {
        let usage = Self::without_cut_calls(ledger);
        Self::add_cut_calls(Some(usage), Some(ledger), false).unwrap_or_default()
    }
}

/// Server cost scale: 1 USD is 10^10 ticks. ACP exposes ticks; headless converts to float USD.
pub const USD_TICKS_PER_USD: f64 = 1e10;

/// Convert server cost ticks to float USD (headless only).
pub fn ticks_to_usd(ticks: i64) -> f64 {
    ticks as f64 / USD_TICKS_PER_USD
}

/// Converts full ACP input to headless uncached input (`full − cache_read`).
pub(crate) fn uncached_input_tokens(full_input: u64, cached_read: u64) -> u64 {
    full_input.saturating_sub(cached_read)
}

/// Project usage onto a headless result object.
///
/// - `usage.input_tokens` is uncached (`full − cache_read − cache_creation`), so the three prompt buckets are disjoint.
///   The identity is `input_tokens + cache_read + cache_creation + output = total_tokens`.
/// - Omits all cost floats when partial or incomplete (absent cost does not mean free).
/// - Incomplete with no tokens emits only `usage_is_incomplete` (no zero usage object).
/// - `modelUsage` rows are a reduced external-compat schema (camelCase; no reasoning/duration).
pub(crate) fn project_result_usage(result: &mut serde_json::Value, usage: &PromptUsage) {
    if usage.usage_is_incomplete && usage.is_token_empty() {
        result["usage_is_incomplete"] = true.into();
        return;
    }

    // Exhaustive destructure: a new wire field is a compile error until it is
    // either projected or named as deliberately dropped from the headless shape.
    let PromptUsageModel {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_read_tokens,
        cache_creation_tokens,
        reasoning_tokens,
        model_calls: _,     // totals-level; headless carries num_turns instead
        api_duration_ms: _, // dropped: not part of the frozen headless shape
        cost_usd_ticks,
        cost_is_partial,
        cost_missing_calls: _, // internal partiality count; the flag suffices
    } = usage.totals;
    result["usage"] = serde_json::json!({
        "input_tokens": uncached_input_tokens(input_tokens, cached_read_tokens)
            .saturating_sub(cache_creation_tokens),
        "cache_read_input_tokens": cached_read_tokens,
        "cache_creation_input_tokens": cache_creation_tokens,
        "output_tokens": output_tokens,
        "reasoning_tokens": reasoning_tokens,
        "total_tokens": total_tokens,
    });
    result["num_turns"] = usage.num_turns.into();
    if usage.usage_is_incomplete {
        result["usage_is_incomplete"] = true.into();
    }
    let hide_costs = cost_is_partial || usage.usage_is_incomplete;
    if hide_costs {
        if cost_is_partial {
            result["cost_is_partial"] = true.into();
        }
    } else if let Some(ticks) = cost_usd_ticks {
        result["total_cost_usd"] = serde_json::json!(ticks_to_usd(ticks));
        // Exact integer ticks beside the float, under the same trust gate: reconciliation sums ticks exactly, which floats cannot guarantee
        result["total_cost_usd_ticks"] = serde_json::json!(ticks);
    }
    if !usage.model_usage.is_empty() {
        let mut model_usage = serde_json::Map::new();
        for (name, m) in &usage.model_usage {
            let PromptUsageModel {
                input_tokens,
                output_tokens,
                total_tokens: _, // derivable per row
                cached_read_tokens,
                cache_creation_tokens,
                reasoning_tokens: _, // dropped: reduced per-model schema
                model_calls,
                api_duration_ms: _, // dropped: reduced per-model schema
                cost_usd_ticks,
                cost_is_partial,
                cost_missing_calls: _,
            } = *m;
            let mut entry = serde_json::json!({
                "inputTokens": uncached_input_tokens(input_tokens, cached_read_tokens)
                    .saturating_sub(cache_creation_tokens),
                "outputTokens": output_tokens,
                "cacheReadInputTokens": cached_read_tokens,
                "cacheCreationInputTokens": cache_creation_tokens,
                "modelCalls": model_calls,
            });
            if !hide_costs
                && let Some(ticks) = cost_usd_ticks
                && !cost_is_partial
            {
                entry["costUSD"] = serde_json::json!(ticks_to_usd(ticks));
            }
            model_usage.insert(name.clone(), entry);
        }
        result["modelUsage"] = model_usage.into();
    }
}

/// Fail-closed attach for headless results: parse failure becomes `usage_is_incomplete` (never omit silently; absence must not look free).
pub fn attach_result_usage_fail_closed(result: &mut serde_json::Value, usage: &serde_json::Value) {
    match serde_json::from_value::<PromptUsage>(usage.clone()) {
        // The in-process agent's reply is not fitted to its client: headless output leaves cut calls out here
        Ok(parsed) => {
            if let Some(usage) = parsed.into_stored() {
                project_result_usage(result, &usage);
            }
        }
        Err(e) => {
            tracing::warn!(
                error = %e,
                "headless: _meta.usage failed to parse; marking usage_is_incomplete"
            );
            result["usage_is_incomplete"] = true.into();
        }
    }
}

/// Status of a single hook run (wire format).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum HookRunStatusDto {
    Success {
        elapsed_ms: u64,
    },
    Skipped,
    Failed {
        error: String,
        elapsed_ms: u64,
        /// Stop-gate block (the hook's decision, not a failure).
        /// Rides `failed` so old pagers keep rendering it. TODO: promote to a dedicated status.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        blocked: bool,
    },
}

/// A single hook run entry (wire format).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct HookRunEntryDto {
    pub name: String,
    pub status: HookRunStatusDto,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// Why auto-compaction stopped before completing.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    strum::Display,
    strum::EnumString,
    strum::AsRefStr,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum AutoCompactCancelReason {
    UserCancelled,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case", tag = "sessionUpdate")]
pub enum SessionUpdate {
    /// A diff review request containing one or more file diffs for user review.
    DiffReview {
        /// The diff content to be reviewed.
        content: Vec<DiffContent>,
    },
    /// Notification that a retry is in progress due to a transient error.
    RetryState(RetryState),
    /// Auto-compact is starting due to context window threshold
    AutoCompactStarted {
        /// Current token usage
        tokens_used: u64,
        /// Total context window size
        context_window: u64,
        /// Percentage used (e.g., 82)
        percentage: u8,
        /// Reason for compaction
        reason: String,
    },
    /// Auto-compact completed successfully
    AutoCompactCompleted {
        /// Tokens used before compaction. `None` on payloads from older shells.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        /// Tokens used after compaction
        tokens_after: u64,
        /// How long the compaction took (milliseconds)
        #[serde(skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<i64>,
        /// Summary preview (first ~100 chars of summary)
        summary_preview: Option<String>,
    },
    /// Auto-compact failed
    AutoCompactFailed {
        /// Error message
        error: String,
    },
    /// Memory flush is starting before compaction
    MemoryFlushStarted,
    /// Memory flush completed
    MemoryFlushCompleted {
        /// Outcome description
        result: String,
        /// Path to the written memory file (if any)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// Memory dream consolidation completed
    MemoryDreamCompleted {
        /// Outcome description
        result: String,
        /// Path to the written memory file (if any)
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    /// Session-end memory save completed
    MemorySessionSaved {
        /// Path to the written session log
        path: String,
    },
    /// Auto-compact was cancelled (user pressed Ctrl+C)
    AutoCompactCancelled {
        /// Reason for cancellation
        reason: AutoCompactCancelReason,
    },
    /// Auto-continue completed after compaction
    /// This signals the TUI to flush pending agent messages and end the turn
    AutoContinueCompleted {
        /// Total tokens used after auto-continue
        total_tokens: u64,
    },
    /// Request for user feedback based on session heuristics
    FeedbackRequest(FeedbackRequestNotification),
    /// Relay sync status update (connected, disconnected, etc.)
    RelaySyncStatus(RelaySyncStatus),
    /// Auto-recovery is starting after a prompt failure (e.g. remote/workspace recovery)
    AutoRecoveryStarted {
        /// Current recovery attempt number (1-indexed)
        attempt: u32,
        /// Maximum number of recovery attempts allowed
        max_retries: u32,
        /// The error that triggered recovery
        error: String,
        /// Delay in milliseconds before the retry
        delay_ms: u64,
    },
    /// Auto-recovery exhausted all retries and the turn is failing
    AutoRecoveryExhausted {
        /// Total attempts made
        attempts: u32,
        /// The final error message
        error: String,
    },
    /// A hook annotation message for the TUI scrollback.
    /// Rendered inline with the preceding tool call block.
    HookAnnotation {
        /// The hook message to display (e.g., "🪝 Running post_tool_use hooks for `Edit`...")
        message: String,
    },
    /// Structured hook execution data attached to tool call blocks.
    HookExecution {
        /// The hook event name ("pre_tool_use" or "post_tool_use").
        event_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        /// The ACP tool call a `pre_tool_use` / `post_tool_use` / `post_tool_use_failure` batch belongs to, so a client can put
        /// the runs on that call's row (several calls of one batch are in flight at once). `None` for every other event, and from
        /// older shells.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        /// Keeps a delayed turn-end batch off the wrong turn's marker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt_id: Option<String>,
        runs: Vec<HookRunEntryDto>,
    },
    /// Hooks registry changed (after reload or trust/untrust).
    /// Sent so the pager modal can auto-refresh if open.
    HooksChanged {
        hooks: Vec<fuigo_hooks_plugins_types::HookInfo>,
        project_trusted: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        load_errors: Vec<String>,
    },
    /// Plugins registry changed (after reload).
    /// Sent so the pager modal can auto-refresh if open.
    PluginsChanged {
        plugins: Vec<fuigo_hooks_plugins_types::PluginInfo>,
    },
    /// Marketplace plugin updates were auto-installed on session start.
    /// Sent so desktop/pager can show a notification to the user.
    PluginUpdatesInstalled {
        /// List of (plugin_name, old_version, new_version).
        updates: Vec<(String, String, String)>,
    },
    /// Status snapshot for client status lines. Send-only: never persisted, since the next emit supersedes it.
    SessionStatus(Box<fuigo_status_line::StatusLineContext>),
    /// Session summary was generated for a new session.
    /// Sent after the first user prompt when the LLM generates a title.
    SessionSummaryGenerated {
        /// The generated session summary/title
        session_summary: String,
    },
    /// A short "where was I" recap of the session so far.
    ///
    /// The `fuigo/recap` ext method emits it: `/recap` sets `auto = false`, and returning to the terminal after being away sets `auto = true`.
    /// The pager renders it as an informational scrollback line; it is never added to the model conversation.
    SessionRecap {
        /// The one-line recap text (roughly 25 to 40 words; capped at a generous safety limit, so a normal recap is shown in full).
        summary: String,
        /// `true` when generated automatically because the user returned after being away, `false` for an explicit `/recap`.
        #[serde(default)]
        auto: bool,
    },
    /// A manual `/recap` produced no recap: no assistant turns yet, a failed prepare/model call, or an empty summary.
    /// The pager shows a loading spinner for `/recap` and clears it on receipt; without this signal that spinner would animate forever.
    /// Never emitted for an automatic recap (those show no spinner).
    SessionRecapUnavailable,
    /// Ultra-short summary of the just-finished successful turn, generated at turn end for the dashboard row's secondary line.
    /// Rows show it until the next successful turn's summary replaces it.
    ///
    /// Transient (never persisted to `updates.jsonl`): the durable copy lives in `summary.json` and reaches non-attached clients via the roster.
    /// Generation is serialized shell-side (one in-flight call, aborted by newer turns) and gateway delivery is ordered.
    /// So the latest delivery is the latest summary, and clients may apply deliveries directly.
    LastTurnSummary {
        /// One-line fragment (roughly 5 to 12 words, capped at a safety limit).
        summary: String,
        /// Prompt id of the turn this summary describes (provenance; also persisted as `Summary::last_turn_summary_prompt_id`).
        #[serde(default)]
        prompt_id: Option<String>,
    },
    /// A compaction checkpoint marker written to `updates.jsonl`.
    ///
    /// This is **persist-only**: it is never sent to the gateway/UI. It records that a compaction occurred.
    /// The replay pipeline uses it to reconstruct the model's conversation view when rewinding across the compaction boundary.
    ///
    /// The actual compacted conversation is stored under `compaction_checkpoints/{checkpoint_id}.json` to keep `updates.jsonl` lean.
    CompactionCheckpoint(Box<CompactionCheckpointInfo>),
    /// A rewind marker written to `updates.jsonl` when a rewind occurs.
    ///
    /// This is **persist-only**: it is never sent to the gateway/UI.
    /// Because `updates.jsonl` is append-only, rewinding creates a timeline branch.
    /// The marker tells the replay algorithm to discard accumulated state beyond `target_prompt_index` and continue from that point.
    RewindMarker {
        /// The prompt index being rewound to (0-based).
        target_prompt_index: usize,
        /// When the rewind occurred.
        created_at: String,
    },
    /// Task completed notification
    TaskCompleted {
        task_snapshot: TaskSnapshot,
        /// Advisory: an auto-wake prompt follows this completion.
        /// The first-party TUI no longer consumes it; its persistent "watching" status row already shows remaining background work.
        /// It stays for wire compatibility and other clients. Missing reads as `false`.
        #[serde(default)]
        will_wake: bool,
    },
    /// A subagent session has been spawned.
    ///
    /// Sent on the PARENT session's notification channel so the client knows this `child_session_id` is a subagent and can route its events.
    /// Emitted BEFORE dispatching `SessionCommand::Prompt` to the child.
    /// This prevents a race where child events arrive before the client has the session ID mapping.
    SubagentSpawned {
        /// In-process only, for the parent's SubagentStart hook.
        #[serde(skip)]
        background: bool,
        #[serde(skip)]
        worktree_path: Option<String>,
        /// Unique subagent identifier (same as child session ID).
        subagent_id: String,
        /// The parent session that spawned this subagent.
        /// For a nested spawn this is the root session, which owns the child; `spawned_by` names the subagent that asked for it.
        parent_session_id: String,
        /// The subagent session that issued a nested spawn. Absent for a spawn by the parent session itself, and from older leaders.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        spawned_by: Option<String>,
        /// The parent prompt/turn that spawned this subagent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_prompt_id: Option<String>,
        /// The child session's ACP session ID.
        child_session_id: String,
        /// Agent type used for the subagent ("general-purpose", "explore", "plan", or custom).
        subagent_type: String,
        /// Short human-readable description of the task.
        description: String,
        /// Effective context source after bootstrap: "new" or "resumed".
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effective_context_source: Option<String>,
        /// Whether the forked context was normalized into <background_context>.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        context_normalized: bool,
        /// Capability mode applied to this subagent (e.g. "read-only").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        capability_mode: Option<String>,
        /// Named persona applied to this subagent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        persona: Option<String>,
        /// Role that supplied defaults for this subagent (e.g. "researcher").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
        /// Effective model ID used by the subagent (may differ from the parent).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// ID of the source subagent this session was resumed from.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resumed_from: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workflow_run_id: Option<String>,
        /// The model tool call that started this subagent; for a nested one, a call the spawning subagent made.
        /// Absent when no model call did (workflow, goal and scheduler spawns) and from older shells.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
    },
    /// Periodic progress update for a running subagent.
    ///
    /// Sent on the PARENT session's notification channel, rate-limited (every ~2s while the subagent is active).
    /// Stops automatically when the subagent completes or is cancelled.
    /// The TUI merges these into the same state path used by ACP poll responses.
    SubagentProgress {
        /// Unique subagent identifier.
        subagent_id: String,
        /// The parent session that owns this subagent.
        parent_session_id: String,
        /// The child session's ACP session ID.
        child_session_id: String,
        /// Elapsed wall-clock time in milliseconds.
        duration_ms: u64,
        /// Number of completed turns so far.
        turn_count: u32,
        /// Total tool calls executed so far.
        tool_call_count: u32,
        /// Current tokens used in the context window.
        tokens_used: u64,
        /// Total context window capacity (tokens).
        context_window_tokens: u64,
        /// Context window usage as a percentage (0-100).
        context_usage_pct: u8,
        /// Distinct tool names called so far.
        tools_used: Vec<String>,
        /// Number of errors encountered so far.
        error_count: u32,
    },
    /// A subagent session has finished (success, failure, or cancellation).
    ///
    /// Sent on the PARENT session's notification channel.
    SubagentFinished {
        /// Unique subagent identifier.
        subagent_id: String,
        /// The child session's ACP session ID.
        child_session_id: String,
        /// Outcome: "completed", "failed", or "cancelled".
        status: String,
        /// Error message if the subagent failed.
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Number of tool calls made by the subagent.
        tool_calls: u32,
        /// Number of conversation turns taken by the subagent.
        turns: u32,
        /// Total wall-clock duration in milliseconds.
        duration_ms: u64,
        /// Total tokens consumed by the subagent's context window.
        #[serde(default)]
        tokens_used: u64,
        /// Final output text from the subagent (if completed).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// Advisory: an auto-wake prompt follows this completion.
        /// The first-party TUI no longer consumes it; its persistent "watching" status row already shows remaining background work.
        /// It stays for wire compatibility and other clients. Missing reads as `false`.
        #[serde(default)]
        will_wake: bool,
    },
    /// A bash command transitioned to background execution.
    /// Sent both for direct `is_background=true` tasks and when a foreground task moves to the background.
    TaskBackgrounded {
        /// The tool_call_id of the bash tool invocation.
        tool_call_id: String,
        /// The background task registry ID.
        task_id: String,
        /// The shell command being executed.
        command: String,
        /// Absolute path of the working directory.
        cwd: String,
        /// Absolute path to the output log file on disk.
        output_file: String,
        /// For monitor tasks: the monitor's human-readable description. `None` for ordinary backgrounded bash commands.
        /// Lets the pager render monitors with a "Monitor" tag instead of bash-highlighting the command string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        monitor_description: Option<String>,
        /// Model-supplied tool `description` for ordinary bash bg tasks (e.g. "Wait for the server to start").
        /// The pager prefers it over the raw `command` in its "Task started" line and tasks pane. `None` when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// Last-wins full list for this session's backgrounded tasks.
    ///
    /// Latest snapshot replaces the previous. `tasks: []` clears Running UI.
    /// Membership is `is_backgrounded` and `owner_session_id` for this session
    /// (`None` owner counts as this session). No stdout; use incrementals or
    /// `get_task_output` for logs.
    ///
    /// `truncated` means the list was fitted to the 32 KiB session_notification
    /// frame. This is still last-wins, not a page: consumers must not treat a
    /// truncated snapshot as the complete set.
    BackgroundTasks {
        tasks: Vec<crate::extensions::background_task::BackgroundTaskRow>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        truncated: bool,
    },
    ScheduledTaskCreated {
        task_id: String,
        prompt: String,
        human_schedule: String,
        next_fire_at: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        paused: bool,
    },
    ScheduledTaskFired {
        task_id: String,
        prompt: String,
        human_schedule: String,
        next_fire_at: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagent_id: Option<String>,
    },
    /// A scheduled task was deleted/cancelled.
    ScheduledTaskDeleted {
        task_id: String,
        /// `Unknown` on rows persisted before the reason field existed.
        #[serde(default)]
        reason: fuigo_tools::notification::ScheduledTaskRemovedReason,
    },
    /// A monitor event (stdout line from a monitor background process).
    MonitorEvent {
        task_id: String,
        description: String,
        /// Raw event text (NOT XML-wrapped; for pager stdout display).
        event_text: String,
    },
    /// The session's model was auto-switched because the persisted model is no longer available for this user.
    ModelAutoSwitched {
        /// The model ID that was persisted in the session but is no longer available.
        previous_model_id: String,
        /// The model ID that was selected as a replacement.
        new_model_id: String,
        /// Human-readable reason for the switch.
        reason: String,
    },
    /// The session's model was switched via `session/setModel`.
    ///
    /// Broadcast to every client subscribed to the session in leader mode.
    /// Follower clients (TUI / IDE / web) mirror the change in their local state: status bar, `/model` dropdown, prompt header, etc.
    /// The originating client also receives this (the leader broadcasts to all subscribers of the session) but skips applying it.
    /// Its in-flight `SetSessionModel` response is the authority for its local state and drives the single "Switched to X" scrollback entry.
    /// Followers gate on their own `model_switch_pending` flag to distinguish "I'm waiting on my own switch" from "someone else's switch arrived."
    ModelChanged {
        /// The newly-selected model id (catalog key).
        model_id: String,
        /// Effective reasoning effort, post-resolution.
        /// `None` when the model does not support reasoning effort or no effort override was applied.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
        /// The session's context window selection (tokens); `None` means the model default.
        /// Additive: clients that do not know the field ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context_window_selection: Option<u64>,
        /// The route the engine uses for the model ("Grok subscription", "Flux Router"), so a client whose
        /// catalog lacks the model still names it and its route. Additive: older clients ignore it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        route: Option<String>,
    },
    /// Streaming chunk of a tool call's arguments.
    ///
    /// Behaves like `acp::SessionUpdate::AgentMessageChunk` / `AgentThoughtChunk`.
    /// It flows through the replay buffer and merges with adjacent chunks for the same `tool_call_id`.
    /// It is debounced at the session's buffering interval.
    /// Only persisted as a full `acp::SessionUpdate::ToolCall`.
    ToolCallDeltaChunk {
        /// Stable model-provided id (e.g. `"call_abc"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_call_id: Option<String>,
        /// Positional index assigned within the assistant tool calls.
        tool_index: u32,
        /// Tool name (e.g. `"search_replace"`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Raw JSON-fragment string. NOT valid JSON in isolation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments_delta: Option<String>,
    },
    /// One or more prompt images were resized to fit within API limits.
    ImageCompressed {
        images: Vec<ImageCompressedEntry>,
        /// Human-readable summary for display.
        message: String,
    },
    /// Prompt images dropped before send (integrity failure or the upscale cap).
    /// The model is told via a system-reminder; this notification shows the drops to the UI.
    ImageDropped { notes: Vec<String> },
    /// The session's saved history was repaired while the session was loaded (P96).
    /// `message` is the whole note for display; it starts with "Session history repaired:".
    /// A client that does not know this variant decodes it as [`SessionUpdate::Unknown`] and shows nothing.
    HistoryRepaired { message: String },
    /// A config source was refused something (P133): a reference to the saved API key that a project config, plugin or
    /// client-supplied MCP server may not make. Sent once per session, per note. `message` is the whole note.
    /// A client that does not know this variant decodes it as [`SessionUpdate::Unknown`] and shows nothing.
    ConfigNotice { message: String },
    /// Memory file listing for the pager's /memory modal.
    MemoryFiles { files: Vec<MemoryFileInfo> },
    WorkflowUpdated {
        #[serde(
            default,
            rename = "resumeAtMs",
            skip_serializing_if = "Option::is_none"
        )]
        resume_at_ms: Option<i64>,
        run_id: String,
        #[serde(default)]
        revision: u64,
        name: String,
        objective: String,
        status: String,
        #[serde(default)]
        foreground: bool,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        phases: Vec<WorkflowPhaseInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_phase: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        agent_budget: Option<u64>,
        #[serde(default)]
        agents_used: u64,
        #[serde(default)]
        agents_reserved: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agents_remaining: Option<u64>,
        #[serde(default)]
        agent_usage_incomplete: bool,
        elapsed_ms: u64,
        #[serde(default)]
        active_agents: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_agent_label: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        agents: Vec<WorkflowAgentInfo>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_event: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_event_detail: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_event_timestamp: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause_message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result_summary: Option<String>,
    },
    /// Goal mode orchestration progress update.
    ///
    /// Sent on the parent session's notification channel at phase transitions and rate-limited from the progress handler (max 1/s).
    /// Fire-and-forget to the pager; it requires no action.
    GoalUpdated {
        goal_id: String,
        objective: String,
        /// `"active"`, `"user_paused"`, `"back_off_paused"`,
        /// `"no_progress_paused"`, `"infra_paused"`, `"blocked"`,
        /// `"budget_limited"`, `"complete"`, `"cleared"`.
        /// Legacy `"doom_loop_paused"` is accepted by pagers as user-paused.
        status: String,
        /// `"idle"`, `"planning"`, `"executing"`
        phase: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        token_budget: Option<i64>,
        #[serde(default)]
        tokens_used: i64,
        elapsed_ms: u64,
        total_deliverables: u32,
        completed_deliverables: u32,
        /// Wire compat: always `None` in the simplified goal model.
        /// Retained for cross-version compatibility with older pagers.
        #[serde(
            rename = "current_deliverable_idx",
            skip_serializing_if = "Option::is_none"
        )]
        current_deliverable_id: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_deliverable_title: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        current_subagent_role: Option<String>,
        total_worker_rounds: u32,
        total_verify_rounds: u32,
        #[serde(default)]
        token_baseline: i64,
        #[serde(default)]
        finished_subagent_tokens: i64,
        #[serde(skip_serializing_if = "Option::is_none")]
        live_subagent_tokens: Option<u64>,
        /// Per-model marginal-token breakdown `(model_id, tokens)`, sorted by tokens descending.
        /// The producer (`build_goal_updated`) only populates this when two or more distinct models appear.
        /// A single-model goal collapses to the single tokens line, so the field is empty (and omitted on the wire).
        /// The pager re-checks the two-model minimum as defence in depth.
        ///
        /// This is a live field for the active-subagent window (it mirrors `live_subagent_tokens` and is cleared on `SubagentFinished`).
        /// The pager renders it only under the "Active subagent" block.
        /// The producer must keep its populate gate on that same window so the wire and render gates stay aligned.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        live_tokens_by_model: Vec<(String, u64)>,
        #[serde(skip_serializing_if = "Option::is_none")]
        live_context_pct: Option<u8>,
        #[serde(skip_serializing_if = "Option::is_none")]
        live_turn_count: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        live_tool_call_count: Option<u32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_event: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_event_detail: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        last_event_timestamp: Option<String>,
        /// Wire compat: always empty in the simplified goal model.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        deliverables: Vec<GoalDeliverableInfo>,
        /// Human-readable explanation set when the goal entered a paused state with a meaningful reason (today only `"blocked"`).
        /// Rendered by the pager under the status row in the goal modal.
        /// Invariant: `Some` iff `status` is a paused-variant string AND the underlying pause was created via the message-carrying path.
        /// The shell clears this on every transition out of a paused state (resume / complete / budget_limit).
        /// The pager also gates rendering on `is_paused()` as a defence in depth.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pause_message: Option<String>,
        /// Number of times the goal-achievement classifier has run for this goal.
        /// `None` when no classifier run has occurred yet.
        /// Like `total_worker_rounds`, the field is suppressed while the counter is zero so old pagers don't see a stray zero.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        classifier_runs_attempted: Option<u32>,
        /// Hard cap on classifier runs for this goal. `None` when not configured.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        classifier_max_runs: Option<u32>,
        /// Last aggregate verdict returned by the verification stage, if any.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_classifier_verdict: Option<GoalClassifierVerdict>,
        /// Filesystem path to the most recent verification-stage details artifact.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_classifier_details_path: Option<String>,
        /// `Some(true)` while a classifier run is in flight. Set only by the dedicated "verifying" notification path.
        /// `build_goal_updated` always emits `None` because this flag is not persisted state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verifying_completion: Option<bool>,
        /// `Some(true)` while the goal planner subagent is running. Set only by the dedicated "planning" notification path.
        /// `build_goal_updated` always emits `None` because this flag is not persisted state.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        planning: Option<bool>,
    },
    /// A blocking reverse-request (permission / `ask_user_question` / plan-approval) is now **pending** on the agent, keyed by `tool_call_id`.
    /// Fire-and-forget, **never persisted**: it is a request, not a notification.
    /// Subscribers show ⏳ NeedsInput for this session.
    PendingInteraction {
        tool_call_id: String,
        kind: crate::session::pending_interaction::PendingKind,
    },
    /// A previously-pending reverse-request **resolved** (answered, cancelled, or errored).
    /// Fire-and-forget, **never persisted**. Subscribers clear the pending ⏳ for this `tool_call_id`.
    InteractionResolved { tool_call_id: String },
    /// A restored plan review ended with no turn after it (abandoned, or it never reopened).
    /// Fire-and-forget, **never persisted**. A client holding queued prompts behind the review may send them now.
    PlanReviewEnded,
    /// Prompt scope (1.0.48): prompt `prompt_id` started. Sent before the first update of that prompt, fire-and-forget,
    /// never persisted. `origin_prompt_id` is the client prompt at the root of the turn (the prompt itself for a client
    /// prompt, the prompt whose work woke an internal turn, `null` when no client prompt caused it).
    TurnStarted {
        prompt_id: String,
        origin_prompt_id: Option<String>,
    },
    /// The durable, replayable signal that a turn reached its terminal outcome.
    /// Rides the persisted `_fuigo/session/update` rail, unlike the fire-and-forget `fuigo/session/prompt_complete` notification.
    /// A viewer that re-attaches mid-turn can therefore finalize the turn from replay instead of staying stuck on "Waiting…".
    TurnCompleted {
        /// Correlation key the re-attaching viewer finalizes the turn on: the prompt/turn whose terminal outcome this carries.
        prompt_id: String,
        /// Why the turn ended (the model's stop reason, or e.g. "cancelled").
        stop_reason: String,
        /// Final agent result text, when the turn produced one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent_result: Option<String>,
        /// Typed kind of a failed stop (`SamplingErrorKind::as_str()`, e.g. `"max_tokens_truncation"`) for error-specific client copy.
        /// `None` for successes, unkinded errors, and files from older shells.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_kind: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<PromptUsage>,
        /// Wall-clock turn duration in milliseconds. `None` on old files.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        elapsed_ms: Option<u64>,
        /// Typed verdicts (P119 / P70c) computed from the failure text BEFORE sent credentials were replaced in `agent_result`.
        /// Set only for a failed turn while this process holds sent credentials; a client then decides (upsell filter, headline status)
        /// on these and treats `agent_result` as display text. Absent from an older shell, whose text was never scrubbed (the client
        /// then reads the text), and ignored by an older client.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdicts: Option<crate::sampling::error_verdicts::ErrorVerdicts>,
    },
    /// One model response opened (Messages `message_start`), carrying the real message id, model, and input-side token counts.
    /// Rides the buffered chunk rail so it is ordered AHEAD of this response's agent chunks.
    /// Headless partial-mode framing consumes it to emit the real `message_start` id and input usage.
    /// Without it, framing synthesizes a placeholder id and zero-seeded usage.
    /// Messages backend only; other backends never emit it (the reducer keeps its placeholder fallback there).
    ///
    /// `input_tokens` is the uncached prompt portion.
    /// `cache_read_input_tokens` and `cache_creation_input_tokens` are the separate prompt-side cache buckets, both already known at `message_start`.
    ResponseStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default)]
        input_tokens: u64,
        #[serde(default)]
        cache_read_input_tokens: u64,
        #[serde(default)]
        cache_creation_input_tokens: u64,
    },
    /// This response's reasoning (thinking) block finished; carries its encrypted signature.
    /// Rides the buffered chunk rail so it is ordered right AFTER this response's thought chunks (and before its text).
    /// Headless partial-mode framing consumes it to emit `signature_delta` before the thinking block's `content_block_stop`, in order.
    /// Messages backend only.
    ReasoningCompleted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// A `redacted_thinking` block finished: the model's encrypted reasoning, opaque to the client; `data` is its blob.
    /// Rides the buffered chunk rail, so it is ordered with this response's thought chunks and `ReasoningCompleted` signatures.
    /// Headless Messages framing writes it into the assistant frame as a `redacted_thinking` block, in place.
    /// Messages backend only.
    RedactedThinking { data: String },
    /// One completed model response, so headless can emit a Messages API assistant frame per response.
    /// Ordered with the response's chunks; a tool loop emits several.
    /// The durable outcome rides `TurnCompleted`.
    ResponseCompleted {
        /// Provider message id (Messages `message.id`), when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        /// Verbatim wire stop reason (`end_turn`, `tool_use`, …), when reported.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<ResponseUsage>,
        /// Reasoning signature (encrypted content) for this response's thinking.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        /// The provider's matched stop sequence (Messages API `message.stop_sequence`).
        /// Present only when the model stopped on a configured stop sequence; `None` otherwise.
        /// Headless `streaming-messages-json` stamps it onto the assistant frame.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_sequence: Option<String>,
    },
    /// Catch-all for unrecognized session update types.
    /// Allows forward/backward compatibility when variants are added or removed.
    /// All fields from the unrecognized variant are discarded during deserialization.
    #[serde(other)]
    Unknown,
}

/// Metadata for a single memory file, sent to the pager for the memory modal.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct MemoryFileInfo {
    pub path: String,
    /// `"global"`, `"workspace"`, or `"session"`.
    pub source: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_epoch_secs: Option<u64>,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ImageCompressedEntry {
    pub index: usize,
    pub original_bytes: usize,
    pub compressed_bytes: usize,
    pub original_width: u32,
    pub original_height: u32,
    pub compressed_width: u32,
    pub compressed_height: u32,
}

impl From<&crate::session::image_normalize::ImageCompressionInfo> for ImageCompressedEntry {
    fn from(c: &crate::session::image_normalize::ImageCompressionInfo) -> Self {
        Self {
            index: c.index,
            original_bytes: c.original_bytes,
            compressed_bytes: c.compressed_bytes,
            original_width: c.original_width,
            original_height: c.original_height,
            compressed_width: c.compressed_width,
            compressed_height: c.compressed_height,
        }
    }
}

pub const DISK_FULL_ERROR_TYPE: &str = "disk_full";
pub const DISK_FULL_USER_MESSAGE: &str = "Out of disk space. Free some space and try again.";

/// `fuigo/session/prompt_complete` payload key of a failed stop's typed error kind.
/// camelCase like its payload siblings (`stopReason`, `cancelTrigger`). Value: `SamplingErrorKind::as_str()`.
/// The durable twin carries the same value in [`SessionUpdate::TurnCompleted`]'s typed `error_kind` field.
pub const PROMPT_COMPLETE_ERROR_KIND_KEY: &str = "errorKind";

/// `RetryState::Failed.error_type` for a context-window/size overflow.
/// Frozen shell ↔ pager wire value — old pagers match the literal.
pub const CONTEXT_LENGTH_ERROR_TYPE: &str = "context_length";

/// State of a retry operation or error for visual feedback in the TUI
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "type")]
pub enum RetryState {
    /// A retry is in progress
    Retrying {
        /// Upstream facts, independent of the truncated display message.
        #[serde(default)]
        upstream: fuigo_sampling_types::error::UpstreamError,
        /// Current retry attempt number (1-indexed)
        attempt: u32,
        /// Maximum number of retries allowed
        max_retries: u32,
        /// Human-readable reason for the retry
        reason: String,
        /// Sampler error kind when known; absent on old shells and non-sampler paces.
        #[serde(default)]
        error_type: Option<String>,
        /// Typed verdicts the shell computed from `reason` before any credential was replaced in it (P119). A client
        /// decides on these and only displays `reason`; absent on older shells, whose text is unscrubbed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdicts: Option<crate::sampling::error_verdicts::ErrorVerdicts>,
        /// P188: the request being resent had already streamed visible output for the current model response
        /// (`agent_message_chunk`, `agent_thought_chunk`, `tool_call_delta_chunk`) that the resend replaces. A client
        /// must drop that attempt's output: every update whose `_meta.streamStartMs` equals `streamStartMs` below
        /// (exact, also on replay); without `streamStartMs`, everything of those kinds since the current response
        /// began (the later of the prompt start, the last `response_completed`, and the last retry that carried this
        /// flag). The standard-rail mirror of this state (`_meta["fuigo/retryStatus"]`) is never output to void. The shell delivers this notification after every chunk of the discarded attempt and
        /// before any chunk of the resend, live and in `updates.jsonl` (so a `session/load` replay carries it too).
        /// Absent (false) on older shells and on a resend that follows no visible output.
        #[serde(
            rename = "discardEmitted",
            default,
            skip_serializing_if = "std::ops::Not::not"
        )]
        discard_emitted: bool,
        /// P188: the provider message id of the discarded response, when the backend gave one (Messages API
        /// `response_started`); absent otherwise. Only meaningful with `discardEmitted`.
        #[serde(rename = "messageId", default, skip_serializing_if = "Option::is_none")]
        message_id: Option<String>,
        /// P188: the `_meta.streamStartMs` every update of the discarded attempt carried. A client that keys on it
        /// drops exactly that attempt's output (live and on replay) instead of inferring where the response began.
        /// Only meaningful with `discardEmitted`; absent when the attempt's stream start is unknown.
        #[serde(
            rename = "streamStartMs",
            default,
            skip_serializing_if = "Option::is_none"
        )]
        stream_start_ms: Option<i64>,
    },
    /// All retries have been exhausted
    Exhausted {
        /// Upstream facts, independent of the truncated display message.
        #[serde(default)]
        upstream: fuigo_sampling_types::error::UpstreamError,
        /// Total number of attempts made
        attempts: u32,
        /// Human-readable reason for the failure
        reason: String,
        /// True when the exhaustion was caused by an HTTP 429 rate limit.
        /// Clients use this to show a user-friendly upgrade message instead of the raw `reason` string.
        #[serde(default)]
        is_rate_limited: bool,
        /// Sampler error kind that ran out of budget (`SamplingErrorKind::as_str()`), when known.
        /// Same vocabulary as `Retrying.error_type` and `Failed.error_type`; absent on older shells.
        /// Without it an exhaustion the pager renders loses the kind it would have classified
        /// (an empty-response exhaustion reads "Request failed" instead of "Empty response").
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_type: Option<String>,
        /// Typed verdicts the shell computed from `reason` before any credential was replaced in it (P119). A client
        /// decides on these and only displays `reason`; absent on older shells, whose text is unscrubbed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdicts: Option<crate::sampling::error_verdicts::ErrorVerdicts>,
    },
    /// A non-retryable error occurred (e.g., auth error, invalid params)
    Failed {
        /// Upstream facts, independent of the truncated display message.
        #[serde(default)]
        upstream: fuigo_sampling_types::error::UpstreamError,
        /// Category of the error (e.g., "auth", "invalid_params", "server")
        error_type: String,
        /// Human-readable error message
        message: String,
        /// Typed verdicts the shell computed from `message` before any credential was replaced in it (P119). A client
        /// decides on these and only displays `message`; absent on older shells, whose text is unscrubbed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verdicts: Option<crate::sampling::error_verdicts::ErrorVerdicts>,
    },
}

impl RetryState {
    /// P70b display sink: replace credentials this process sent upstream (exact match) in the human-readable text.
    ///
    /// P119: the verdicts a client decides on are computed FIRST, from the text as it arrived, and stamped into the
    /// state (once: a state that already carries verdicts keeps them, so a second pass over scrubbed text can never
    /// overwrite them). Everything the pager used to infer from the words of `reason` / `message` is then in
    /// `verdicts`, and the text can be rewritten freely.
    pub fn scrub_sent_credentials(&mut self) {
        use fuigo_telemetry::sent_credentials::scrub_in_place;
        self.stamp_verdicts();
        match self {
            Self::Retrying { upstream, .. }
            | Self::Exhausted { upstream, .. }
            | Self::Failed { upstream, .. } => upstream.project(),
        }
        match self {
            Self::Retrying { reason, .. } | Self::Exhausted { reason, .. } => {
                scrub_in_place(reason);
            }
            Self::Failed { message, .. } => {
                scrub_in_place(message);
            }
        }
    }

    /// Compute [`crate::sampling::error_verdicts::ErrorVerdicts`] from the text now in the state, unless it already
    /// carries some. An exhaustion is judged without its kind and a failure with it, as the pager always did.
    pub fn stamp_verdicts(&mut self) {
        use crate::sampling::error_verdicts::ErrorVerdicts;
        match self {
            Self::Retrying {
                reason,
                error_type,
                verdicts,
                ..
            } if verdicts.is_none() => {
                *verdicts = Some(ErrorVerdicts::for_retry(error_type.as_deref(), reason));
            }
            Self::Exhausted {
                reason, verdicts, ..
            } if verdicts.is_none() => {
                *verdicts = Some(ErrorVerdicts::for_retry(None, reason));
            }
            Self::Failed {
                error_type,
                message,
                verdicts,
                ..
            } if verdicts.is_none() => {
                *verdicts = Some(ErrorVerdicts::for_retry(Some(error_type), message));
            }
            _ => {}
        }
    }

    /// The verdicts a client decides on, when the shell stamped them.
    pub fn verdicts(&self) -> Option<&crate::sampling::error_verdicts::ErrorVerdicts> {
        match self {
            Self::Retrying { verdicts, .. }
            | Self::Exhausted { verdicts, .. }
            | Self::Failed { verdicts, .. } => verdicts.as_ref(),
        }
    }
}

impl SessionUpdate {
    /// Builds the `ModelChanged` update a model switch broadcasts to the session's clients.
    pub fn model_changed(
        model_id: impl Into<String>,
        reasoning_effort: Option<String>,
        context_window_selection: Option<u64>,
    ) -> Self {
        SessionUpdate::ModelChanged {
            model_id: model_id.into(),
            reasoning_effort,
            context_window_selection,
            route: None,
        }
    }
    /// [`Self::model_changed`] naming the route the engine uses for the model.
    pub fn with_route(mut self, route_label: Option<String>) -> Self {
        if let SessionUpdate::ModelChanged { route, .. } = &mut self {
            *route = route_label;
        }
        self
    }
    /// P70b display sink: replace credentials this process sent upstream (exact match) in the variants that carry
    /// error text from a failed model or tool call. Applied where a Fuigo notification is sent, so the client, the
    /// persisted `updates.jsonl`, the standard-rail retry mirror and the notification hooks all get the scrubbed text.
    ///
    /// Deliberately not a walk over every string: some variants are state the client or a later turn acts on
    /// (`CompactionCheckpoint`, `DiffReview`), and rewriting those would change behaviour, not just display.
    pub fn scrub_sent_credentials(&mut self) {
        use fuigo_telemetry::sent_credentials::scrub_in_place;
        match self {
            Self::RetryState(state) => state.scrub_sent_credentials(),
            Self::AutoCompactFailed { error }
            | Self::AutoRecoveryStarted { error, .. }
            | Self::AutoRecoveryExhausted { error, .. } => {
                scrub_in_place(error);
            }
            Self::SubagentFinished {
                error: Some(error), ..
            } => {
                scrub_in_place(error);
            }
            Self::MemoryFlushCompleted { result, .. }
            | Self::MemoryDreamCompleted { result, .. } => {
                scrub_in_place(result);
            }
            // Set only for a failed turn: the error text (`prompt_complete_fields`).
            Self::TurnCompleted {
                agent_result: Some(result),
                ..
            } => {
                scrub_in_place(result);
            }
            _ => {}
        }
    }
}

/// Chunk `_meta` key tagging the standard-rail mirror of a [`RetryState`]; its value is the `RetryState` object as `retry_state` carries it (`type` tag, snake_case fields).
/// The shell sends every `retry_state` twice: on `_fuigo/session_notification` for Fuigo clients, and as a live-only `session/update` `agent_thought_chunk` that stock ACP clients render.
/// A thought, never an `agent_message_chunk`: clients such as Murage fold message chunks into the stored, forwarded answer, but show thought chunks only in the thinking area.
/// Fuigo clients (the pager, headless mode) render retries from `retry_state` and skip chunks carrying this key.
pub const RETRY_STATUS_META_KEY: &str = "fuigo/retryStatus";

/// Progress line for the standard-rail mirror of `state`.
///
/// Ends with a blank line so reasoning that follows starts its own paragraph in clients
/// that concatenate thought chunks. `after_thought_text` opens with one for the same
/// reason when streamed reasoning came first: without it the line is glued to the end of
/// the model's last reasoning sentence.
///
/// A disk-full failure is the one `retry_state` on this rail that is not about the model,
/// so it gets its own subject instead of "The model request failed".
///
/// An exhaustion counts its attempts in the singular when there was only one: an
/// empty-response budget that the configured retry budget cannot fund gives up after the
/// first reply.
pub fn retry_status_text(state: &RetryState, after_thought_text: bool) -> String {
    let separator = if after_thought_text { "\n\n" } else { "" };
    if let RetryState::Failed {
        error_type,
        message,
        ..
    } = state
        && error_type == DISK_FULL_ERROR_TYPE
    {
        return format!("{separator}Fuigo could not save this session: {message}\n\n");
    }
    match state {
        RetryState::Retrying {
            attempt,
            max_retries,
            reason,
            discard_emitted,
            ..
        } => {
            // P188: a stock client cannot drop the partial reply it already shows, so at least say it is void
            let discarded = if *discard_emitted {
                ", discarding the partial reply above"
            } else {
                ""
            };
            format!(
                "{separator}Retrying the model ({attempt}/{max_retries}){discarded}: {reason}\n\n"
            )
        }
        RetryState::Exhausted {
            attempts, reason, ..
        } => {
            // A budget that leaves no resend gives up after one attempt, so the count is not
            // always plural.
            let plural = if *attempts == 1 {
                "attempt"
            } else {
                "attempts"
            };
            format!("{separator}The model request failed after {attempts} {plural}: {reason}\n\n")
        }
        RetryState::Failed { message, .. } => {
            format!("{separator}The model request failed: {message}\n\n")
        }
    }
}

/// The standard `agent_thought_chunk` that mirrors `state`, tagged with [`RETRY_STATUS_META_KEY`].
pub fn retry_status_update(state: &RetryState, after_thought_text: bool) -> acp::SessionUpdate {
    let mut meta = serde_json::Map::new();
    if let Ok(value) = serde_json::to_value(state) {
        meta.insert(RETRY_STATUS_META_KEY.to_string(), value);
    }
    acp::SessionUpdate::AgentThoughtChunk(
        acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(
            retry_status_text(state, after_thought_text),
        )))
        .meta(Some(meta)),
    )
}

/// The live-only `session/update` notification mirroring `state` for `session_id`: [`retry_status_update`] plus timestamp meta and `promptId` when known.
/// Never an `eventId`: the mirror is not persisted, and a reconnect cursor must never point at an unpersisted line.
pub fn retry_status_notification(
    session_id: acp::SessionId,
    state: &RetryState,
    prompt_id: Option<String>,
    after_thought_text: bool,
) -> acp::SessionNotification {
    let mut meta = serde_json::Map::new();
    meta.insert(
        "agentTimestampMs".to_string(),
        chrono::Utc::now().timestamp_millis().into(),
    );
    if let Some(prompt_id) = prompt_id {
        meta.insert("promptId".to_string(), prompt_id.into());
    }
    acp::SessionNotification::new(session_id, retry_status_update(state, after_thought_text))
        .meta(Some(meta))
}

/// Whether `update` is a retry-status mirror (see [`RETRY_STATUS_META_KEY`]).
/// Matches a tagged chunk of either text kind, so a client never renders a mirror as reasoning or as answer text.
pub fn is_retry_status_update(update: &acp::SessionUpdate) -> bool {
    let (acp::SessionUpdate::AgentThoughtChunk(chunk)
    | acp::SessionUpdate::AgentMessageChunk(chunk)) = update
    else {
        return false;
    };
    chunk
        .meta
        .as_ref()
        .is_some_and(|meta| meta.contains_key(RETRY_STATUS_META_KEY))
}

/// Whether a terminal retry failure is a recoverable authentication error (expired/invalid credentials, 401).
/// The user can fix those by signing in again; this drives the actionable re-auth banner.
///
/// `legacy_auth` is excluded: its message carries its own migration guidance (`fuigo update` / `fuigo logout` / `fuigo login`), shown verbatim.
/// `auth_transient` is excluded for the opposite reason: it is emitted only when the failure self-heals (`AuthManager::requires_manual_reauth`).
/// Its message already says it recovers on its own, so no `/login` banner is shown.
/// `auth_destination_refused` (P42) is excluded too: the session token was withheld because the destination may
/// not receive it, signing in again cannot fix that, and the message carries the `[endpoints]` remedy instead.
pub fn is_reauthable_failure(error_type: Option<&str>, message: &str) -> bool {
    if matches!(
        error_type,
        Some("legacy_auth") | Some("auth_transient") | Some(AUTH_DESTINATION_REFUSED_ERROR_TYPE)
    ) {
        return false;
    }
    error_type == Some("auth") || message.contains(UNAUTHORIZED_NEEDLE)
}

/// P42: turn error type for a 401 caused by withholding the session token from a destination that may not
/// receive it. Not re-authable (see [`is_reauthable_failure`]).
pub const AUTH_DESTINATION_REFUSED_ERROR_TYPE: &str = "auth_destination_refused";

/// P42: the `[endpoints]` remedy that leads an [`AUTH_DESTINATION_REFUSED_ERROR_TYPE`] message.
pub const AUTH_DESTINATION_REFUSED_REMEDY: &str = "Your session token goes only to https origins in `[endpoints]`, never loopback: add this endpoint there or give the model an `api_key`.";

/// P42: the one plain sentence that follows the remedy. It names no HTTP status on purpose (see
/// [`auth_destination_refused_message`]).
pub const AUTH_DESTINATION_REFUSED_SENTENCE: &str =
    "The endpoint rejected a request that carried no credential.";

/// P42: the whole message for a 401 on a request whose session token was withheld because its destination
/// may not receive it.
///
/// Order is load-bearing for clients: the [`AUTH_DESTINATION_REFUSED_REMEDY`] first, then
/// [`AUTH_DESTINATION_REFUSED_SENTENCE`], then `diagnostics` (the `  Model:` / `  Auth:` / `  Version:` block),
/// then the refused destination. The pager cuts a banner at the first `Model:` line and caps it near 200
/// characters, so the remedy and the sentence (one paragraph, 195 characters together) are what it shows;
/// the destination URL sits below the cut.
///
/// The text carries no `(401)`, `Unauthorized (` or `status NNN`, and the turn error sends no `http_status`:
/// a client that sniffs either for its sign-in prompt (and the prompt it stashes for a post-login resubmit)
/// must not treat this as re-authable. Signing in again cannot fix a destination.
///
/// P149 (S12, live lane C2 D4): the destination is shown by location only. A base URL can carry a password
/// (`https://user:pass@host`) or a query secret (`?key=…`), so those become `<redacted>`; a URL without either is
/// printed exactly as configured.
pub fn auth_destination_refused_message(destination: &str, diagnostics: &str) -> String {
    let diagnostics = diagnostics.trim_matches('\n');
    let destination = if destination.contains(['@', '?', '#', '\\']) {
        fuigo_auth::redact_url(destination)
    } else {
        destination.to_owned()
    };
    format!(
        "{AUTH_DESTINATION_REFUSED_REMEDY} {AUTH_DESTINATION_REFUSED_SENTENCE}\n\n{diagnostics}\n  Endpoint:  {destination}"
    )
}

/// Text fallback for 401s that arrive without a typed `error_type`.
/// Messages lacking this exact literal rely on the typed `error_type == "auth"` alone.
pub const UNAUTHORIZED_NEEDLE: &str = "Unauthorized (401)";

/// Broader sub-needle of [`UNAUTHORIZED_NEEDLE`]; with a known-401 status the pager also matches banner-formatted text.
pub const HTTP_401_NEEDLE: &str = "(401)";

/// Status updates for relay sync (session sharing) feature.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "status")]
pub enum RelaySyncStatus {
    /// Successfully connected to relay, session is now shareable
    Connected {
        /// The URL where this session can be viewed, when `FUIGO_CODE_WEB_URL`
        /// is configured. Absent otherwise: no destination is invented, and
        /// the field is omitted from the wire so clients that never read it
        /// see the same notification they always did.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        share_url: Option<String>,
    },
    /// Disconnected from relay (will auto-reconnect)
    Disconnected,
    /// Reconnecting to relay
    Reconnecting {
        /// Current attempt number
        attempt: u32,
    },
}

/// A diff content item that serializes compatibly with `acp::ToolCallContent::Diff`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(tag = "type", rename = "diff")]
pub struct DiffContent {
    /// The diff details.
    #[serde(flatten)]
    pub diff: acp::Diff,
}

/// Notification requesting user feedback based on session heuristics.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct FeedbackRequestNotification {
    /// Unique ID for this feedback request
    pub request_id: String,
    /// The tier that triggered this request
    pub tier: String,
    /// Human-readable prompt to show the user
    pub prompt: String,
    /// Whether this is a non-intrusive/dismissible request
    pub dismissible: bool,
    /// Trigger type identifier (e.g., "tier1_engagement", "tier2_complex_recovery")
    pub trigger_type: String,
    /// The specific condition that was met (e.g., "turns >= 10 AND tool_calls >= 5 AND ...")
    pub trigger_condition: String,
    /// Human-readable explanation of what triggered this request with actual values
    pub trigger_reason: String,
    pub stars: bool,
    pub thumbs: bool,
    pub text: bool,
}

impl From<FeedbackRequestData> for FeedbackRequestNotification {
    fn from(data: FeedbackRequestData) -> Self {
        Self {
            request_id: data.request_id,
            tier: format!("{:?}", data.tier).to_lowercase(),
            stars: data.stars,
            thumbs: data.thumbs,
            text: data.text,
            prompt: data.prompt,
            dismissible: data.dismissible,
            trigger_type: data.trigger_type,
            trigger_condition: data.trigger_condition.condition.clone(),
            trigger_reason: data.trigger_condition.trigger_reason(),
        }
    }
}

// ── Compaction checkpoint types ────────────────────────────────────────

/// Metadata stored in `updates.jsonl` as a `CompactionCheckpoint` session update.
///
/// This is a lightweight reference; the full compacted conversation lives in a separate file (`compaction_checkpoints/{checkpoint_id}.json`).
/// Where a checkpoint marker's file lives inside `session_dir`. A marker can come from a remote or shared session, so
/// its `checkpoint_file` is trusted only in the exact form compaction writes, `compaction_checkpoints/<token>.json`
/// with a plain-token name; anything else (`..`, an absolute path, extra components) resolves to a path that never
/// exists, so the caller sees an ordinary missing checkpoint and nothing outside the session directory is touched.
pub(crate) fn contained_checkpoint_path(
    session_dir: &std::path::Path,
    checkpoint_file: &str,
) -> std::path::PathBuf {
    let ok = checkpoint_file
        .strip_prefix("compaction_checkpoints/")
        .and_then(|n| n.strip_suffix(".json"))
        .is_some_and(|id| {
            !id.is_empty()
                && id.len() <= 128
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        });
    if ok {
        session_dir.join(checkpoint_file)
    } else {
        session_dir.join("compaction_checkpoints").join(".rejected")
    }
}

/// Read the checkpoint file a marker names, from inside `session_dir` only. Every checkpoint read goes through here.
///
/// [`contained_checkpoint_path`] checks the marker's path as text. That alone still followed a symlink planted at
/// `compaction_checkpoints/<id>.json` (or a symlinked `compaction_checkpoints` directory) to a file outside the
/// session, which then became the session's summary and was copied into its forks (P146, S17). Compaction only ever
/// writes a regular file in a real directory, so anything else is refused with `NotFound`: callers treat it exactly as
/// a missing checkpoint, the way they treat a marker whose path is refused as text. Neither the directory nor the
/// file is ever followed through a symlink, including one swapped in after a check, and a FIFO there cannot block the
/// read (see `open_beneath_nofollow`).
pub(crate) fn read_contained_checkpoint(
    session_dir: &std::path::Path,
    checkpoint_file: &str,
) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let refused = |what: &str| {
        let error = std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!(
                "compaction checkpoint {checkpoint_file:?} refused: {what}; it is treated as missing"
            ),
        );
        tracing::warn!(session_dir = %session_dir.display(), %error, "compaction checkpoint refused");
        error
    };
    let path = contained_checkpoint_path(session_dir, checkpoint_file);
    if path.file_name() == Some(std::ffi::OsStr::new(".rejected")) {
        return Err(refused("its path is not inside compaction_checkpoints/"));
    }
    let relative = path
        .strip_prefix(session_dir)
        .map_err(|_| refused("its path is not inside the session folder"))?;
    let mut file = match crate::session::storage::open_beneath_nofollow(session_dir, relative) {
        Ok(file) => file,
        Err(crate::session::storage::BeneathRefusal::Refused(what)) => return Err(refused(what)),
        Err(crate::session::storage::BeneathRefusal::Io(error)) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(refused("it is not a regular file"));
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct CompactionCheckpointInfo {
    /// Unique checkpoint identifier (UUID).
    pub checkpoint_id: String,
    /// The prompt index at the time compaction completed.
    /// The next real user prompt will receive this index.
    pub prompt_index_at_compaction: usize,
    /// Relative path to the checkpoint file inside the session directory (e.g., `"compaction_checkpoints/<uuid>.json"`).
    pub checkpoint_file: String,
    /// If this compaction was triggered by auto-compact, contains the auto-continue prompt that was injected after compaction.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_continue: Option<AutoContinueInfo>,
    /// Schema version for forward compatibility.
    pub schema_version: u32,
    /// ISO 8601 timestamp of when the checkpoint was created.
    pub created_at: String,
}

/// Information about the auto-continue prompt injected after auto-compaction.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub struct AutoContinueInfo {
    /// The exact text of the auto-continue prompt that was added as a user message.
    pub prompt_text: String,
}

/// The on-disk format for a compaction checkpoint file.
///
/// Stored at `{session_dir}/compaction_checkpoints/{checkpoint_id}.json`.
/// Contains the full compacted conversation history.
/// The replay pipeline uses it to deterministically reconstruct the model's view without re-running compaction.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CompactionCheckpointFile {
    /// Resolved inherited prefix; zero means released. Missing on legacy files. Informational: nothing reads it to
    /// decide what a resumed model sees.
    ///
    /// Written as `resolved_prefix_len`; `inherited_prefix_len` (1.0.10-1.0.19) is still read. The key was renamed
    /// because those releases replace a resumed session's `chat_history.jsonl` with a text-only rebuild whenever the
    /// latest checkpoint carries `inherited_prefix_len`, which loses every tool call after it (P88). Under the new key a
    /// compaction made by this version reads as a legacy checkpoint there, so running an older binary on the same
    /// sessions keeps their history intact.
    #[serde(
        default,
        rename = "resolved_prefix_len",
        alias = "inherited_prefix_len"
    )]
    pub inherited_prefix_len: Option<usize>,
    /// Unique checkpoint identifier (matches [`CompactionCheckpointInfo::checkpoint_id`]).
    pub checkpoint_id: String,
    /// The prompt index at the time compaction completed.
    pub prompt_index_at_compaction: usize,
    /// The exact compacted conversation used by the model.
    pub compacted_history: Vec<crate::sampling::ConversationItem>,
    /// Schema version for forward compatibility.
    pub schema_version: u32,
    /// ISO 8601 timestamp of when the checkpoint was created.
    pub created_at: String,
    /// The original User(user_info) text from before compaction.
    /// Cross-compaction rewind uses it to restore the user_info the model originally saw for pre-compaction turns.
    /// Otherwise the rewind would use the user_info rebuilt from the compacted conversation.
    /// `None` in older checkpoints (schema_version 1 without this field).
    #[serde(default)]
    pub original_user_info: Option<String>,
    /// The head held `project_files_withheld` at compaction time. `original_user_info` keeps only its text, so a rewind
    /// across this compaction marks the head it rebuilds from this. Absent means false, as in older checkpoints.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub original_head_withheld: bool,
    /// File paths that were re-read and injected after compaction.
    /// Informational: kept for debugging and for understanding replay.
    #[serde(default)]
    pub reread_file_paths: Vec<String>,
}

/// A compaction segment to persist under `compaction/segment_NNN.md`.
/// Storage assigns the resume-safe index and renders the markdown (it owns the index the header/metadata embed).
/// The caller therefore supplies the render inputs.
#[derive(Debug, Clone)]
pub struct CompactionSegmentFile {
    pub items: Vec<fuigo_sampling_types::ConversationItem>,
    /// Curated summary, analysis tags already stripped.
    pub summary: String,
    pub detail: fuigo_chat_state::CompactionDetail,
    pub checkpoint: Option<(String, usize)>,
    /// ISO-8601, for the segment metadata.
    pub timestamp: String,
}

/// On-disk artifact capturing the exact compaction request sent to the model plus the response (or final error) it produced.
///
/// Stored at `{session_dir}/compaction_requests/{request_id}.json`.
/// Rides on the post-turn session archive to cloud storage, where it can be downloaded for prompt iteration.
/// It records the exact `chat_history` sent, the prompt variant, any `/compact <text>` user context, the model, and the resulting summary (or error).
/// Replay the request locally to A/B test alternate prompt wordings against the same input.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CompactionRequestFile {
    /// Schema version for forward compatibility.
    pub schema_version: u32,
    /// Unique artifact identifier (filename stem).
    /// This is a per-artifact ID, not the model API's `x_fuigo_req_id` (which is generated per-attempt inside the sampling layer).
    pub request_id: String,
    /// ISO 8601 timestamp of when the compaction call started.
    pub created_at: String,
    /// What kicked off the compaction: `"manual"` (user ran `/compact`) or `"auto"`.
    pub trigger: String,
    /// Which prompt template was used.
    /// `"short"` is the concise self-summarization; `"detailed"` is the 10-section structured prompt for fuigo-build and similar agents.
    pub prompt_variant: String,
    /// The model id that ran the summarization.
    pub model: String,
    /// User-provided context from `/compact <text>`, if any.
    pub user_context: Option<String>,
    /// The full `ConversationItem` list sent to the model, with the summarization prompt already appended as the final user message.
    /// Replaying this against any model reproduces the exact request.
    pub chat_history: Vec<crate::sampling::ConversationItem>,
    /// Tool definitions attached to the request (same effective set as the turn loop, for prompt-prefix/KV-cache alignment).
    /// Empty for artifacts written before tools were attached.
    /// Backend-hosted tools are not recorded: they are not serializable and exist only on the backend.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<crate::sampling::ToolSpec>,
    /// Generated summary text, on success. `None` if all retries failed.
    pub summary: Option<String>,
    /// Most recent error message captured during the retry loop, if any.
    ///
    /// `None` on a first-attempt success.
    /// May co-occur with `summary` when a transient failure was eventually retried successfully.
    /// The field then documents the recovered failure and `summary` carries the final result.
    /// On total failure (all retries exhausted, or a deterministic error) `summary` is `None` and this field carries the final error.
    pub error: Option<String>,
    /// Number of attempts the retry loop made before settling on the final outcome.
    pub attempts: u32,
    /// Per-attempt diagnostics (one per retry-loop iteration), in order.
    /// Records each rejected/degraded attempt so retries aren't bumped invisibly.
    /// Empty on artifacts written before schema v2.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attempt_details: Vec<fuigo_chat_state::compaction_utils::CompactionAttempt>,
}

/// On-disk artifact capturing the exact recap request sent to the model plus the response (or final error) it produced.
///
/// Stored at `{session_dir}/recap_requests/{request_id}.json`.
/// Rides on the post-turn session archive to cloud storage (same path as compaction request artifacts).
/// So a recap prompt problem or garbled model output can be replayed offline.
/// Recap never mutates the conversation; this file is the only durable record of what was sent for `/recap` or an automatic recap.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct RecapRequestFile {
    /// Schema version for forward compatibility.
    pub schema_version: u32,
    /// Unique artifact identifier (filename stem).
    /// Distinct from the model API's `x_fuigo_req_id` (also recorded below for proxy correlation).
    pub request_id: String,
    /// ISO 8601 timestamp of when the recap model call started.
    pub created_at: String,
    /// What kicked off the recap: `"manual"` (`/recap`) or `"auto"` (the user returned after being away).
    pub trigger: String,
    /// The model id used for the recap side-call.
    pub model: String,
    /// Sampling request id sent to the proxy (`fuigo-recap-{uuid}`).
    pub x_fuigo_req_id: String,
    /// Sampling conversation id (`recap-{uuid}`).
    pub x_fuigo_conv_id: String,
    /// Whether the side-call requested reasoning/thinking removal before budgeting.
    /// The over-budget path removes reasoning independently.
    pub strip_reasoning: bool,
    /// Reminder tag used in the recap instruction (`system-reminder` or the alternate `system_reminder` form).
    pub reminder_tag: String,
    /// The full `ConversationItem` list sent to the model, with the recap instruction already appended as the final user message.
    /// Replaying this against any model reproduces the exact request.
    pub chat_history: Vec<crate::sampling::ConversationItem>,
    /// Cleaned one-line recap body shown to the user, on success.
    /// `None` if the model call failed or returned empty after cleaning.
    pub summary: Option<String>,
    /// Raw `assistant_text()` from the model before `clean_recap_text`.
    /// Kept for diagnosing garbled output (tool-call XML / CJK junk) that cleaning only partially trims.
    /// `None` when the call never returned a response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_response: Option<String>,
    /// Error message if preparation or the model call failed, or if the cleaned summary was empty.
    pub error: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P70b: the error-bearing updates have every credential sent upstream replaced; state-bearing ones are untouched.
    #[test]
    fn error_bearing_updates_scrub_credentials_sent_upstream() {
        const CRED: &str = "p70b-notification-cred-0123";
        fuigo_telemetry::sent_credentials::record(CRED);
        let with = |s: &str| format!("bad key {CRED}: {s}");
        let mut updates = vec![
            SessionUpdate::RetryState(RetryState::Retrying {
                attempt: 1,
                max_retries: 3,
                reason: with("retrying"),
                error_type: None,
                upstream: Default::default(),
                verdicts: None,
                discard_emitted: false,
                message_id: None,
                stream_start_ms: None,
            }),
            SessionUpdate::RetryState(RetryState::Exhausted {
                attempts: 3,
                reason: with("exhausted"),
                is_rate_limited: false,
                error_type: None,
                upstream: Default::default(),
                verdicts: None,
            }),
            SessionUpdate::RetryState(RetryState::Failed {
                error_type: "api".into(),
                message: with("failed"),
                upstream: Default::default(),
                verdicts: None,
            }),
            SessionUpdate::AutoCompactFailed {
                error: with("compact"),
            },
            SessionUpdate::AutoRecoveryStarted {
                attempt: 1,
                max_retries: 2,
                error: with("recovery"),
                delay_ms: 10,
            },
            SessionUpdate::AutoRecoveryExhausted {
                attempts: 2,
                error: with("recovery exhausted"),
            },
            SessionUpdate::MemoryFlushCompleted {
                result: with("flush"),
                path: None,
            },
            SessionUpdate::MemoryDreamCompleted {
                result: with("dream"),
                path: None,
            },
            SessionUpdate::TurnCompleted {
                prompt_id: "p".into(),
                stop_reason: "error".into(),
                agent_result: Some(with("turn")),
                error_kind: Some("api".into()),
                usage: None,
                elapsed_ms: None,
                verdicts: None,
            },
            SessionUpdate::SubagentFinished {
                subagent_id: "sa".into(),
                child_session_id: "child".into(),
                status: "failed".into(),
                error: Some(with("subagent")),
                tool_calls: 0,
                turns: 1,
                duration_ms: 5,
                tokens_used: 0,
                output: None,
                will_wake: false,
            },
        ];
        for update in &mut updates {
            update.scrub_sent_credentials();
            let wire = serde_json::to_string(update).unwrap();
            assert!(!wire.contains(CRED), "{wire}");
            assert!(wire.contains("bad key <redacted>"), "{wire}");
        }
        let mut hook = SessionUpdate::HookAnnotation {
            message: with("hook output is not upstream error text"),
        };
        hook.scrub_sent_credentials();
        assert!(serde_json::to_string(&hook).unwrap().contains(CRED));
    }

    /// Every retry state mirrors onto a live `agent_thought_chunk` tagged `fuigo/retryStatus`, never onto `agent_message_chunk`.
    /// Stock ACP clients (Murage) fold message chunks into the answer and show thought chunks only in the thinking area.
    #[test]
    fn retry_status_update_is_a_tagged_thought_for_every_state() {
        let cases = [
            (
                RetryState::Retrying {
                    attempt: 1,
                    max_retries: 2,
                    reason: "empty response from model (reasoning_only)".into(),
                    error_type: Some("empty_response".into()),
                    upstream: Default::default(),
                    verdicts: None,
                    discard_emitted: false,
                    message_id: None,
                    stream_start_ms: None,
                },
                "Retrying the model (1/2): empty response from model (reasoning_only)\n\n",
            ),
            (
                RetryState::Exhausted {
                    attempts: 3,
                    reason: "429 Too Many Requests".into(),
                    is_rate_limited: true,
                    error_type: None,
                    upstream: Default::default(),
                    verdicts: None,
                },
                "The model request failed after 3 attempts: 429 Too Many Requests\n\n",
            ),
            (
                RetryState::Failed {
                    error_type: "empty_response".into(),
                    message: "empty response from model (reasoning_only)".into(),
                    upstream: Default::default(),
                    verdicts: None,
                },
                "The model request failed: empty response from model (reasoning_only)\n\n",
            ),
        ];
        for (state, text) in cases {
            let update = retry_status_update(&state, false);
            assert!(is_retry_status_update(&update), "{state:?}: tagged");
            let wire = serde_json::to_value(&update).expect("update serializes");
            assert_eq!(
                wire["sessionUpdate"], "agent_thought_chunk",
                "{state:?}: a thought, never answer text"
            );
            assert_eq!(wire["content"]["text"], text, "{state:?}: text");
            assert_eq!(
                wire["_meta"][RETRY_STATUS_META_KEY],
                serde_json::to_value(&state).unwrap(),
                "{state:?}: structured state in the chunk meta"
            );
        }
        let untagged = acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(
            acp::ContentBlock::Text(acp::TextContent::new("model reasoning".to_string())),
        ));
        assert!(
            !is_retry_status_update(&untagged),
            "real reasoning is not a mirror"
        );
    }

    /// The disk-full `retry_state` is the one failure on this rail that has nothing to do with
    /// the model, so its mirror does not tell the user the model request failed.
    #[test]
    fn the_disk_full_mirror_names_the_disk_not_the_model() {
        let state = RetryState::Failed {
            error_type: DISK_FULL_ERROR_TYPE.to_string(),
            message: DISK_FULL_USER_MESSAGE.to_string(),
            upstream: Default::default(),
            verdicts: None,
        };
        assert_eq!(
            retry_status_text(&state, false),
            "Fuigo could not save this session: Out of disk space. Free some space and try again.\n\n"
        );
        assert_eq!(
            retry_status_text(&state, true),
            "\n\nFuigo could not save this session: Out of disk space. Free some space and try again.\n\n"
        );
        assert_eq!(
            retry_status_text(
                &RetryState::Failed {
                    error_type: "api".to_string(),
                    message: "upstream exploded".to_string(),
                    upstream: Default::default(),
                    verdicts: None,
                },
                false
            ),
            "The model request failed: upstream exploded\n\n",
            "every other failure keeps the model-request wording"
        );
    }

    /// B-R5-2 made `attempts == 1` reachable on this line: an empty-response budget whose
    /// configured retry budget leaves no resend gives up after its single attempt, and the
    /// exhaustion still has to name the count. "after 1 attempts" is the wrong sentence.
    #[test]
    fn a_single_attempt_exhaustion_counts_in_the_singular() {
        let one = RetryState::Exhausted {
            attempts: 1,
            reason: "empty response from model (reasoning_only)".into(),
            is_rate_limited: false,
            error_type: Some("empty_response".into()),
            upstream: Default::default(),
            verdicts: None,
        };
        assert_eq!(
            retry_status_text(&one, false),
            "The model request failed after 1 attempt: empty response from model (reasoning_only)\n\n"
        );
        let two = RetryState::Exhausted {
            attempts: 2,
            reason: "empty response from model (reasoning_only)".into(),
            is_rate_limited: false,
            error_type: Some("empty_response".into()),
            upstream: Default::default(),
            verdicts: None,
        };
        assert_eq!(
            retry_status_text(&two, false),
            "The model request failed after 2 attempts: empty response from model (reasoning_only)\n\n",
            "every other count stays plural"
        );
    }

    /// Clients concatenate thought chunks, so a mirror that follows streamed reasoning
    /// opens its own paragraph instead of running into the model's last sentence.
    #[test]
    fn a_mirror_after_reasoning_opens_its_own_paragraph() {
        let state = RetryState::Retrying {
            attempt: 1,
            max_retries: 3,
            reason: "Server error; retrying request".into(),
            error_type: Some("api".into()),
            upstream: Default::default(),
            verdicts: None,
            discard_emitted: false,
            message_id: None,
            stream_start_ms: None,
        };
        assert_eq!(
            format!(
                "The model is thinking.{}",
                retry_status_text(&state, /*after_thought_text*/ true)
            ),
            "The model is thinking.\n\nRetrying the model (1/3): Server error; retrying request\n\n"
        );
        assert_eq!(
            retry_status_text(&state, false),
            "Retrying the model (1/3): Server error; retrying request\n\n",
            "the turn's first thought text needs no leading blank line"
        );
    }

    #[test]
    fn http_401_needle_is_contained_in_unauthorized_needle() {
        // Pins the sub-needle doc claim.
        assert!(UNAUTHORIZED_NEEDLE.contains(HTTP_401_NEEDLE));
    }

    #[test]
    fn recap_request_file_roundtrips() {
        let artifact = RecapRequestFile {
            schema_version: 1,
            request_id: "artifact-1".into(),
            created_at: "2026-06-30T00:00:00Z".into(),
            trigger: "auto".into(),
            model: "v9-zingster".into(),
            x_fuigo_req_id: "fuigo-recap-abc".into(),
            x_fuigo_conv_id: "recap-abc".into(),
            strip_reasoning: false,
            reminder_tag: "system-reminder".into(),
            chat_history: vec![],
            summary: Some("We fixed the flaky test in queue_worker.".into()),
            raw_response: Some("We fixed the flaky test in queue_worker.".into()),
            error: None,
        };
        let json = serde_json::to_string(&artifact).unwrap();
        let parsed: RecapRequestFile = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.schema_version, 1);
        assert_eq!(parsed.trigger, "auto");
        assert_eq!(parsed.x_fuigo_req_id, "fuigo-recap-abc");
        assert_eq!(
            parsed.summary.as_deref(),
            Some("We fixed the flaky test in queue_worker.")
        );
        assert!(parsed.error.is_none());
    }

    #[test]
    fn compaction_request_file_v2_roundtrips_attempt_details() {
        use fuigo_chat_state::compaction_utils::CompactionAttempt;
        let artifact = CompactionRequestFile {
            schema_version: 2,
            request_id: "req-1".into(),
            created_at: "2026-06-15T00:00:00Z".into(),
            trigger: "auto".into(),
            prompt_variant: "detailed".into(),
            model: "fuigo".into(),
            user_context: None,
            chat_history: vec![],
            tools: vec![],
            summary: Some("the accepted summary".into()),
            error: None,
            attempts: 2,
            attempt_details: vec![
                // A rejected degraded attempt: the loop captures the raw text.
                CompactionAttempt {
                    attempt: 1,
                    outcome: "degenerate".into(),
                    summary_chars: 22,
                    summary: Some("Now I will do X, Y, Z.".into()),
                    error: None,
                },
                // The accepted retry: text lives in the top-level `summary`.
                CompactionAttempt {
                    attempt: 2,
                    outcome: "success".into(),
                    summary_chars: 4096,
                    summary: None,
                    error: None,
                },
            ],
        };
        let json = serde_json::to_string(&artifact).unwrap();
        let parsed: CompactionRequestFile = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed.schema_version, 2);
        assert_eq!(parsed.attempt_details.len(), 2);
        assert_eq!(parsed.attempt_details[0].outcome, "degenerate");
        assert_eq!(
            parsed.attempt_details[0].summary.as_deref(),
            Some("Now I will do X, Y, Z.")
        );
        assert_eq!(parsed.attempt_details[1].outcome, "success");
        assert_eq!(parsed.attempt_details[1].summary, None);
    }

    #[test]
    fn compaction_request_file_v1_without_attempt_details_defaults_empty() {
        // A pre-schema-v2 artifact carries no `attempt_details` key; it must still deserialize, defaulting the new field to empty
        let json = serde_json::json!({
            "schema_version": 1,
            "request_id": "req-old",
            "created_at": "2026-06-01T00:00:00Z",
            "trigger": "manual",
            "prompt_variant": "detailed",
            "model": "fuigo",
            "user_context": null,
            "chat_history": [],
            "summary": "ok",
            "error": null,
            "attempts": 1
        });
        let parsed: CompactionRequestFile = serde_json::from_value(json).unwrap();
        assert!(parsed.attempt_details.is_empty());
        assert!(parsed.tools.is_empty());
    }

    #[test]
    fn subagent_progress_serializes_snake_case_tag() {
        let update = SessionUpdate::SubagentProgress {
            subagent_id: "sub-1".into(),
            parent_session_id: "parent-1".into(),
            child_session_id: "child-1".into(),
            duration_ms: 5000,
            turn_count: 3,
            tool_call_count: 12,
            tokens_used: 45_000,
            context_window_tokens: 256_000,
            context_usage_pct: 35,
            tools_used: vec!["bash".into(), "grep".into()],
            error_count: 1,
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "subagent_progress");
        // Fields serialize as snake_case (Rust field names): enum `rename_all` only applies to the tag, not struct fields
        assert_eq!(json["subagent_id"], "sub-1");
        assert_eq!(json["parent_session_id"], "parent-1");
        assert_eq!(json["child_session_id"], "child-1");
        assert_eq!(json["duration_ms"], 5000);
        assert_eq!(json["turn_count"], 3);
        assert_eq!(json["tool_call_count"], 12);
        assert_eq!(json["tokens_used"], 45_000);
        assert_eq!(json["context_window_tokens"], 256_000);
        assert_eq!(json["context_usage_pct"], 35);
        assert_eq!(json["tools_used"], serde_json::json!(["bash", "grep"]));
        assert_eq!(json["error_count"], 1);
    }

    #[test]
    fn subagent_progress_roundtrips_through_json() {
        let update = SessionUpdate::SubagentProgress {
            subagent_id: "sub-rt".into(),
            parent_session_id: "p".into(),
            child_session_id: "c".into(),
            duration_ms: 100,
            turn_count: 1,
            tool_call_count: 2,
            tokens_used: 1000,
            context_window_tokens: 256_000,
            context_usage_pct: 1,
            tools_used: vec![],
            error_count: 0,
        };
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);
    }

    #[test]
    fn subagent_progress_orders_after_spawned_before_finished() {
        // SubagentProgress must appear between SubagentSpawned and SubagentFinished in the enum definition
        // Clients expect notifications in that order
        let spawned = serde_json::to_value(SessionUpdate::SubagentSpawned {
            background: false,
            worktree_path: None,
            subagent_id: "s".into(),
            parent_session_id: "p".into(),
            spawned_by: None,
            parent_prompt_id: None,
            child_session_id: "c".into(),
            subagent_type: "explore".into(),
            description: "d".into(),
            effective_context_source: None,
            context_normalized: false,
            capability_mode: None,
            persona: None,
            role: None,
            model: None,
            resumed_from: None,
            workflow_run_id: None,
            tool_call_id: None,
        })
        .unwrap();
        let progress = serde_json::to_value(SessionUpdate::SubagentProgress {
            subagent_id: "s".into(),
            parent_session_id: "p".into(),
            child_session_id: "c".into(),
            duration_ms: 100,
            turn_count: 1,
            tool_call_count: 1,
            tokens_used: 100,
            context_window_tokens: 256_000,
            context_usage_pct: 0,
            tools_used: vec![],
            error_count: 0,
        })
        .unwrap();
        let finished = serde_json::to_value(SessionUpdate::SubagentFinished {
            subagent_id: "s".into(),
            child_session_id: "c".into(),
            status: "completed".into(),
            error: None,
            tool_calls: 1,
            turns: 1,
            duration_ms: 200,
            tokens_used: 50_000,
            output: None,
            will_wake: false,
        })
        .unwrap();
        // All three tags are distinct
        assert_eq!(spawned["sessionUpdate"], "subagent_spawned");
        assert_eq!(progress["sessionUpdate"], "subagent_progress");
        assert_eq!(finished["sessionUpdate"], "subagent_finished");
    }

    #[test]
    fn subagent_finished_without_tokens_used_backward_compat() {
        // Old JSONL entries written before the tokens_used field was added must deserialize with tokens_used defaulting to 0
        // modelUsage on older wire is ignored (billing is RecordSubagentUsage only).
        let json = r#"{
            "sessionUpdate": "subagent_finished",
            "subagent_id": "sa-old",
            "child_session_id": "cs-old",
            "status": "completed",
            "tool_calls": 3,
            "turns": 1,
            "duration_ms": 5000,
            "modelUsage": { "m": { "inputTokens": 1 } }
        }"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        match update {
            SessionUpdate::SubagentFinished {
                subagent_id,
                tokens_used,
                output,
                ..
            } => {
                assert_eq!(subagent_id, "sa-old");
                assert_eq!(tokens_used, 0, "missing field must default to 0");
                assert_eq!(output, None);
            }
            other => panic!("expected SubagentFinished, got {other:?}"),
        }
    }

    #[test]
    fn subagent_finished_with_tokens_used_roundtrips() {
        let update = SessionUpdate::SubagentFinished {
            subagent_id: "sa-rt".into(),
            child_session_id: "cs-rt".into(),
            status: "completed".into(),
            error: None,
            tool_calls: 5,
            turns: 2,
            duration_ms: 10_000,
            tokens_used: 75_000,
            output: Some("done".into()),
            will_wake: false,
        };
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);

        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["tokens_used"], 75_000);
    }

    #[test]
    fn unknown_variant_deserializes_from_removed_git_branch_update() {
        let json = r#"{"sessionUpdate": "git_branch_update", "branch": "main"}"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        assert_eq!(update, SessionUpdate::Unknown);
    }

    #[test]
    fn unknown_variant_deserializes_from_arbitrary_future_variant() {
        let json = r#"{"sessionUpdate": "some_future_feature", "data": 42}"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        assert_eq!(update, SessionUpdate::Unknown);
    }

    #[test]
    fn unknown_variant_in_session_notification_envelope() {
        let json = r#"{
            "sessionId": "sess-123",
            "update": {"sessionUpdate": "git_branch_update", "branch": "main"}
        }"#;
        let notification: SessionNotification = serde_json::from_str(json).unwrap();
        assert_eq!(notification.session_id.0.as_ref(), "sess-123");
        assert_eq!(notification.update, SessionUpdate::Unknown);
    }

    #[test]
    fn known_variants_still_deserialize_correctly() {
        // MemoryFlushStarted (unit variant)
        let json = r#"{"sessionUpdate": "memory_flush_started"}"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        assert_eq!(update, SessionUpdate::MemoryFlushStarted);

        // AutoCompactCancelled (strenum reason)
        let json = r#"{"sessionUpdate": "auto_compact_cancelled", "reason": "user_cancelled"}"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        assert_eq!(
            update,
            SessionUpdate::AutoCompactCancelled {
                reason: AutoCompactCancelReason::UserCancelled,
            }
        );

        // AutoCompactFailed (struct variant)
        let json = r#"{"sessionUpdate": "auto_compact_failed", "error": "oom"}"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        assert_eq!(
            update,
            SessionUpdate::AutoCompactFailed {
                error: "oom".into()
            }
        );

        // RetryState (newtype variant)
        let json = r#"{"sessionUpdate": "retry_state", "type": "failed", "error_type": "auth", "message": "bad token"}"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        assert!(matches!(
            update,
            SessionUpdate::RetryState(RetryState::Failed { .. })
        ));
    }

    #[test]
    fn memory_flush_completed_with_path_roundtrips() {
        let update = SessionUpdate::MemoryFlushCompleted {
            result: "written".into(),
            path: Some("/home/user/.fuigo/memory/ws/sessions/log.md".into()),
        };
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);
    }

    #[test]
    fn memory_flush_completed_without_path_backward_compat() {
        // Old format without the path field deserializes with `path: None`
        let json = r#"{"sessionUpdate": "memory_flush_completed", "result": "written"}"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        assert_eq!(
            update,
            SessionUpdate::MemoryFlushCompleted {
                result: "written".into(),
                path: None,
            }
        );
    }

    #[test]
    fn memory_dream_completed_roundtrips() {
        let update = SessionUpdate::MemoryDreamCompleted {
            result: "written (500 chars)".into(),
            path: Some("/home/user/.fuigo/memory/ws/MEMORY.md".into()),
        };
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);
    }

    #[test]
    fn memory_session_saved_roundtrips() {
        let update = SessionUpdate::MemorySessionSaved {
            path: "/home/user/.fuigo/memory/ws/sessions/2026-01-15-fix-auth-abc12345.md".into(),
        };
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);
    }

    /// P195 (U17): the wire shape headless reads (`ext_protocol_tests::headless_redacted_thinking_parses_data`).
    #[test]
    fn redacted_thinking_serializes_snake_case_tag_and_data() {
        let update = SessionUpdate::RedactedThinking {
            data: "opaque-blob".into(),
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "redacted_thinking");
        assert_eq!(json["data"], "opaque-blob");
        let parsed: SessionUpdate = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, update);
    }

    #[test]
    fn unknown_serializes_with_stable_tag() {
        let json = serde_json::to_value(&SessionUpdate::Unknown).unwrap();
        assert_eq!(json["sessionUpdate"], "unknown");
    }

    #[test]
    fn unknown_roundtrips_through_json() {
        let json_str = serde_json::to_string(&SessionUpdate::Unknown).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed, SessionUpdate::Unknown);
    }

    #[test]
    fn memory_files_variant_roundtrips_through_json() {
        let update = SessionUpdate::MemoryFiles {
            files: vec![
                MemoryFileInfo {
                    path: "/home/user/.fuigo/memory/MEMORY.md".into(),
                    source: "global".into(),
                    size_bytes: 1024,
                    modified_epoch_secs: Some(1_700_000_000),
                },
                MemoryFileInfo {
                    path: "/project/.fuigo/memory/MEMORY.md".into(),
                    source: "workspace".into(),
                    size_bytes: 512,
                    modified_epoch_secs: None,
                },
            ],
        };
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);

        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "memory_files");
        assert_eq!(json["files"].as_array().unwrap().len(), 2);
        // Populated timestamp serializes as a plain u64
        assert_eq!(json["files"][0]["modified_epoch_secs"], 1_700_000_000_u64);
        // None is omitted entirely
        assert!(json["files"][1].get("modified_epoch_secs").is_none());
    }

    #[test]
    fn memory_files_empty_list_serializes() {
        let update = SessionUpdate::MemoryFiles { files: vec![] };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "memory_files");
        assert!(json["files"].as_array().unwrap().is_empty());
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);
    }

    #[test]
    fn tool_call_delta_chunk_first_event_serializes_with_id_and_name() {
        // First chunk for a tool: carries id and name, no arguments_delta
        let update = SessionUpdate::ToolCallDeltaChunk {
            tool_call_id: Some("call_abc".into()),
            tool_index: 0,
            name: Some("search_replace".into()),
            arguments_delta: None,
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "tool_call_delta_chunk");
        assert_eq!(json["tool_call_id"], "call_abc");
        assert_eq!(json["tool_index"], 0);
        assert_eq!(json["name"], "search_replace");
        // None fields are skipped (cleaner wire payload, fewer bytes).
        assert!(json.get("arguments_delta").is_none());
    }

    #[test]
    fn tool_call_delta_chunk_subsequent_event_carries_only_arguments_delta() {
        // Later chunks omit id and name; only the JSON fragment travels
        let update = SessionUpdate::ToolCallDeltaChunk {
            tool_call_id: None,
            tool_index: 0,
            name: None,
            arguments_delta: Some("{\"file\":\"src/".into()),
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "tool_call_delta_chunk");
        assert_eq!(json["tool_index"], 0);
        assert_eq!(json["arguments_delta"], "{\"file\":\"src/");
        // Optional fields skipped when None.
        assert!(json.get("tool_call_id").is_none());
        assert!(json.get("name").is_none());
    }

    #[test]
    fn tool_call_delta_chunk_roundtrips_through_json() {
        let cases = vec![
            SessionUpdate::ToolCallDeltaChunk {
                tool_call_id: Some("call_1".into()),
                tool_index: 0,
                name: Some("Bash".into()),
                arguments_delta: None,
            },
            SessionUpdate::ToolCallDeltaChunk {
                tool_call_id: None,
                tool_index: 0,
                name: None,
                arguments_delta: Some("{\"command\":\"ls\"}".into()),
            },
            SessionUpdate::ToolCallDeltaChunk {
                tool_call_id: Some("call_2".into()),
                tool_index: 1,
                name: Some("ReadFile".into()),
                arguments_delta: Some("{\"path\":".into()),
            },
        ];
        for update in cases {
            let s = serde_json::to_string(&update).unwrap();
            let parsed: SessionUpdate = serde_json::from_str(&s).unwrap();
            assert_eq!(update, parsed, "round-trip mismatch for {s}");
        }
    }

    #[test]
    fn tool_call_delta_chunk_unknown_extra_fields_dont_break_deserialization() {
        // Forward-compat: if a future shell adds new optional fields, older deserializers must still accept the message
        let json = r#"{
            "sessionUpdate": "tool_call_delta_chunk",
            "tool_call_id": "call_x",
            "tool_index": 7,
            "name": "future_tool",
            "arguments_delta": "...",
            "future_field": "ignored"
        }"#;
        let update: SessionUpdate = serde_json::from_str(json).expect("parses with extra field");
        match update {
            SessionUpdate::ToolCallDeltaChunk {
                tool_call_id,
                tool_index,
                name,
                arguments_delta,
            } => {
                assert_eq!(tool_call_id.as_deref(), Some("call_x"));
                assert_eq!(tool_index, 7);
                assert_eq!(name.as_deref(), Some("future_tool"));
                assert_eq!(arguments_delta.as_deref(), Some("..."));
            }
            other => panic!("expected ToolCallDeltaChunk, got {other:?}"),
        }
    }

    /// Helper: `GoalUpdated` with all optional fields populated.
    fn make_goal_updated_full() -> SessionUpdate {
        SessionUpdate::GoalUpdated {
            goal_id: "g-1".into(),
            objective: "Build widget".into(),
            status: "active".into(),
            phase: "executing".into(),
            token_budget: Some(100_000),
            tokens_used: 25_000,
            elapsed_ms: 5000,
            total_deliverables: 3,
            completed_deliverables: 1,
            current_deliverable_id: Some(2),
            current_deliverable_title: Some("Core logic".into()),
            current_subagent_role: Some("worker".into()),
            total_worker_rounds: 4,
            total_verify_rounds: 2,
            live_subagent_tokens: Some(10_000),
            live_tokens_by_model: vec![("grok-4".into(), 6_000), ("grok-3".into(), 4_000)],
            live_context_pct: Some(35),
            live_turn_count: Some(3),
            live_tool_call_count: Some(8),
            last_event: Some("worker_completed".into()),
            last_event_detail: Some("Core logic".into()),
            last_event_timestamp: Some("2026-01-01T00:05:00Z".into()),
            token_baseline: 0,
            finished_subagent_tokens: 0,
            deliverables: vec![],
            pause_message: None,
            classifier_runs_attempted: Some(2),
            classifier_max_runs: Some(3),
            last_classifier_verdict: Some(GoalClassifierVerdict::NotAchieved),
            last_classifier_details_path: Some("/tmp/details.md".into()),
            verifying_completion: Some(true),
            planning: Some(true),
        }
    }

    /// Helper: `GoalUpdated` with all optional fields `None` / zeroed.
    fn make_goal_updated_minimal() -> SessionUpdate {
        SessionUpdate::GoalUpdated {
            goal_id: "g-min".into(),
            objective: "Test".into(),
            status: "active".into(),
            phase: "idle".into(),
            token_budget: None,
            tokens_used: 0,
            elapsed_ms: 0,
            total_deliverables: 0,
            completed_deliverables: 0,
            current_deliverable_id: None,
            current_deliverable_title: None,
            current_subagent_role: None,
            total_worker_rounds: 0,
            total_verify_rounds: 0,
            live_subagent_tokens: None,
            live_tokens_by_model: Vec::new(),
            live_context_pct: None,
            live_turn_count: None,
            live_tool_call_count: None,
            last_event: None,
            last_event_detail: None,
            last_event_timestamp: None,
            token_baseline: 0,
            finished_subagent_tokens: 0,
            deliverables: vec![],
            pause_message: None,
            classifier_runs_attempted: None,
            classifier_max_runs: None,
            last_classifier_verdict: None,
            last_classifier_details_path: None,
            verifying_completion: None,
            planning: None,
        }
    }

    #[test]
    fn goal_updated_serializes_snake_case_tag() {
        let update = make_goal_updated_full();
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "goal_updated");
        assert_eq!(json["goal_id"], "g-1");
        assert_eq!(json["status"], "active");
        assert_eq!(json["phase"], "executing");
        assert_eq!(json["token_budget"], 100_000);
        assert_eq!(json["tokens_used"], 25_000);
        assert_eq!(json["total_deliverables"], 3);
        assert_eq!(json["completed_deliverables"], 1);
        assert_eq!(json["current_deliverable_idx"], 2);
        assert_eq!(json["total_worker_rounds"], 4);
        assert_eq!(json["total_verify_rounds"], 2);
        assert_eq!(json["live_subagent_tokens"], 10_000);
        assert_eq!(json["live_tokens_by_model"][0][0], "grok-4");
        assert_eq!(json["live_tokens_by_model"][0][1], 6_000);
        assert_eq!(json["live_context_pct"], 35);
        assert_eq!(json["last_event"], "worker_completed");
        assert_eq!(json["classifier_runs_attempted"], 2);
        assert_eq!(json["classifier_max_runs"], 3);
        assert_eq!(json["last_classifier_verdict"], "not_achieved");
        assert_eq!(json["last_classifier_details_path"], "/tmp/details.md");
        assert_eq!(json["verifying_completion"], true);
        assert_eq!(json["planning"], true);
    }

    #[test]
    fn goal_updated_roundtrips_through_json() {
        let update = make_goal_updated_minimal();
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);

        // Also roundtrip the full variant.
        let full = make_goal_updated_full();
        let json_str = serde_json::to_string(&full).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(full, parsed);
    }

    #[test]
    fn goal_updated_optional_fields_skipped_when_none() {
        let json = serde_json::to_value(make_goal_updated_minimal()).unwrap();
        assert!(json.get("token_budget").is_none());
        assert!(json.get("current_deliverable_idx").is_none());
        assert!(json.get("current_deliverable_title").is_none());
        assert!(json.get("current_subagent_role").is_none());
        assert!(json.get("live_subagent_tokens").is_none());
        assert!(json.get("live_tokens_by_model").is_none());
        assert!(json.get("live_context_pct").is_none());
        assert!(json.get("live_turn_count").is_none());
        assert!(json.get("live_tool_call_count").is_none());
        assert!(json.get("last_event").is_none());
        assert!(json.get("last_event_detail").is_none());
        assert!(json.get("last_event_timestamp").is_none());
        assert!(json.get("classifier_runs_attempted").is_none());
        assert!(json.get("classifier_max_runs").is_none());
        assert!(json.get("last_classifier_verdict").is_none());
        assert!(json.get("last_classifier_details_path").is_none());
        assert!(json.get("verifying_completion").is_none());
        assert!(json.get("planning").is_none());
    }

    #[test]
    fn goal_updated_payload_missing_new_fields_deserializes_to_none() {
        // Wire round-trip: an older shell that predates the classifier / planning fields will omit them all
        // Each must deserialize to `None` so the pager keeps working
        let json = r#"{
            "sessionUpdate": "goal_updated",
            "goal_id": "g-old",
            "objective": "test",
            "status": "active",
            "phase": "idle",
            "tokens_used": 0,
            "elapsed_ms": 0,
            "total_deliverables": 0,
            "completed_deliverables": 0,
            "total_worker_rounds": 0,
            "total_verify_rounds": 0
        }"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        match update {
            SessionUpdate::GoalUpdated {
                classifier_runs_attempted,
                classifier_max_runs,
                last_classifier_verdict,
                last_classifier_details_path,
                verifying_completion,
                planning,
                ..
            } => {
                assert_eq!(classifier_runs_attempted, None);
                assert_eq!(classifier_max_runs, None);
                assert_eq!(last_classifier_verdict, None);
                assert_eq!(last_classifier_details_path, None);
                assert_eq!(verifying_completion, None);
                assert_eq!(planning, None);
            }
            other => panic!("expected GoalUpdated, got {other:?}"),
        }
    }

    #[test]
    fn goal_updated_payload_with_new_fields_round_trips() {
        // Wire round-trip: a payload that carries every classifier field survives serialize then deserialize without mutation
        let update = make_goal_updated_full();
        let json_str = serde_json::to_string(&update).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(update, parsed);

        match parsed {
            SessionUpdate::GoalUpdated {
                classifier_runs_attempted,
                classifier_max_runs,
                last_classifier_verdict,
                last_classifier_details_path,
                verifying_completion,
                planning,
                ..
            } => {
                assert_eq!(classifier_runs_attempted, Some(2));
                assert_eq!(classifier_max_runs, Some(3));
                assert_eq!(
                    last_classifier_verdict,
                    Some(GoalClassifierVerdict::NotAchieved)
                );
                assert_eq!(
                    last_classifier_details_path.as_deref(),
                    Some("/tmp/details.md")
                );
                assert_eq!(verifying_completion, Some(true));
                assert_eq!(planning, Some(true));
            }
            other => panic!("expected GoalUpdated, got {other:?}"),
        }
    }

    #[test]
    fn goal_updated_backward_compat_without_optional_fields() {
        let json = r#"{
            "sessionUpdate": "goal_updated",
            "goal_id": "g-bc",
            "objective": "test",
            "status": "active",
            "phase": "idle",
            "tokens_used": 0,
            "elapsed_ms": 0,
            "total_deliverables": 0,
            "completed_deliverables": 0,
            "total_worker_rounds": 0,
            "total_verify_rounds": 0
        }"#;
        let update: SessionUpdate = serde_json::from_str(json).unwrap();
        match update {
            SessionUpdate::GoalUpdated {
                goal_id,
                token_budget,
                current_deliverable_id,
                live_subagent_tokens,
                last_event,
                ..
            } => {
                assert_eq!(goal_id, "g-bc");
                assert_eq!(token_budget, None);
                assert_eq!(current_deliverable_id, None);
                assert_eq!(live_subagent_tokens, None);
                assert_eq!(last_event, None);
            }
            other => panic!("expected GoalUpdated, got {other:?}"),
        }
    }

    // ── ModelChanged (leader-mode multi-client model switch fan-out) ──

    /// Pins the exact `ModelChanged` JSON, since the pager and any third-party clients consume this on the wire.
    /// - `sessionUpdate` tag is the snake_case variant name.
    /// - Field names use Rust snake_case (struct fields are not subject to `rename_all`; that only renames the tag).
    /// - `reasoning_effort` is omitted entirely when `None`.
    ///   The wire stays smaller, and absence stays distinguishable from an explicit user clear, if that ever becomes a real distinction.
    #[test]
    fn model_changed_serializes_snake_case_with_optional_effort() {
        let with_effort =
            SessionUpdate::model_changed("grok-4", Some("high".into()), Some(500_000));
        let json = serde_json::to_value(&with_effort).unwrap();
        assert_eq!(json["sessionUpdate"], "model_changed");
        assert_eq!(json["model_id"], "grok-4");
        assert_eq!(json["reasoning_effort"], "high");
        assert_eq!(json["context_window_selection"], 500_000);

        let without_effort = SessionUpdate::model_changed("grok-3", None, None);
        let json = serde_json::to_value(&without_effort).unwrap();
        assert_eq!(json["sessionUpdate"], "model_changed");
        assert_eq!(json["model_id"], "grok-3");
        assert!(
            json.get("reasoning_effort").is_none(),
            "reasoning_effort: None must be skipped on the wire so old pagers \
             and third-party ACP clients see a smaller, no-extra-keys payload"
        );
        assert!(json.get("context_window_selection").is_none());
    }

    /// A payload from an agent that predates the field still parses; the selection is `None`.
    #[test]
    fn model_changed_without_context_window_selection_still_parses() {
        let parsed: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "model_changed",
            "model_id": "m",
        }))
        .unwrap();
        assert_eq!(parsed, SessionUpdate::model_changed("m", None, None));
    }

    /// The route rides along when the engine names one, and an older client's JSON (no field) still parses.
    #[test]
    fn model_changed_carries_the_route_and_stays_compatible_without_it() {
        let with = SessionUpdate::model_changed("grok-4.7", None, None)
            .with_route(Some("Grok subscription".into()));
        let json = serde_json::to_value(&with).unwrap();
        assert_eq!(json["route"], "Grok subscription");
        assert_eq!(serde_json::from_value::<SessionUpdate>(json).unwrap(), with);
        let without =
            serde_json::to_value(SessionUpdate::model_changed("grok-4.7", None, None)).unwrap();
        assert!(
            without.get("route").is_none(),
            "an unset route is not serialised: {without}"
        );
        let old: SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "model_changed",
            "model_id": "m",
        }))
        .unwrap();
        assert!(matches!(
            old,
            SessionUpdate::ModelChanged { route: None, .. }
        ));
    }

    /// `ModelChanged` round-trips through JSON: a follower client deserializes the exact same value the agent serialized.
    /// Pins the field order / case so an accidental rename doesn't silently degrade to `Unknown`.
    /// The `#[serde(other)]` catch-all would swallow that on the pager side and break multi-client model sync without any test failing.
    #[test]
    fn model_changed_roundtrips_through_json() {
        let original = SessionUpdate::model_changed("grok-4", Some("medium".into()), Some(400_000));
        let json_str = serde_json::to_string(&original).unwrap();
        let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
        assert_eq!(original, parsed);
    }

    /// Wraps `ModelChanged` in the full `SessionNotification` envelope and checks the keys the leader's session-scoped fan-out matches on.
    /// Those are the top-level `sessionId` (camelCase from the envelope's `rename_all`) and the nested `update.sessionUpdate == "model_changed"`.
    /// Without the top-level `sessionId`, the leader's `extract_session_id` returns `None`.
    /// The notification then falls through to the last-active-client fallback instead of broadcasting, silently breaking multi-client sync.
    #[test]
    fn model_changed_envelope_carries_session_id_at_top_level() {
        let notif = SessionNotification {
            session_id: acp::SessionId::new("sess-abc"),
            update: SessionUpdate::model_changed("grok-4", None, None),
            meta: None,
        };
        let json = serde_json::to_value(&notif).unwrap();
        assert_eq!(json["sessionId"], "sess-abc");
        assert_eq!(json["update"]["sessionUpdate"], "model_changed");
        assert_eq!(json["update"]["model_id"], "grok-4");
    }

    // ── TurnCompleted (durable, replayable turn-end signal) ──

    #[test]
    fn turn_completed_serializes_snake_case_tag_and_fields() {
        // Mirrors the SubagentProgress convention: `rename_all = "snake_case"` only renames the tag
        // Struct fields keep their Rust snake_case names on the wire
        let update = SessionUpdate::TurnCompleted {
            prompt_id: "p-1".into(),
            stop_reason: "end_turn".into(),
            agent_result: Some("done".into()),
            error_kind: Some("max_tokens_truncation".into()),
            usage: None,
            elapsed_ms: None,
            verdicts: None,
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "turn_completed");
        assert_eq!(json["prompt_id"], "p-1");
        assert_eq!(json["stop_reason"], "end_turn");
        assert_eq!(json["agent_result"], "done");
        assert_eq!(json["error_kind"], "max_tokens_truncation");
    }

    #[test]
    fn turn_completed_optional_fields_skipped_when_none() {
        let update = SessionUpdate::TurnCompleted {
            prompt_id: "p-2".into(),
            stop_reason: "cancelled".into(),
            agent_result: None,
            error_kind: None,
            usage: None,
            elapsed_ms: None,
            verdicts: None,
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["sessionUpdate"], "turn_completed");
        assert!(json.get("agent_result").is_none());
        assert!(json.get("error_kind").is_none());
        assert!(json.get("elapsed_ms").is_none());
    }

    #[test]
    fn turn_completed_roundtrips_through_json() {
        for update in [
            SessionUpdate::TurnCompleted {
                prompt_id: "p-rt".into(),
                stop_reason: "end_turn".into(),
                agent_result: Some("result text".into()),
                error_kind: Some("max_tokens_truncation".into()),
                usage: None,
                elapsed_ms: Some(1234),
                verdicts: None,
            },
            SessionUpdate::TurnCompleted {
                prompt_id: "p-min".into(),
                stop_reason: "error".into(),
                agent_result: None,
                error_kind: None,
                usage: None,
                elapsed_ms: None,
                verdicts: None,
            },
        ] {
            let json_str = serde_json::to_string(&update).unwrap();
            let parsed: SessionUpdate = serde_json::from_str(&json_str).unwrap();
            assert_eq!(update, parsed);
        }
    }

    #[test]
    fn turn_completed_old_json_without_elapsed_ms_deserializes_none() {
        let json =
            r#"{"sessionUpdate":"turn_completed","prompt_id":"p-old","stop_reason":"end_turn"}"#;
        let parsed: SessionUpdate = serde_json::from_str(json).unwrap();
        assert_eq!(
            parsed,
            SessionUpdate::TurnCompleted {
                prompt_id: "p-old".into(),
                stop_reason: "end_turn".into(),
                agent_result: None,
                error_kind: None,
                usage: None,
                elapsed_ms: None,
                verdicts: None,
            }
        );
    }

    #[test]
    fn turn_completed_elapsed_ms_some_roundtrips() {
        let update = SessionUpdate::TurnCompleted {
            prompt_id: "p-ms".into(),
            stop_reason: "end_turn".into(),
            agent_result: None,
            error_kind: None,
            usage: None,
            elapsed_ms: Some(1234),
            verdicts: None,
        };
        let json = serde_json::to_value(&update).unwrap();
        assert_eq!(json["elapsed_ms"], 1234);
        let parsed: SessionUpdate = serde_json::from_value(json).unwrap();
        assert_eq!(update, parsed);
    }

    #[test]
    fn project_result_hides_costs_when_partial_or_incomplete() {
        let mut model_usage = indexmap::IndexMap::new();
        model_usage.insert(
            "m".into(),
            PromptUsageModel {
                input_tokens: 100,
                cached_read_tokens: 40,
                output_tokens: 10,
                total_tokens: 110,
                model_calls: 4,
                cost_usd_ticks: Some(1_000_000_000),
                ..Default::default()
            },
        );
        let partial = PromptUsage {
            totals: PromptUsageModel {
                input_tokens: 100,
                cached_read_tokens: 40,
                output_tokens: 10,
                total_tokens: 110,
                model_calls: 5,
                cost_usd_ticks: Some(1_000_000_000),
                cost_is_partial: true,
                cost_missing_calls: 1,
                ..Default::default()
            },
            model_usage: model_usage.clone(),
            num_turns: 2,
            usage_is_incomplete: false,
            cut_calls: None,
        };
        let mut result = serde_json::json!({});
        project_result_usage(&mut result, &partial);
        assert_eq!(result["usage"]["input_tokens"], 60);
        assert!(result.get("total_cost_usd").is_none());
        assert!(result.get("total_cost_usd_ticks").is_none());
        assert_eq!(result["cost_is_partial"], true);
        assert!(result["modelUsage"]["m"].get("costUSD").is_none());

        let mut incomplete = PromptUsage {
            totals: PromptUsageModel {
                input_tokens: 50,
                output_tokens: 5,
                total_tokens: 55,
                model_calls: 1,
                cost_usd_ticks: Some(5_000_000_000),
                ..Default::default()
            },
            model_usage,
            num_turns: 1,
            usage_is_incomplete: true,
            cut_calls: None,
        };
        incomplete.scrub_untrustworthy_costs();
        assert!(incomplete.totals.cost_usd_ticks.is_none());
        let mut result = serde_json::json!({});
        project_result_usage(&mut result, &incomplete);
        assert_eq!(result["usage_is_incomplete"], true);
        assert!(result.get("total_cost_usd").is_none());
        assert!(result.get("total_cost_usd_ticks").is_none());
        assert!(result["modelUsage"]["m"].get("costUSD").is_none());
    }

    #[test]
    fn project_result_incomplete_empty_omits_zero_usage() {
        let usage = PromptUsage::project_from_ledger(None, true).unwrap();
        let mut result = serde_json::json!({});
        project_result_usage(&mut result, &usage);
        assert_eq!(result["usage_is_incomplete"], true);
        assert!(result.get("usage").is_none());
        assert!(result.get("num_turns").is_none());
        assert!(result.get("total_cost_usd").is_none());
    }

    #[test]
    fn headless_output_leaves_cut_calls_out() {
        let mut ledger = fuigo_chat_state::UsageLedger::default();
        ledger.record_cut_call("m", None);
        let usage = PromptUsage::project_from_ledger(Some(&ledger), false).unwrap();
        let mut result = serde_json::json!({"ok": true});
        attach_result_usage_fail_closed(&mut result, &serde_json::to_value(usage).unwrap());
        assert_eq!(result, serde_json::json!({"ok": true}));
    }

    #[test]
    fn attach_result_usage_fail_closed_on_parse_error() {
        let mut result = serde_json::json!({"ok": true});
        attach_result_usage_fail_closed(&mut result, &serde_json::json!("not-an-object"));
        assert_eq!(result["usage_is_incomplete"], true);
        assert!(result.get("usage").is_none());
        assert_eq!(result["ok"], true);
    }

    #[test]
    fn partial_cost_is_wanted_only_with_boolean_true() {
        for (value, wanted) in [
            (serde_json::json!(true), true),
            (serde_json::json!(false), false),
            (serde_json::json!("true"), false),
            (serde_json::json!(1), false),
            (serde_json::Value::Null, false),
        ] {
            let meta = serde_json::json!({ PARTIAL_COST_CAPABILITY: value });
            assert_eq!(partial_cost_wanted(meta.as_object()), wanted, "{meta}");
        }
        assert!(!partial_cost_wanted(None));
        assert!(!partial_cost_wanted(serde_json::json!({}).as_object()));
    }

    #[test]
    fn each_place_that_carries_usage_is_fitted_to_its_client() {
        let mut ledger = fuigo_chat_state::UsageLedger::default();
        ledger.record_cut_call("m", None);
        let only_cut = PromptUsage::project_from_ledger(Some(&ledger), false).unwrap();
        let session = PromptUsage::from(&ledger);
        assert_eq!(only_cut.clone().into_stored(), None);
        assert_eq!(session.clone().into_stored(), Some(PromptUsage::default()));
        for line in [
            serde_json::json!({"id": 1, "result": {"_meta": {"usage": only_cut, "x": 1}}}),
            serde_json::json!({"id": 1, "error": {"data": {"promptUsage": only_cut, "x": 1}}}),
            serde_json::json!({"params": {"update": {"usage": only_cut, "x": 1}}}),
            serde_json::json!({"params": {"params": {"update": {"usage": only_cut, "x": 1}}}}),
        ] {
            let old = fit_partial_cost(&line.to_string(), false).unwrap();
            assert!(!old.contains("sage\""), "{old}");
            assert!(old.contains("\"x\":1"), "{old}");
            let new = fit_partial_cost(&line.to_string(), true).unwrap();
            assert!(new.contains("\"usageIsIncomplete\":true"), "{new}");
            assert!(new.contains("\"costIsPartial\":true"), "{new}");
            assert!(!new.contains("costUsdTicks"), "{new}");
            assert!(!new.contains("cutCalls"), "{new}");
        }
        // Session totals are always an object
        let line = serde_json::json!({"id": 1, "result": {"usage": session}}).to_string();
        let old: serde_json::Value =
            serde_json::from_str(&fit_partial_cost(&line, false).unwrap()).unwrap();
        assert_eq!(
            old["result"]["usage"],
            serde_json::to_value(PromptUsage::default()).unwrap()
        );
        // Text that quotes the key is left alone
        let quoted = serde_json::json!({"params": {"text": "\"fuigo/cutCalls\":"}}).to_string();
        assert_eq!(fit_partial_cost(&quoted, false), None);
    }

    #[test]
    fn a_cut_call_does_not_restore_a_cost_hidden_for_another_reason() {
        let mut ledger = fuigo_chat_state::UsageLedger::default();
        let reported = fuigo_sampling_types::AttemptAccounting {
            cost_usd_ticks: Some(7),
            ..Default::default()
        };
        ledger.record_cut_call("m", Some(&reported));
        let cost = |ledger: &fuigo_chat_state::UsageLedger, incomplete| {
            let usage = PromptUsage::project_from_ledger(Some(ledger), incomplete).unwrap();
            usage.cut_calls.unwrap().usage.totals.cost_usd_ticks
        };
        assert_eq!(cost(&ledger, false), Some(7));
        assert_eq!(cost(&ledger, true), None);
        ledger.mark_incomplete();
        assert_eq!(cost(&ledger, false), None);
    }

    #[test]
    fn cost_missing_calls_not_on_acp_wire() {
        let model = PromptUsageModel {
            input_tokens: 1,
            cost_missing_calls: 3,
            cost_is_partial: true,
            ..Default::default()
        };
        let v = serde_json::to_value(&model).unwrap();
        assert!(v.get("costMissingCalls").is_none());
        assert_eq!(v["costIsPartial"], true);
    }

    #[test]
    fn scrub_untrustworthy_costs_clears_ticks_when_partial() {
        let mut usage = PromptUsage {
            totals: PromptUsageModel {
                input_tokens: 10,
                output_tokens: 1,
                total_tokens: 11,
                cost_usd_ticks: Some(100),
                cost_is_partial: true,
                cost_missing_calls: 1,
                ..Default::default()
            },
            model_usage: Default::default(),
            num_turns: 1,
            usage_is_incomplete: false,
            cut_calls: None,
        };
        usage.scrub_untrustworthy_costs();
        assert!(usage.totals.cost_usd_ticks.is_none());
        assert!(usage.totals.cost_is_partial);
    }

    #[test]
    fn project_result_token_identity_uncached_plus_cache_plus_output() {
        let mut model_usage = indexmap::IndexMap::new();
        model_usage.insert(
            "m".into(),
            PromptUsageModel {
                input_tokens: 100,
                cached_read_tokens: 40,
                output_tokens: 10,
                total_tokens: 110,
                model_calls: 1,
                cost_usd_ticks: Some(2_000_000_000),
                ..Default::default()
            },
        );
        let usage = PromptUsage {
            totals: PromptUsageModel {
                input_tokens: 100,
                cached_read_tokens: 40,
                output_tokens: 10,
                total_tokens: 110,
                model_calls: 1,
                cost_usd_ticks: Some(2_000_000_000),
                ..Default::default()
            },
            model_usage,
            num_turns: 1,
            usage_is_incomplete: false,
            cut_calls: None,
        };
        let mut result = serde_json::json!({});
        project_result_usage(&mut result, &usage);
        let uncached = result["usage"]["input_tokens"].as_u64().unwrap();
        let cache = result["usage"]["cache_read_input_tokens"].as_u64().unwrap();
        let output = result["usage"]["output_tokens"].as_u64().unwrap();
        let total = result["usage"]["total_tokens"].as_u64().unwrap();
        assert_eq!(uncached, 60);
        assert_eq!(cache, 40);
        assert_eq!(output, 10);
        assert_eq!(total, uncached + cache + output);
        // ACP serde keeps full input_tokens; headless identity differs.
        let acp = serde_json::to_value(&usage).unwrap();
        assert_eq!(acp["inputTokens"], 100);
        assert_eq!(acp["cachedReadTokens"], 40);
        assert_ne!(acp["inputTokens"], result["usage"]["input_tokens"]);
        assert_eq!(result["modelUsage"]["m"]["inputTokens"], 60);
        assert_eq!(result["modelUsage"]["m"]["cacheReadInputTokens"], 40);
        assert_eq!(result["total_cost_usd"], 0.2);
        // Exact ticks accompany the float for tick-exact reconciliation.
        assert_eq!(result["total_cost_usd_ticks"], 2_000_000_000_i64);
    }

    #[test]
    fn turn_completed_missing_required_fields_fail_to_deserialize() {
        let missing_prompt_id = r#"{"sessionUpdate": "turn_completed", "stop_reason": "end_turn"}"#;
        assert!(serde_json::from_str::<SessionUpdate>(missing_prompt_id).is_err());
        let missing_stop_reason = r#"{"sessionUpdate": "turn_completed", "prompt_id": "p-1"}"#;
        assert!(serde_json::from_str::<SessionUpdate>(missing_stop_reason).is_err());
    }

    // ===== RelaySyncStatus wire contract =====

    /// Connected with a configured origin: `share_url` is on the wire exactly as before.
    /// (`rename_all = "camelCase"` on the enum renames the variants only; the field has always
    /// been `share_url` on the wire.)
    #[test]
    fn relay_sync_connected_with_share_url_serializes_it() {
        let status = RelaySyncStatus::Connected {
            share_url: Some("https://share.example.test/build/s1".into()),
        };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "status": "connected",
                "share_url": "https://share.example.test/build/s1"
            })
        );
        let back: RelaySyncStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, status);
    }

    /// Connected with no origin configured: the field is absent, not `null` and not an invented host.
    /// A client that never read `shareUrl` sees the same `{"status":"connected"}` it always did.
    #[test]
    fn relay_sync_connected_without_share_url_omits_the_field() {
        let status = RelaySyncStatus::Connected { share_url: None };
        let json = serde_json::to_value(&status).unwrap();
        assert_eq!(json, serde_json::json!({ "status": "connected" }));
        assert!(!json.to_string().contains("grok.com"));
        let back: RelaySyncStatus = serde_json::from_value(json).unwrap();
        assert_eq!(back, status);
    }

    /// The pre-1.0.20 wire shape (always a string) still deserializes, so an older peer's
    /// notification is not rejected by a newer client and vice versa.
    #[test]
    fn relay_sync_connected_accepts_legacy_string_share_url() {
        let back: RelaySyncStatus = serde_json::from_str(
            r#"{"status":"connected","share_url":"https://share.example.test/build/s1"}"#,
        )
        .unwrap();
        assert_eq!(
            back,
            RelaySyncStatus::Connected {
                share_url: Some("https://share.example.test/build/s1".into())
            }
        );
    }
}

#[allow(
    clippy::disallowed_methods,
    reason = "test code: fixtures create, corrupt and remove files in test-owned temp dirs or a test FUIGO_HOME; no product session writer runs there"
)]
#[cfg(test)]
mod contained_checkpoint_path_tests {
    use super::contained_checkpoint_path;
    use std::path::Path;

    #[test]
    fn only_the_exact_compaction_path_form_is_followed() {
        let dir = Path::new("/s/dir");
        assert_eq!(
            contained_checkpoint_path(dir, "compaction_checkpoints/ab-12_X.json"),
            dir.join("compaction_checkpoints/ab-12_X.json")
        );
        for bad in [
            "../../etc/passwd",
            "/etc/passwd",
            "compaction_checkpoints/../../x.json",
            "compaction_checkpoints/a/b.json",
            "compaction_checkpoints/.json",
            "compaction_checkpoints/a.b.json",
            "x.json",
            "",
        ] {
            let p = contained_checkpoint_path(dir, bad);
            assert_eq!(
                p,
                dir.join("compaction_checkpoints/.rejected"),
                "{bad:?} escaped: {p:?}"
            );
        }
    }

    /// P146 (S17): a checkpoint is read only when it is a regular file in the real `compaction_checkpoints` directory.
    /// A symlink there (to a file outside the session) reads as missing, and so does a symlinked directory; a marker
    /// refused as text never reaches the file system, even when `.rejected` itself is a planted symlink.
    #[cfg(unix)]
    #[test]
    fn a_checkpoint_read_never_follows_a_symlink() {
        use super::read_contained_checkpoint;
        let outside = tempfile::tempdir().unwrap();
        let secret = outside.path().join("sentinel.json");
        std::fs::write(&secret, b"OUTSIDE").unwrap();
        let session = tempfile::tempdir().unwrap();
        let dir = session.path().join("compaction_checkpoints");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("good.json"), b"INSIDE").unwrap();
        assert_eq!(
            read_contained_checkpoint(session.path(), "compaction_checkpoints/good.json").unwrap(),
            b"INSIDE"
        );

        std::os::unix::fs::symlink(&secret, dir.join("linked.json")).unwrap();
        std::os::unix::fs::symlink(&secret, dir.join(".rejected")).unwrap();
        for marker in [
            "compaction_checkpoints/linked.json",
            "../outside.json",
            "compaction_checkpoints/missing.json",
        ] {
            let error = read_contained_checkpoint(session.path(), marker).expect_err(marker);
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::NotFound,
                "{marker}: {error}"
            );
        }

        // A symlinked directory: the name inside it is a regular file, but outside the session.
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir(other.path().join("x")).unwrap();
        std::fs::write(other.path().join("x/good.json"), b"OUTSIDE").unwrap();
        let session2 = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(
            other.path().join("x"),
            session2.path().join("compaction_checkpoints"),
        )
        .unwrap();
        let error = read_contained_checkpoint(session2.path(), "compaction_checkpoints/good.json")
            .expect_err("dir link");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");

        // A FIFO with no writer: refused at once instead of blocking the read (the open does not wait for a writer).
        let fifo = std::ffi::CString::new(dir.join("fifo.json").to_str().unwrap()).unwrap();
        // SAFETY: mkfifo(3) on a NUL-terminated path.
        assert_eq!(
            unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) },
            0,
            "make the fifo"
        );
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let session_path = session.path().to_path_buf();
        std::thread::spawn(move || {
            let _ = done_tx.send(read_contained_checkpoint(
                &session_path,
                "compaction_checkpoints/fifo.json",
            ));
        });
        let outcome = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a FIFO must not block the read");
        let error = outcome.expect_err("a FIFO is not a checkpoint");
        assert_eq!(error.kind(), std::io::ErrorKind::NotFound, "{error}");
    }
}
