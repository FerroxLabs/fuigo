//! Generic startup warnings displayed on the welcome screen.
//!
//! Any subsystem (terminal diagnostics, auth, config migration, etc.) can produce [`StartupWarning`]s.

pub(crate) const DOCTOR_ACTION: &str = "Run /doctor for details and fixes.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ActionableStartupWarning {
    warning: StartupWarning,
    ids: Vec<crate::diagnostics::DiagnosticId>,
}

impl ActionableStartupWarning {
    pub(crate) fn new(
        severity: WarningSeverity,
        message: impl Into<String>,
        ids: impl IntoIterator<Item = crate::diagnostics::DiagnosticId>,
    ) -> Self {
        let ids = ids.into_iter().collect::<Vec<_>>();
        assert!(
            !ids.is_empty(),
            "doctor-linked startup notice requires an ID"
        );
        Self {
            warning: StartupWarning {
                severity,
                message: message.into(),
                action: Some(DOCTOR_ACTION.to_owned()),
            },
            ids,
        }
    }

    #[cfg(test)]
    pub(crate) fn ids(&self) -> &[crate::diagnostics::DiagnosticId] {
        &self.ids
    }

    pub(crate) fn into_warning(self) -> StartupWarning {
        self.warning
    }
}

/// A non-fatal startup warning from any subsystem.
///
/// This is a **display contract only**: the subsystem formats the message and optional action hint.
/// Actionable diagnostic notices link to `/doctor`, which owns detailed evidence and remediation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupWarning {
    /// Severity controls rendering color (yellow for warnings, dim for info).
    pub severity: WarningSeverity,
    /// Short, user-facing message (fits in ~60 columns).
    pub message: String,
    /// Optional action hint (e.g. "Run /doctor for details and fixes.").
    pub action: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningSeverity {
    /// Rendered in warning color (yellow). Something is misconfigured.
    Warning,
    /// Rendered in dim/gray. Informational, not actionable.
    Info,
}

/// The welcome-screen banner for "a sandbox profile is set but this platform cannot enforce it" (Windows).
///
/// The pre-TUI stderr line is overwritten when the TUI takes the screen, so this is what an interactive user sees.
/// `warning` is the text from `fuigo_sandbox::unavailable_warning`; `None` means nothing to say.
/// Split after the platform clause and after each hint sentence so every line fits the single-slot banner, which does not wrap.
pub fn sandbox_unavailable_startup_warning(warning: Option<&str>) -> Option<StartupWarning> {
    let text = warning?;
    Some(StartupWarning {
        severity: WarningSeverity::Warning,
        message: text
            .replacen(": ", ":\n", 1)
            .replacen(" The sandbox is optional", "\nThe sandbox is optional", 1)
            .replacen(" To use one", "\nTo use one", 1),
        action: None,
    })
}

/// The welcome-screen line for "outside writes are blocked but no sandbox profile is active" (R-50(a)).
/// `warned` is `fuigo_shell::config::block_outside_without_sandbox_now()` (config, not spawn state); the stderr warning is gone once the TUI takes the screen.
pub fn block_outside_startup_warning(warned: bool) -> Option<StartupWarning> {
    warned.then(|| StartupWarning {
        severity: WarningSeverity::Warning,
        message: "Writes outside the working folders are blocked, but no sandbox profile is active; a sandbox is recommended (UG 18).".to_owned(),
        action: None,
    })
}

/// R-56(g): add the outside-writes line to the welcome warnings so the single-slot banner shows it even when another
/// warning is present.
pub fn add_block_outside_warning(warnings: &mut Vec<StartupWarning>, warned: bool) {
    if let Some(w) = block_outside_startup_warning(warned) {
        // First: the banner shows the first Warning only (`banner_warning`); the rest stay listed.
        warnings.insert(0, w);
    }
}

/// Pick the warning the single-slot welcome banner shows: the first `Warning`-severity entry, else the last entry.
///
/// `startup_warnings` grows at runtime while the user sits on the welcome screen (session-start failures, Claude import results).
/// A plain `first()` would let an old Info at index 0 hide a Warning pushed behind it.
/// Severity decides first; among Warnings, assemble order wins.
/// A Warning-less list falls back to the **last** entry because the newest Info is direct feedback on what the user just did.
/// Every banner surface (height calc and render) picks through here so they cannot disagree.
pub fn banner_warning(warnings: &[StartupWarning]) -> Option<&StartupWarning> {
    warnings
        .iter()
        .find(|w| w.severity == WarningSeverity::Warning)
        .or_else(|| warnings.last())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(severity: WarningSeverity, message: &str) -> StartupWarning {
        StartupWarning {
            severity,
            message: message.to_owned(),
            action: None,
        }
    }

    #[test]
    fn block_outside_warning_shows_only_when_flag_set() {
        let w = block_outside_startup_warning(true).expect("flag set");
        assert!(
            w.message.contains("no sandbox profile is active"),
            "{}",
            w.message
        );
        assert!(w.message.contains("UG 18"), "{}", w.message);
        assert!(block_outside_startup_warning(false).is_none());
    }

    /// R-56(g): with a competing Warning already assembled, the banner still shows the outside-writes line.
    #[test]
    fn block_outside_warning_wins_the_banner_over_a_competing_warning() {
        let mut list = vec![
            entry(WarningSeverity::Warning, "terminal warning"),
            entry(WarningSeverity::Info, "info note"),
        ];
        add_block_outside_warning(&mut list, true);
        let shown = banner_warning(&list).expect("a warning");
        assert!(
            shown.message.contains("no sandbox profile is active"),
            "{}",
            shown.message
        );
        assert_eq!(list.len(), 3, "the other warnings stay listed");
        let mut off = vec![entry(WarningSeverity::Warning, "terminal warning")];
        add_block_outside_warning(&mut off, false);
        assert_eq!(off.len(), 1);
    }

    #[test]
    fn banner_warning_empty_is_none() {
        assert!(banner_warning(&[]).is_none());
    }

    #[test]
    fn banner_warning_lone_info_shows() {
        let list = [entry(WarningSeverity::Info, "info note")];
        assert_eq!(banner_warning(&list).unwrap().message, "info note");
    }

    #[test]
    fn banner_warning_runtime_pushed_warning_displaces_info() {
        // An Info entry holds index 0 (e.g. a Claude import result).
        // A Warning pushed later (e.g. "Not inside a git repository") must still win the single banner slot.
        let list = [
            entry(WarningSeverity::Info, "info note"),
            entry(WarningSeverity::Warning, "real problem"),
        ];
        assert_eq!(banner_warning(&list).unwrap().message, "real problem");
    }

    #[test]
    fn banner_warning_runtime_pushed_info_displaces_earlier_info() {
        // Warning-less list: a later Info push is direct feedback on a user action (e.g. a Claude import result) and wins over an older Info.
        let list = [
            entry(WarningSeverity::Info, "info note"),
            entry(WarningSeverity::Info, "import result"),
        ];
        assert_eq!(banner_warning(&list).unwrap().message, "import result");
    }

    #[test]
    fn banner_warning_first_warning_wins_among_warnings() {
        let list = [
            entry(WarningSeverity::Warning, "first"),
            entry(WarningSeverity::Warning, "second"),
            entry(WarningSeverity::Info, "info note"),
        ];
        assert_eq!(banner_warning(&list).unwrap().message, "first");
    }
}
