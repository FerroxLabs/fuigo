use crate::session::AutoCompactThreshold;

/// Default auto-compact threshold (% of context window) when no source sets it.
pub const DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT: u8 = 85;
/// Default threshold for a model whose effective window is at least [`LARGE_WINDOW_TOKENS`]: compacting at 85% of
/// 800K+ tokens would run far past where quality holds.
pub const LARGE_WINDOW_AUTO_COMPACT_THRESHOLD_PERCENT: u8 = 40;
pub const LARGE_WINDOW_TOKENS: u64 = 800_000;
/// Latest threshold where Flux cuts large requests, unless the user set one (`SessionActor::flux_trims`).
pub const FLUX_AUTO_COMPACT_THRESHOLD_PERCENT: u8 = 75;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CompactionToolChoice {
    #[default]
    Auto,
    None,
}

impl std::str::FromStr for CompactionToolChoice {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "none" => Ok(Self::None),
            _ => Err(()),
        }
    }
}

pub(crate) const ENV_COMPACTION_TOOL_CHOICE: &str = "FUIGO_COMPACTION_TOOL_CHOICE";

pub(crate) fn resolve_compaction_tool_choice_from(
    env: Option<&str>,
    config: Option<&str>,
    remote: Option<&str>,
) -> CompactionToolChoice {
    env.and_then(|s| s.parse().ok())
        .or_else(|| config.and_then(|s| s.parse().ok()))
        .or_else(|| remote.and_then(|s| s.parse().ok()))
        .unwrap_or_default()
}

pub(crate) const ENV_AUTO_COMPACT_THRESHOLD_PERCENT: &str = "FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AutoCompactCap {
    Off,
    Explicit(u64),
    Default(u64),
}

impl AutoCompactThreshold {
    pub(crate) fn effective(&self, window: u64, non_interactive: bool) -> u8 {
        let cap = match self.auto_compact_max_tokens {
            AutoCompactCap::Explicit(n) => Some(n),
            AutoCompactCap::Default(n) if !non_interactive => Some(n),
            _ => None,
        };
        let percent_window = if non_interactive && cap.is_none() {
            self.model_window
        } else {
            window
        };
        let percent = self.auto_compact_threshold_percent.unwrap_or(
            if percent_window >= LARGE_WINDOW_TOKENS {
                LARGE_WINDOW_AUTO_COMPACT_THRESHOLD_PERCENT
            } else {
                DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT
            },
        );
        fuigo_token_estimation::effective_threshold_percent(percent, cap, window)
    }
}

#[cfg(test)]
impl From<u8> for AutoCompactThreshold {
    fn from(percent: u8) -> Self {
        Self {
            catalog_key: None,
            user_percent: false,
            auto_compact_threshold_percent: Some(percent),
            auto_compact_max_tokens: AutoCompactCap::Off,
            model_window: 0,
        }
    }
}

fn resolve_auto_compact_max_tokens(
    user: Option<u64>,
    remote: Option<u64>,
    user_percent: bool,
) -> AutoCompactCap {
    let env = std::env::var("FUIGO_AUTO_COMPACT_MAX_TOKENS")
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    match env.or(user) {
        Some(0) => AutoCompactCap::Off,
        Some(n) => AutoCompactCap::Explicit(n),
        None if user_percent || remote == Some(0) => AutoCompactCap::Off,
        None => AutoCompactCap::Default(remote.unwrap_or(400_000)),
    }
}

/// Precedence (highest first):
///   1. env `FUIGO_AUTO_COMPACT_THRESHOLD_PERCENT`
///   2. user TOML `[model.<id>].auto_compact_threshold_percent` (`cfg.config_models`, the merge of user and managed `[model.<id>]` sections)
///   3. user TOML `[session].auto_compact_threshold_percent`
///   4. remote settings per-model `ModelInfo.auto_compact_threshold_percent`
///      (kept out of `ConfigModelOverride::apply` so the user and remote per-model tiers stay distinct)
///   5. remote settings global `RemoteSettings.auto_compact_threshold_percent`
///   6. default: `LARGE_WINDOW_AUTO_COMPACT_THRESHOLD_PERCENT` (40) when the model's window is 800K or more,
///      else `DEFAULT_AUTO_COMPACT_THRESHOLD_PERCENT`
pub(crate) fn resolve_auto_compact_threshold(
    cfg: &crate::agent::config::Config,
    model_id: &str,
    model: Option<&crate::agent::config::ModelInfo>,
) -> AutoCompactThreshold {
    let mut threshold = resolve_auto_compact_threshold_from_tiers(
        cfg.config_models
            .get(model_id)
            .and_then(|m| m.auto_compact_threshold_percent),
        cfg.session.auto_compact_threshold_percent,
        model.and_then(|m| m.auto_compact_threshold_percent),
        cfg.session.auto_compact_max_tokens,
        cfg.remote_settings.as_ref(),
        model.map_or(0, |m| m.context_window.get()),
    );
    threshold.catalog_key = Some(agent_client_protocol::ModelId::new(model_id));
    threshold
}

/// [`resolve_auto_compact_threshold`] for callers without a `Config`, e.g. subagent spawn paths that pass the parent's tiers explicitly.
/// There the per-model tier uses the subagent's resolved model id, not the parent's.
pub(crate) fn resolve_auto_compact_threshold_from_tiers(
    user_per_model: Option<u8>,
    user_global: Option<u8>,
    gb_per_model: Option<u8>,
    user_max_tokens: Option<u64>,
    remote: Option<&crate::util::config::RemoteSettings>,
    model_window: u64,
) -> AutoCompactThreshold {
    fn clamp_env(raw: i64) -> Option<u8> {
        if (0..=100).contains(&raw) {
            Some(raw as u8)
        } else {
            tracing::debug!(
                source = "env",
                value = raw,
                "auto_compact_threshold_percent out of range 0..=100; ignoring"
            );
            None
        }
    }
    let from_env = || -> Option<u8> {
        std::env::var(ENV_AUTO_COMPACT_THRESHOLD_PERCENT)
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .and_then(clamp_env)
    };

    let user = from_env().or(user_per_model).or(user_global);
    AutoCompactThreshold {
        catalog_key: None,
        user_percent: user.is_some(),
        auto_compact_threshold_percent: user
            .or(gb_per_model)
            .or_else(|| remote.and_then(|r| r.auto_compact_threshold_percent)),
        auto_compact_max_tokens: resolve_auto_compact_max_tokens(
            user_max_tokens,
            remote.and_then(|r| r.auto_compact_max_tokens),
            user.is_some(),
        ),
        model_window,
    }
}

/// Fleet p99 of successful compactions is ~181s (≈225s at 400K+ input).
/// So 300s clears the legit tail with margin while cutting a runaway from the ~600s deadline.
pub const DEFAULT_COMPACTION_WALL_CLOCK_BUDGET_SECS: u64 = 300;

/// Below this, a configured budget is almost certainly a misconfig (fleet success p99 ~181s); logged at `warn`, not clamped.
const COMPACTION_WALL_CLOCK_BUDGET_WARN_SECS: u64 = 120;

const ENV_COMPACTION_WALL_CLOCK_BUDGET_SECS: &str = "FUIGO_COMPACTION_WALL_CLOCK_SECS";

/// Precedence: env `FUIGO_COMPACTION_WALL_CLOCK_SECS`, then remote `RemoteSettings.compaction_wall_clock_budget_secs`, then the client default.
/// `0` **disables** it.
/// Low values are warned, not clamped: any "safe" clamp (e.g. 30s) would itself cut legit compactions, trading one silent failure for another.
/// Ops own the value.
pub(crate) fn resolve_compaction_wall_clock_budget_secs(gb_global: Option<u64>) -> u64 {
    let from_env = std::env::var(ENV_COMPACTION_WALL_CLOCK_BUDGET_SECS)
        .ok()
        .and_then(|s| s.trim().parse::<u64>().ok());
    let resolved = from_env
        .or(gb_global)
        .unwrap_or(DEFAULT_COMPACTION_WALL_CLOCK_BUDGET_SECS);
    if resolved > 0 && resolved < COMPACTION_WALL_CLOCK_BUDGET_WARN_SECS {
        tracing::warn!(
            budget_secs = resolved,
            "compaction wall-clock budget {resolved}s is below {COMPACTION_WALL_CLOCK_BUDGET_WARN_SECS}s \
             and may cut legitimate compactions (fleet success p99 ~181s); set 0 to disable"
        );
    }
    resolved
}

#[cfg(test)]
mod compaction_wall_clock_budget_tests {
    use super::resolve_compaction_wall_clock_budget_secs as resolve;

    // Assumes FUIGO_COMPACTION_WALL_CLOCK_SECS is unset in the test env.
    #[test]
    fn default_global_disable_and_no_clamp() {
        assert_eq!(resolve(None), 300); // client default
        assert_eq!(resolve(Some(450)), 450); // server global wins
        assert_eq!(resolve(Some(0)), 0); // 0 explicitly disables (no clamp)
        assert_eq!(resolve(Some(5)), 5); // low values pass through (warned, not clamped)
    }
}

#[cfg(test)]
mod compaction_tool_choice_tests {
    use super::{CompactionToolChoice, resolve_compaction_tool_choice_from as resolve};

    #[test]
    fn default_is_auto() {
        assert_eq!(resolve(None, None, None), CompactionToolChoice::Auto);
    }

    #[test]
    fn precedence_env_over_config_over_remote() {
        assert_eq!(
            resolve(Some("none"), Some("auto"), Some("auto")),
            CompactionToolChoice::None
        );
        assert_eq!(
            resolve(None, Some("none"), Some("auto")),
            CompactionToolChoice::None
        );
        assert_eq!(
            resolve(None, None, Some("none")),
            CompactionToolChoice::None
        );
    }

    #[test]
    fn garbage_falls_through() {
        assert_eq!(
            resolve(Some("garbage"), None, Some("none")),
            CompactionToolChoice::None
        );
        assert_eq!(
            resolve(Some("garbage"), Some("also-bad"), None),
            CompactionToolChoice::Auto
        );
    }

    #[test]
    fn from_str_case_insensitive() {
        assert_eq!("AUTO".parse(), Ok(CompactionToolChoice::Auto));
        assert_eq!(" None ".parse(), Ok(CompactionToolChoice::None));
        assert!("required".parse::<CompactionToolChoice>().is_err());
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;

    fn threshold(user: Option<u64>, remote: Option<u64>) -> AutoCompactThreshold {
        AutoCompactThreshold {
            catalog_key: None,
            user_percent: false,
            auto_compact_threshold_percent: Some(85),
            auto_compact_max_tokens: resolve_auto_compact_max_tokens(user, remote, false),
            model_window: 0,
        }
    }

    #[test]
    fn default_cap_limits_1m_window_to_40_percent() {
        let threshold = threshold(None, None);
        assert_eq!(threshold.effective(1_000_000, false), 40);
        assert_eq!(threshold.effective(1_000_000, true), 85);
    }

    #[test]
    fn cap_does_not_change_256k_window() {
        let threshold = threshold(None, None);
        assert_eq!(
            threshold.auto_compact_max_tokens,
            AutoCompactCap::Default(400_000)
        );
        assert_eq!(threshold.effective(256_000, false), 85);
    }

    #[test]
    fn zero_max_tokens_disables_cap() {
        for threshold in [threshold(Some(0), Some(20_000)), threshold(None, Some(0))] {
            assert_eq!(threshold.auto_compact_max_tokens, AutoCompactCap::Off);
            assert_eq!(threshold.effective(1_000_000, false), 85);
        }
    }

    #[test]
    fn remote_cap_is_default_not_explicit() {
        let threshold = threshold(None, Some(250_000));
        assert_eq!(threshold.effective(1_000_000, false), 25);
        assert_eq!(threshold.effective(1_000_000, true), 85);
    }
}

/// The remote `idle_compaction` switch as this process last received it: `None` before any settings arrived.
static REMOTE_IDLE_COMPACTION: std::sync::RwLock<Option<Option<bool>>> =
    std::sync::RwLock::new(None);

/// Records the remote `idle_compaction` switch from settings this process already fetched (startup, login, account
/// switch, a new session), so open sessions see a switch-off at their next idle step.
pub(crate) fn cache_remote_idle_compaction(settings: Option<&crate::util::config::RemoteSettings>) {
    let value = fuigo_config_types::Feature::IdleCompaction.remote_value(settings);
    if let Ok(mut guard) = REMOTE_IDLE_COMPACTION.write() {
        *guard = Some(value);
    }
}

/// `features.idle_compaction` now, for a session whose own tiers were `frozen` when it was built: the remote tier as
/// last received and the config key from the config files as last read (the config reloader re-reads them on every
/// change). Requirement and environment tiers stay as built. Reads no file and makes no network call.
pub(crate) fn idle_compaction_enabled_live(frozen: fuigo_config_types::FeatureSources) -> bool {
    let feature = fuigo_config_types::Feature::IdleCompaction;
    let mut sources = frozen;
    if let Some(remote) = REMOTE_IDLE_COMPACTION.read().ok().and_then(|guard| *guard) {
        sources.remote = remote;
    }
    if let Some(layers) = crate::util::config::last_good_config_layers()
        && let Ok(effective) = crate::util::config::effective_config_from_layers(&layers)
    {
        sources.config = effective
            .get("features")
            .and_then(|features| features.get(feature.key()))
            .and_then(toml::Value::as_bool);
    }
    feature.resolve(sources).value
}
