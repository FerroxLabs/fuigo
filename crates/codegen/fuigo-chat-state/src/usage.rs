//! Per-prompt and per-session billing ledgers (not serialized).
//!
//! `total_tokens()` is input + output: Responses wire `total` is live context
//! length. Compaction and other side calls never call `record_main_loop_call`.
//!
//! # Completeness ownership
//!
//! Wire incomplete is the OR of these stores (each has a distinct role):
//!
//! - **`UsageLedger.incomplete`** — durable on the bill snapshot. Set by nested
//!   subagent incomplete fold, drain timeout, true apply-miss, and
//!   `mark_usage_incomplete`. Monotonic for a ledger instance.
//! - **Sticky (`subagent_usage_not_applied` on the coordinator)** — pin-scoped
//!   **report** signal (session-only attribution or apply-miss report). Not a
//!   second token sink; does not stain ledgers by itself.
//! - **Foreground live IDs** — fold may still land; freeze drains ≤120s or fails
//!   closed. Cancel skips multi-second drain (actor-loop safety).
//! - **Background live** — never waits; prompt report incomplete immediately;
//!   spend still folds into the session ledger at completion (no session-ledger
//!   incomplete).
//!
//! Freeze and cancel share one outcome policy: ledger marks only on fail-closed;
//! sticky and background_live are report-level only.
//!
//! A cut model call (it was sent, not refused, and ended without a usage report,
//! or its reply was not accepted) is kept apart in [`UsageTotals::cut`]: it does not set `incomplete`, because
//! only clients that ask for it are told (`fuigo/partialCost`).
//!
//! Projection (`PromptUsage`) never invents tokens; it only ORs completeness
//! and scrubs costs when partial or incomplete.

use fuigo_sampling_types::{AttemptAccounting, TokenUsage};
use indexmap::IndexMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_read_tokens: u64,
    pub cache_creation_tokens: u64,
    pub reasoning_tokens: u64,
    pub model_calls: u64,
    pub api_duration_ms: u64,
    /// USD ticks (1e10 per USD). Absent when no call reported cost.
    pub cost_usd_ticks: Option<i64>,
    pub cost_missing_calls: u64,
    /// Set once a model call was cut. Holds what cut calls reported that the fields above leave out.
    pub cut: Option<Box<UsageTotals>>,
}

impl UsageTotals {
    pub(crate) fn from_call(
        usage: &TokenUsage,
        api_duration_ms: Option<u64>,
        cost_usd_ticks: Option<i64>,
    ) -> Self {
        let cost_usd_ticks = fuigo_sampling_types::reported_cost_ticks(cost_usd_ticks);
        Self {
            input_tokens: u64::from(usage.prompt_tokens),
            output_tokens: u64::from(usage.completion_tokens),
            cached_read_tokens: u64::from(usage.cached_prompt_tokens),
            cache_creation_tokens: u64::from(usage.cache_creation_prompt_tokens),
            reasoning_tokens: u64::from(usage.reasoning_tokens),
            model_calls: 1,
            api_duration_ms: api_duration_ms.unwrap_or(0),
            cost_usd_ticks,
            cost_missing_calls: u64::from(cost_usd_ticks.is_none()),
            cut: None,
        }
    }

    pub(crate) fn from_accounting(
        accounting: &AttemptAccounting,
        api_duration_ms: Option<u64>,
    ) -> Self {
        let usage = accounting.usage.clone().unwrap_or_default();
        let mut totals = Self::from_call(&usage, api_duration_ms, accounting.cost_usd_ticks);
        totals.cost_missing_calls = totals.cost_missing_calls.max(accounting.cost_missing_calls);
        totals
    }

    /// Whether nothing but cut calls was recorded here.
    pub fn is_only_cut(&self) -> bool {
        self.cut.is_some()
            && *self
                == Self {
                    cut: self.cut.clone(),
                    ..Self::default()
                }
    }

    /// These totals with the known usage of cut calls added.
    pub fn with_cut(&self) -> Self {
        let mut totals = self.clone();
        if let Some(cut) = totals.cut.take() {
            totals.fold_totals(&cut);
        }
        totals
    }

    pub fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }

    pub fn cost_is_partial(&self) -> bool {
        self.cost_usd_ticks.is_some() && self.cost_missing_calls > 0
    }

    fn fold_totals(&mut self, other: &UsageTotals) {
        let Self {
            input_tokens,
            output_tokens,
            cached_read_tokens,
            cache_creation_tokens,
            reasoning_tokens,
            model_calls,
            api_duration_ms,
            cost_usd_ticks,
            cost_missing_calls,
            cut,
        } = other;
        self.input_tokens = self.input_tokens.saturating_add(*input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(*output_tokens);
        self.cached_read_tokens = self.cached_read_tokens.saturating_add(*cached_read_tokens);
        self.cache_creation_tokens = self
            .cache_creation_tokens
            .saturating_add(*cache_creation_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(*reasoning_tokens);
        self.model_calls = self.model_calls.saturating_add(*model_calls);
        self.api_duration_ms = self.api_duration_ms.saturating_add(*api_duration_ms);
        self.cost_missing_calls = self.cost_missing_calls.saturating_add(*cost_missing_calls);
        self.cost_usd_ticks = merge_cost_ticks(self.cost_usd_ticks, *cost_usd_ticks);
        if let Some(cut) = cut {
            self.cut.get_or_insert_default().fold_totals(cut);
        }
    }
}

fn merge_cost_ticks(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UsageLedger {
    pub totals: UsageTotals,
    pub by_model: IndexMap<String, UsageTotals>,
    /// Main-agent loop rounds for `num_turns` (subagents excluded).
    pub main_loop_model_calls: u64,
    /// Bill may under-count (drain timeout, nested subagent incomplete, apply failure).
    pub incomplete: bool,
}

impl UsageLedger {
    /// Fold one main-agent-loop model call. This is the only writer of
    /// `main_loop_model_calls` (the wire `numTurns`); side calls such as
    /// compaction must not use it.
    pub fn record_main_loop_call(
        &mut self,
        model_id: &str,
        usage: &TokenUsage,
        api_duration_ms: Option<u64>,
        cost_usd_ticks: Option<i64>,
    ) {
        let call = UsageTotals::from_call(usage, api_duration_ms, cost_usd_ticks);
        self.record_billed_main_loop_call(model_id, &call);
    }

    pub(crate) fn record_billed_main_loop_call(&mut self, model_id: &str, call: &UsageTotals) {
        self.main_loop_model_calls = self.main_loop_model_calls.saturating_add(1);
        self.fold_entry(model_id, call);
    }

    pub fn record_side_call(
        &mut self,
        model_id: &str,
        usage: &TokenUsage,
        api_duration_ms: u64,
        cost_usd_ticks: Option<i64>,
    ) {
        self.fold_entry(
            model_id,
            &UsageTotals::from_call(usage, Some(api_duration_ms), cost_usd_ticks),
        );
    }

    /// Record one cut main-loop call. `unrecorded` is what it reported, or `None` when that is already in the totals
    /// (a cut attempt whose retry succeeded).
    pub fn record_cut_call(&mut self, model_id: &str, unrecorded: Option<&AttemptAccounting>) {
        let cut = unrecorded.map_or_else(UsageTotals::default, |known| {
            UsageTotals::from_accounting(known, None)
        });
        self.fold_entry(
            model_id,
            &UsageTotals {
                cut: Some(Box::new(cut)),
                ..Default::default()
            },
        );
    }

    /// Whether nothing but cut calls was recorded in this ledger.
    pub fn is_only_cut(&self) -> bool {
        !self.incomplete && self.totals.is_only_cut()
    }

    /// Fold subagent usage without incrementing `main_loop_model_calls`.
    pub fn record_subagent(&mut self, by_model: &[(String, UsageTotals)], incomplete: bool) {
        for (model_id, totals) in by_model {
            self.fold_entry(model_id, totals);
        }
        if incomplete {
            self.incomplete = true;
        }
    }

    pub fn mark_incomplete(&mut self) {
        self.incomplete = true;
    }

    fn fold_entry(&mut self, model_id: &str, totals: &UsageTotals) {
        self.totals.fold_totals(totals);
        // A row opened by a cut call moves behind the others when its first finished call arrives: rows keep the order
        // of finished calls.
        if !totals.is_only_cut()
            && let Some(row) = self.by_model.get(model_id)
            && row.is_only_cut()
        {
            let row = self.by_model.shift_remove(model_id).unwrap_or_default();
            self.by_model.insert(model_id.to_owned(), row);
        }
        self.by_model
            .entry(model_id.to_owned())
            .or_default()
            .fold_totals(totals);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tu(prompt: u32, completion: u32) -> TokenUsage {
        TokenUsage {
            prompt_tokens: prompt,
            completion_tokens: completion,
            total_tokens: 999_999,
            reasoning_tokens: 0,
            cached_prompt_tokens: 0,
            cache_creation_prompt_tokens: 0,
        }
    }

    #[test]
    fn ledger_sums_partial_subagent_and_zero_cost() {
        let mut ledger = UsageLedger::default();
        ledger.record_main_loop_call("m", &tu(1, 1), None, Some(0));
        assert_eq!(ledger.totals.cost_usd_ticks, None);
        assert_eq!(ledger.totals.cost_missing_calls, 1);

        ledger.record_main_loop_call("a", &tu(100, 10), Some(100), None);
        ledger.record_main_loop_call("a", &tu(50, 5), Some(50), Some(70));
        assert_eq!(ledger.totals.cost_usd_ticks, Some(70));
        assert!(ledger.totals.cost_is_partial());
        assert_eq!(ledger.main_loop_model_calls, 3);

        ledger.record_subagent(
            &[(
                "b".into(),
                UsageTotals {
                    input_tokens: 5,
                    model_calls: 1,
                    ..Default::default()
                },
            )],
            false,
        );
        assert_eq!(ledger.by_model["b"].input_tokens, 5);
        assert_eq!(ledger.main_loop_model_calls, 3);
        assert_eq!(ledger.totals.model_calls, 4);
        assert!(!ledger.incomplete);

        ledger.record_subagent(&[], true);
        assert!(ledger.incomplete);
    }

    #[test]
    fn cut_calls_stay_apart_and_keep_the_row_order() {
        let mut ledger = UsageLedger::default();
        ledger.record_cut_call(
            "a",
            Some(&AttemptAccounting {
                usage: Some(tu(7, 3)),
                cost_usd_ticks: Some(5),
                unknown_liability: true,
                ..Default::default()
            }),
        );
        assert!(ledger.is_only_cut());
        assert!(!ledger.incomplete);
        ledger.record_main_loop_call("b", &tu(100, 10), None, Some(70));
        ledger.record_main_loop_call("a", &tu(1, 1), None, Some(30));
        assert!(!ledger.is_only_cut());
        assert_eq!(ledger.by_model.keys().collect::<Vec<_>>(), ["b", "a"]);
        assert_eq!(ledger.totals.input_tokens, 101);
        assert_eq!(ledger.totals.cost_usd_ticks, Some(100));
        let known = ledger.totals.with_cut();
        assert_eq!((known.input_tokens, known.output_tokens), (108, 14));
        assert_eq!(known.cost_usd_ticks, Some(105));

        // A child's cut call reaches the parent through its rows.
        let mut parent = UsageLedger::default();
        parent.record_subagent(&ledger.by_model.into_iter().collect::<Vec<_>>(), false);
        assert_eq!(parent.totals.with_cut().cost_usd_ticks, Some(105));
        assert!(parent.totals.cut.is_some());
    }
}
