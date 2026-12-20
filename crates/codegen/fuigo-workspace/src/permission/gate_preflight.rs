//! Managed-policy preflight for one permission request.
//!
//! Evaluates the direct rule pass and both bash security gates once and keeps each gate's `Ask` provenance.
//! A rule-match Ask is an actual policy match and stays a prompt; a fail-closed Ask means analysis could not decompose the command to check rules.
//! In auto mode a fail-closed Ask defers to the classifier.
//! The manager consumes this single result instead of correlating parallel booleans at every decision site.

use std::path::Path;

use crate::permission::manager::reasons;
use crate::permission::policy::{CompiledPolicy, GateDecision, combine_decisions};
use crate::permission::types::{AccessKind, Decision, ReadResolution, ReadTargets};
use fuigo_tools::util::read_deny::RemoteRoots;

/// One request's managed-policy evaluation, computed before any fast path.
pub(crate) struct GatePreflight {
    direct: Option<Decision>,
    bash_command: Option<GateDecision>,
    shell_file: Option<GateDecision>,
    /// A native path hit an unresolvable symlink under deny/ask file rules; blocks YOLO.
    native_symlink_fail_closed: bool,
    /// In auto mode, a fail-closed gate Ask with no rule match lets the classifier run (Allow executes, Block denies within budget).
    /// A rule-match Ask never defers.
    defers_gate_ask: bool,
    /// A launch-policy rule asks for this call (direct, bash command or shell-file arm; a launch fail-closed Ask only
    /// when the merged preflight also forces a prompt). Always `false` without a launch policy.
    launch_ask_match: bool,
}

/// One `apply_patch` target in every spelling that names the file the tool writes (P184).
pub(crate) struct EditTargetSpellings {
    /// The path `ApplyPatchTool` writes: `cwd.join(path)`, not collapsed, so `..` after a symlink stays physical.
    pub(crate) written: String,
    /// The model's spelling (the patch header), when it differs from `written`.
    pub(crate) raw: Option<String>,
    /// `written` with every symlink followed literally (no separator rewriting); `None` when it cannot be resolved.
    pub(crate) physical: Option<String>,
    /// Whether an allow on `written` can be trusted. The policy reads `\` as a separator, so on Unix (where it is an
    /// ordinary filename byte) a backslash spelling can match a rule written for a different file: such a target never
    /// earns an allow (deny and ask still bind).
    allow_trusted: bool,
}

impl EditTargetSpellings {
    pub(crate) fn new(cwd: &Path, path: &str) -> Self {
        let written_path = cwd.join(path);
        let written = written_path.to_string_lossy().into_owned();
        let physical = crate::permission::policy::resolve_following_symlinks(&written_path)
            .map(|p| p.to_string_lossy().into_owned());
        let allow_trusted = !(cfg!(unix) && written.contains('\\'));
        Self {
            raw: (path != written).then(|| path.to_owned()),
            physical,
            allow_trusted,
            written,
        }
    }

    /// The spellings other than `written`.
    fn others(&self) -> impl Iterator<Item = &String> {
        self.raw
            .iter()
            .chain(self.physical.iter().filter(|p| **p != self.written))
    }

    /// Every spelling, for [`process_private_denial`]; unresolved (`false`) when the physical path is unknown.
    pub(crate) fn process_private_spellings(self) -> (Vec<String>, bool) {
        let resolved = self.physical.is_some();
        let mut spellings = vec![self.written];
        spellings.extend(self.raw);
        spellings.extend(self.physical);
        (spellings, resolved)
    }
}

/// W-SEC-20 (R-4): `path` and the file it names with every symlink followed, for [`process_private_denial`];
/// unresolved (`false`) when the links cannot be followed.
pub(crate) fn followed_spellings(path: &Path) -> (Vec<String>, bool) {
    let followed = crate::permission::policy::resolve_following_symlinks(path);
    let resolved = followed.is_some();
    let mut spellings = vec![path.to_string_lossy().into_owned()];
    spellings.extend(followed.map(|p| p.to_string_lossy().into_owned()));
    (spellings, resolved)
}

/// W-SEC-20 (R-4): a single-file Edit in the form the edit tools open (`resolve_model_path`: `~` expanded, a
/// display-cwd path mapped), with symlinks followed.
pub(crate) fn edit_model_path_spellings(
    cwd: &Path,
    display_cwd: Option<&Path>,
    path: &str,
) -> (Vec<String>, bool) {
    followed_spellings(&fuigo_tools::types::resources::resolve_model_path(
        cwd,
        display_cwd,
        path,
    ))
}

/// R-27(2): the private link hop of each path in `walk` ([`fuigo_tools::util::read_deny::private_link_hop`]), or the
/// Remote store it passes through, for [`process_private_denial`]. Each target's other spellings follow its links to the end, which loses a hop:
/// `ws/key -> /proc/self/fd/3` ends at the descriptor's file. `walk` holds a target's absolute forms before any link is
/// followed; unresolved (`false`) when the walk of a form errs (R-41: a loop, a step error other than not found, or a
/// file other than the one the kernel opens).
pub(crate) fn private_hops(
    walk: &[std::path::PathBuf],
    remote: &RemoteRoots,
) -> (Vec<String>, bool) {
    let mut hops = Vec::new();
    let mut resolved = true;
    for path in walk {
        match fuigo_tools::util::read_deny::private_link_hop(path, remote) {
            Ok(hop) => hops.extend(hop.map(|h| h.to_string_lossy().into_owned())),
            Err(error) if kernel_fails_alike(path, &error) => {}
            Err(_) => resolved = false,
        }
    }
    (hops, resolved)
}

/// Fable R3 M1: a walk that stops on `EACCES` or `ENOTDIR` where the kernel's own lookup of the same form fails the same
/// way names a form no tool can open, so it hides nothing; other errors (a loop, `ENAMETOOLONG`, a mismatch) still refuse.
fn kernel_fails_alike(path: &Path, error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{NotADirectory, PermissionDenied};
    matches!(error.kind(), NotADirectory | PermissionDenied)
        && std::fs::metadata(path).is_err_and(|kernel| kernel.kind() == error.kind())
}

/// W-SEC-20: the refusal for a tool reading or editing a process's private files.
pub(crate) const PROCESS_PRIVATE_DENIAL: &str =
    "reading a process's environment or open files under /proc is refused";

/// W-SEC-20: the refusal for a target whose file could not be resolved in time (it cannot be judged).
const PROCESS_PRIVATE_UNRESOLVED: &str =
    "the file a tool call names could not be resolved in time to check it";

/// W-SEC-20: a process's private files are not files a tool opens. Denies when any spelling of any target is
/// [`fuigo_tools::util::read_deny::is_process_private`], or when any target was not resolved (fail closed, as
/// [`GatePreflight::evaluate_read_targets`] refuses an unresolved read), or when any spelling is in a Remote store
/// (`remote`, resolved once for the decision). Needs no policy and runs in every mode.
pub(crate) fn process_private_denial(
    spellings: &[(Vec<String>, bool)],
    remote: &RemoteRoots,
) -> Option<String> {
    if spellings
        .iter()
        .flat_map(|(forms, _)| forms)
        .any(|form| remote.covers(Path::new(form)))
    {
        return Some(
            "Fuigo's remote-control keys are not readable or writable by tools".to_owned(),
        );
    }
    let private = spellings
        .iter()
        .flat_map(|(forms, _)| forms)
        .any(|form| fuigo_tools::util::read_deny::is_process_private(Path::new(form)));
    if private {
        return Some(PROCESS_PRIVATE_DENIAL.to_owned());
    }
    spellings
        .iter()
        .any(|(_, resolved)| !resolved)
        .then(|| PROCESS_PRIVATE_UNRESOLVED.to_owned())
}

/// W-SEC-20: every target a request opens, in every spelling, for [`process_private_denial`]: each `read_targets`
/// path, a `Read(Some(p))` and a `Grep` root (the cwd when it names none), each resolved with the bounded
/// `resolve_read_target` in both resolutions (the Fuigo reader's and the literal one the codex and OpenCode tools
/// open); and each edit target (`patch_targets` for an `apply_patch`, else an `Edit(p)`) in its
/// [`EditTargetSpellings`], resolved on the blocking pool under the same timeout.
pub(crate) async fn process_private_spellings(
    access: &AccessKind,
    read_targets: Option<&ReadTargets>,
    patch_targets: Option<&[String]>,
    cwd: &Path,
    display_cwd: Option<&Path>,
    remote: &RemoteRoots,
) -> Vec<(Vec<String>, bool)> {
    use crate::permission::manager::{READ_TARGET_RESOLVE_TIMEOUT, resolve_read_target};
    let mut reads: Vec<&str> = read_targets
        .map(|t| t.paths.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let mut edits: Vec<&str> = patch_targets
        .map(|p| p.iter().map(String::as_str).collect())
        .unwrap_or_default();
    match access {
        AccessKind::Read(Some(path)) if !reads.contains(&path.as_str()) => reads.push(path),
        AccessKind::Grep { path, .. } => reads.push(path.as_deref().unwrap_or("")),
        // An `apply_patch` access names a description of its targets, not a path.
        AccessKind::Edit(path) if patch_targets.is_none() => edits.push(path),
        _ => {}
    }
    let mut out = Vec::with_capacity(reads.len() * 2 + edits.len());
    for path in reads {
        // R-27(2): both opened forms and every absolute spelling (the reader's look-alike-name fallback opens the
        // on-disk name, links not followed) walked hop by hop, on the blocking pool under the same timeout.
        let mut walk = vec![
            fuigo_tools::types::resources::resolve_model_path(cwd, display_cwd, path),
            cwd.join(path),
        ];
        for resolution in [ReadResolution::ModelPath, ReadResolution::Literal] {
            let spellings = resolve_read_target(cwd, display_cwd, path, resolution).await;
            walk.extend(spellings.0.iter().map(std::path::PathBuf::from));
            out.push(spellings);
        }
        let remote = remote.clone();
        out.push(
            match tokio::time::timeout(
                READ_TARGET_RESOLVE_TIMEOUT,
                tokio::task::spawn_blocking(move || private_hops(&walk, &remote)),
            )
            .await
            {
                Ok(Ok(hops)) => hops,
                _ => (vec![path.to_owned()], false),
            },
        );
    }
    // A single-file Edit's tool opens the `resolve_model_path` form; `apply_patch` writes `cwd.join` (R-4).
    let single_file = patch_targets.is_none();
    for path in edits {
        let (owned_cwd, owned_path) = (cwd.to_path_buf(), path.to_owned());
        let owned_display = display_cwd.map(Path::to_path_buf);
        let remote = remote.clone();
        let resolve = tokio::task::spawn_blocking(move || {
            // Whether a target is resolved is the walk's verdict (R-41), as for reads: a directory a new file's path
            // passes through that does not exist yet leaves no physical path, but the kernel finds nothing either.
            let (mut spellings, _) =
                EditTargetSpellings::new(&owned_cwd, &owned_path).process_private_spellings();
            let mut walk = vec![owned_cwd.join(&owned_path)];
            if single_file {
                let (model, _) =
                    edit_model_path_spellings(&owned_cwd, owned_display.as_deref(), &owned_path);
                spellings.extend(model);
                walk.push(fuigo_tools::types::resources::resolve_model_path(
                    &owned_cwd,
                    owned_display.as_deref(),
                    &owned_path,
                ));
            }
            let (hops, resolved) = private_hops(&walk, &remote);
            spellings.extend(hops);
            (spellings, resolved)
        });
        out.push(
            match tokio::time::timeout(READ_TARGET_RESOLVE_TIMEOUT, resolve).await {
                Ok(Ok(spellings)) => spellings,
                _ => (vec![path.to_owned()], false),
            },
        );
    }
    out
}

impl GatePreflight {
    /// `cwd` is the requesting session's execution cwd (not necessarily the manager's): path rules and shell-file operands anchor to it.
    pub(crate) fn evaluate(
        policy: Option<&CompiledPolicy>,
        access: &AccessKind,
        cwd: &Path,
        auto_mode: bool,
    ) -> Self {
        // One filesystem wait and one new-form budget for the whole preflight, the launch policy's pass included
        // (round-6 Astra H1).
        let _scope = crate::permission::policy::decision_scope();
        let (direct, native_symlink_fail_closed) = match policy {
            Some(policy) => policy.evaluate_with_cwd_details(access, Some(cwd)),
            None => (None, false),
        };
        let (bash_command, shell_file) = match (policy, access) {
            (Some(policy), AccessKind::Bash(cmd)) => (
                policy.evaluate_bash_command_gate_in(cmd, Some(cwd)),
                policy.evaluate_shell_file_access_gate(cmd, cwd),
            ),
            _ => (None, None),
        };
        let rule_match_ask = matches!(direct, Some(Decision::Ask))
            || matches!(bash_command, Some(GateDecision::AskRuleMatch))
            || matches!(shell_file, Some(GateDecision::AskRuleMatch));
        let fail_closed_ask = matches!(bash_command, Some(GateDecision::AskFailClosed))
            || matches!(shell_file, Some(GateDecision::AskFailClosed));
        // WHY: a fail-closed Ask means analysis could not decompose the command to check rules, so the classifier arbitrates it
        // A rule-match Ask is an actual policy match that stays a prompt (never waived by a model)
        let defers_gate_ask = auto_mode && fail_closed_ask && !rule_match_ask;
        let merged = Self {
            direct,
            bash_command,
            shell_file,
            native_symlink_fail_closed,
            defers_gate_ask,
            launch_ask_match: false,
        };
        match policy.and_then(CompiledPolicy::launch) {
            None => merged,
            Some(launch) => {
                let nested = Self::evaluate(Some(launch), access, cwd, auto_mode);
                merged.with_launch(&nested)
            }
        }
    }

    /// `self` with [`Self::launch_ask_match`] taken from `nested`, the same constructor run on the launch sub-policy.
    fn with_launch(mut self, nested: &Self) -> Self {
        let rule_match = matches!(nested.direct, Some(Decision::Ask))
            || matches!(nested.bash_command, Some(GateDecision::AskRuleMatch))
            || matches!(nested.shell_file, Some(GateDecision::AskRuleMatch));
        let fail_closed = matches!(nested.bash_command, Some(GateDecision::AskFailClosed))
            || matches!(nested.shell_file, Some(GateDecision::AskFailClosed));
        self.launch_ask_match = rule_match || (fail_closed && self.policy_forced_prompt());
        self
    }

    /// A launch-policy rule asks for this call: the answer must come from the client.
    pub(crate) fn launch_ask_match(&self) -> bool {
        self.launch_ask_match
    }

    /// One multi-file edit (`apply_patch`, P184) judged as an `Edit` of each target, the strictest result winning.
    ///
    /// Any deny refuses, otherwise any ask prompts; an allow rule covers the edit only when it covers every target (a
    /// target no rule matches leaves the decision to the default flow, unlike [`combine_decisions`], where `None` is
    /// neutral). A target behind an unresolvable symlink fails closed as it does for a single-file edit.
    ///
    /// Each target is judged in every spelling of the file the tool writes ([`EditTargetSpellings`]): a deny or ask on
    /// any spelling binds, and only the written path earns an allow (as for a single-file edit, whose symlink re-check
    /// is deny/ask only) - never a Unix spelling with a backslash, which the policy would read as a separator. A target whose physical path cannot be determined fails
    /// closed to a prompt.
    pub(crate) fn evaluate_edit_targets(
        policy: Option<&CompiledPolicy>,
        targets: &[EditTargetSpellings],
        cwd: &Path,
    ) -> Self {
        let mut deny: Option<Decision> = None;
        let mut ask = false;
        let mut all_allow = !targets.is_empty();
        let mut native_symlink_fail_closed = false;
        let mut judge = |spelling: &str| match policy {
            Some(policy) => {
                let (decision, fail_closed) = policy
                    .evaluate_with_cwd_details(&AccessKind::Edit(spelling.to_owned()), Some(cwd));
                native_symlink_fail_closed |= fail_closed;
                decision
            }
            None => None,
        };
        for target in targets {
            let mut written = judge(&target.written);
            let mut restrictive = None;
            for other in target.others() {
                if let Some(
                    decision @ (Decision::Ask | Decision::Reject(_) | Decision::PolicyDeny(_)),
                ) = judge(other)
                {
                    restrictive = combine_decisions(restrictive, Some(decision));
                }
            }
            if target.physical.is_none() {
                restrictive = combine_decisions(restrictive, Some(Decision::Ask));
            }
            // Astra r2 H1 / r3 HIGH: a backslash spelling on Unix can match a rule for another file
            if !target.allow_trusted && matches!(written, Some(Decision::Allow)) {
                written = None;
            }
            match combine_decisions(written, restrictive) {
                Some(Decision::Allow) => {}
                Some(Decision::Ask) => {
                    ask = true;
                    all_allow = false;
                }
                Some(refusal @ (Decision::Reject(_) | Decision::PolicyDeny(_))) => {
                    deny.get_or_insert(refusal);
                    all_allow = false;
                }
                _ => all_allow = false,
            }
        }
        let direct = deny
            .or(ask.then_some(Decision::Ask))
            .or(all_allow.then_some(Decision::Allow));
        let merged = Self {
            direct,
            bash_command: None,
            shell_file: None,
            native_symlink_fail_closed,
            defers_gate_ask: false,
            launch_ask_match: false,
        };
        match policy.and_then(CompiledPolicy::launch) {
            None => merged,
            Some(launch) => {
                let nested = Self::evaluate_edit_targets(Some(launch), targets, cwd);
                merged.with_launch(&nested)
            }
        }
    }

    /// A tool that reads several files (P174) judged as a `Read` of each, the strictest result winning.
    ///
    /// `targets` holds, per file, every spelling of the file the tool opens (the model's spelling first, then the
    /// spelling the tool resolves it to); a deny or ask on any spelling binds, and only the first earns an allow. A
    /// file that could not be resolved (`false`) is refused. Across
    /// files any deny refuses, otherwise any ask prompts; for a read (`access` is `Read`) an allow rule covers the call
    /// only when it covers every file. For any other access (an image tool that opens local files) the files add only
    /// their deny or ask to the access's own result: reading a file never allows a side effect. The access's own
    /// restrictive result always binds too. A file behind an unresolvable symlink fails closed as for a single read.
    pub(crate) fn evaluate_read_targets(
        policy: Option<&CompiledPolicy>,
        access: &AccessKind,
        targets: &[(Vec<String>, bool)],
        cwd: &Path,
        auto_mode: bool,
    ) -> Self {
        let base = Self::evaluate(policy, access, cwd, auto_mode);
        let Some(policy) = policy else {
            return base;
        };
        let mut deny: Option<Decision> = None;
        let mut ask = false;
        let mut all_allow = !targets.is_empty();
        let mut native_symlink_fail_closed = base.native_symlink_fail_closed;
        for (spellings, resolved) in targets {
            // A target whose file could not be resolved in time is refused (Astra r3: an approvable prompt for the
            // spelling would let the reader open a file nobody judged).
            let mut decision = (!resolved).then(|| {
                Decision::Reject(
                    "the file a read target names could not be resolved in time to check it against Read rules"
                        .to_owned(),
                )
            });
            for (index, spelling) in spellings.iter().enumerate() {
                let (judged, fail_closed) = policy.evaluate_with_cwd_details(
                    &AccessKind::Read(Some(spelling.clone())),
                    Some(cwd),
                );
                native_symlink_fail_closed |= fail_closed;
                match judged {
                    Some(Decision::Allow) if index > 0 => {}
                    judged => decision = combine_decisions(decision, judged),
                }
            }
            match decision {
                Some(Decision::Allow) => {}
                Some(Decision::Ask) => {
                    ask = true;
                    all_allow = false;
                }
                Some(refusal @ (Decision::Reject(_) | Decision::PolicyDeny(_))) => {
                    deny.get_or_insert(refusal);
                    all_allow = false;
                }
                _ => all_allow = false,
            }
        }
        let is_read = matches!(access, AccessKind::Read(_) | AccessKind::Session);
        let targets_decision = deny
            .or(ask.then_some(Decision::Ask))
            .or((is_read && all_allow).then_some(Decision::Allow));
        let base_direct = match base.direct {
            // A read's own path is one of `targets` (or it names none): only its refusal or ask still binds.
            Some(Decision::Allow) if is_read => None,
            direct => direct,
        };
        let merged = Self {
            direct: combine_decisions(base_direct, targets_decision),
            native_symlink_fail_closed,
            ..base
        };
        match policy.launch() {
            None => merged,
            Some(launch) => {
                let nested =
                    Self::evaluate_read_targets(Some(launch), access, targets, cwd, auto_mode);
                merged.with_launch(&nested)
            }
        }
    }

    /// Combined managed decision (deny > ask > allow).
    pub(crate) fn policy_decision(&self) -> Option<Decision> {
        let bash_command = self.bash_command.clone().map(GateDecision::into_decision);
        let shell_file = self.shell_file.clone().map(GateDecision::into_decision);
        combine_decisions(
            combine_decisions(self.direct.clone(), bash_command),
            shell_file,
        )
    }

    pub(crate) fn policy_forced_prompt(&self) -> bool {
        matches!(self.policy_decision(), Some(Decision::Ask))
    }

    /// Bash-gate Ask, shell-file Ask, or native symlink fail-closed; blocks YOLO.
    pub(crate) fn shell_forced_prompt(&self) -> bool {
        self.bash_command.as_ref().is_some_and(GateDecision::is_ask)
            || self.shell_file_forced_prompt()
            || self.native_symlink_fail_closed
    }

    /// Blocks bash grants from satisfying a Read/Edit ask escalated from shell-file access.
    pub(crate) fn shell_file_forced_prompt(&self) -> bool {
        self.shell_file.as_ref().is_some_and(GateDecision::is_ask)
    }

    /// Whether the auto classifier may run despite a gate Ask: no Ask at all, or a fail-closed Ask that defers.
    pub(crate) fn admits_auto_classifier(&self) -> bool {
        !self.policy_forced_prompt() || self.defers_gate_ask()
    }

    /// Deferral is active: a fail-closed Ask may be classified.
    /// A classifier Block denies within budget; it does not bind like a prompt and still spends budget.
    pub(crate) fn defers_gate_ask(&self) -> bool {
        self.defers_gate_ask
    }

    /// The gate-owned prompt trigger for telemetry, or `None` when a bash floor or plain `needs_user` forced the prompt.
    /// Rule-match Asks keep their gate label; a deferrable Ask does not.
    pub(crate) fn prompt_trigger(
        &self,
        auto_prompt_reason: Option<&'static str>,
    ) -> Option<&'static str> {
        if matches!(self.direct, Some(Decision::Ask)) {
            return Some(reasons::POLICY_ASK);
        }
        // WHY: a preempting request floor owns the reason
        // A deferrable Ask whose classifier a floor blocked (`auto_prompt_reason` None) yields it
        if self.defers_gate_ask() {
            return auto_prompt_reason;
        }
        if self.bash_command.as_ref().is_some_and(GateDecision::is_ask) {
            return Some(reasons::BASH_COMMAND_GATE_ASK);
        }
        if self.shell_file_forced_prompt() {
            return Some(reasons::SHELL_FILE_GATE_ASK);
        }
        auto_prompt_reason
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::permission::types::{
        PatternMode, PermissionConfig, PermissionRule, RuleAction, ToolFilter,
    };

    fn bash_rule(action: RuleAction, pattern: &str) -> PermissionRule {
        PermissionRule {
            action,
            tool: ToolFilter::Bash,
            pattern: Some(pattern.to_owned()),
            pattern_mode: PatternMode::Glob,
        }
    }

    fn policy() -> CompiledPolicy {
        CompiledPolicy::new(PermissionConfig::new(vec![
            bash_rule(RuleAction::Deny, "rm -rf *"),
            bash_rule(RuleAction::Ask, "git push*"),
        ]))
    }

    /// The Edit gate compares a deny with every name of the file: here only the spelling the link's target is written
    /// with matches, which neither the typed path nor the system name has.
    #[cfg(target_os = "macos")]
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: fixtures in a test-owned temp dir"
    )]
    #[test]
    fn macos_a_deny_on_the_followed_spelling_still_binds() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let (cwd, secret) = (root.join("ws"), root.join("Secret"));
        std::fs::create_dir(&cwd).unwrap();
        std::fs::create_dir(&secret).unwrap();
        std::fs::write(secret.join("key.txt"), "x").unwrap();
        let target = format!("/System/Volumes/Data{}", secret.display());
        if std::fs::metadata(&target).is_err() {
            println!("skipped, this volume does not accept it: {target}");
            return;
        }
        std::os::unix::fs::symlink(&target, cwd.join("link")).unwrap();
        let policy = CompiledPolicy::new(PermissionConfig::new(vec![PermissionRule {
            action: RuleAction::Deny,
            tool: ToolFilter::Edit,
            pattern: Some("/System/*/Data/**/key.txt".to_owned()),
            pattern_mode: PatternMode::Glob,
        }]));
        let access = AccessKind::Edit("link/key.txt".to_owned());
        let single = GatePreflight::evaluate(Some(&policy), &access, &cwd, false);
        let patch = [EditTargetSpellings::new(&cwd, "link/key.txt")];
        let patch = GatePreflight::evaluate_edit_targets(Some(&policy), &patch, &cwd);
        for gate in [single, patch] {
            let decision = gate.policy_decision();
            assert!(
                matches!(decision, Some(Decision::Reject(_))),
                "{decision:?}"
            );
        }
    }

    /// W-SEC-20: the denial for one access, with no policy (the check needs none).
    async fn private(
        access: AccessKind,
        read_targets: Option<&ReadTargets>,
        patch_targets: Option<&[String]>,
        cwd: &Path,
    ) -> Option<String> {
        let remote = RemoteRoots::resolve();
        let spellings =
            process_private_spellings(&access, read_targets, patch_targets, cwd, None, &remote)
                .await;
        process_private_denial(&spellings, &remote)
    }

    fn read(path: &str) -> AccessKind {
        AccessKind::Read(Some(path.to_owned()))
    }

    #[tokio::test]
    async fn read_proc_self_environ_denied_without_policy() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(
            private(read("/proc/self/environ"), None, None, dir.path()).await,
            Some(PROCESS_PRIVATE_DENIAL.to_owned())
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn read_via_workspace_symlink_to_environ_denied() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/proc/self/environ", dir.path().join("env")).unwrap();
        assert!(private(read("env"), None, None, dir.path()).await.is_some());
    }

    #[tokio::test]
    async fn relative_dotdot_spelling_denied() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();
        let up = "../".repeat(cwd.components().count());
        let path = format!("{up}proc/self/environ");
        assert!(
            private(read(&path), None, None, &cwd).await.is_some(),
            "{path}"
        );
    }

    #[tokio::test]
    async fn read_tool_files_list_with_one_proc_entry_denied() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "a").unwrap();
        for resolution in [ReadResolution::ModelPath, ReadResolution::Literal] {
            let targets = ReadTargets {
                paths: vec!["a.txt".to_owned(), "/proc/thread-self/fd/0".to_owned()],
                resolution,
            };
            assert!(
                private(read("a.txt"), Some(&targets), None, dir.path())
                    .await
                    .is_some()
            );
        }
    }

    #[tokio::test]
    async fn grep_root_proc_self_denied() {
        let dir = tempfile::tempdir().unwrap();
        let grep = |path: Option<&str>| AccessKind::Grep {
            path: path.map(str::to_owned),
            glob: None,
        };
        let pid = std::process::id();
        for root in [
            "/proc/self/environ".to_owned(),
            "/proc/self/root".to_owned(),
            format!("/proc/{pid}/environ"),
            format!("/proc/{pid}/cwd"),
        ] {
            assert!(
                private(grep(Some(&root)), None, None, dir.path())
                    .await
                    .is_some(),
                "{root}"
            );
        }
        // R-27(2): the process directories are searchable; the grep tools filter their secret entries.
        for root in ["/proc/self".to_owned(), format!("/proc/{pid}")] {
            assert!(
                private(grep(Some(&root)), None, None, dir.path())
                    .await
                    .is_none(),
                "{root}"
            );
        }
        assert!(
            private(grep(Some("/proc")), None, None, dir.path())
                .await
                .is_none(),
            "/proc itself is a search root; its walk is filtered by the grep tools"
        );
        assert!(private(grep(None), None, None, dir.path()).await.is_none());
    }

    #[test]
    fn resolve_timeout_denies() {
        let remote = RemoteRoots::default();
        assert!(process_private_denial(&[(vec!["a.txt".to_owned()], false)], &remote).is_some());
        assert!(process_private_denial(&[(vec!["a.txt".to_owned()], true)], &remote).is_none());
    }

    #[tokio::test]
    async fn ordinary_environ_named_file_reads() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/environ"), "x").unwrap();
        assert!(
            private(read("src/environ"), None, None, dir.path())
                .await
                .is_none()
        );
        // R-27(2): `/proc/mounts`, `/etc/mtab`, `/proc/net/*` and status-style files read, for `self` and a numeric pid.
        #[cfg(target_os = "linux")]
        {
            let pid = std::process::id();
            for path in [
                "/proc/cpuinfo".to_owned(),
                "/proc/mounts".to_owned(),
                "/etc/mtab".to_owned(),
                "/proc/net/tcp".to_owned(),
                "/proc/self/status".to_owned(),
                "/proc/self/mounts".to_owned(),
                format!("/proc/{pid}/status"),
                format!("/proc/{pid}/net/tcp"),
            ] {
                assert!(
                    private(read(&path), None, None, dir.path()).await.is_none(),
                    "{path}"
                );
            }
            for path in [
                format!("/proc/{pid}/environ"),
                format!("/proc/{pid}/mem"),
                format!("/proc/{pid}/cmdline"),
                format!("/proc/{pid}/root/etc/hostname"),
                format!("/proc/{pid}/cwd/x"),
                format!("/proc/{pid}/fd/0"),
                format!("/proc/{pid}/exe"),
                "/proc/self/cmdline".to_owned(),
            ] {
                assert!(
                    private(read(&path), None, None, dir.path()).await.is_some(),
                    "{path}"
                );
            }
        }
    }

    #[tokio::test]
    async fn edit_proc_self_mem_denied() {
        let dir = tempfile::tempdir().unwrap();
        let edit = AccessKind::Edit("/proc/self/mem".to_owned());
        assert!(private(edit, None, None, dir.path()).await.is_some());
        // An `apply_patch`: the access is a description, the targets are judged.
        let targets = ["ok.txt".to_owned(), "/proc/self/mem".to_owned()];
        let patch = AccessKind::Edit("ok.txt, /proc/self/mem".to_owned());
        assert!(
            private(patch.clone(), None, Some(&targets), dir.path())
                .await
                .is_some()
        );
        assert!(
            private(patch, None, Some(&targets[..1]), dir.path())
                .await
                .is_none()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn edit_new_file_through_link_judged_at_target() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(other.path(), dir.path().join("elsewhere")).unwrap();
        let edit = |p: &str| AccessKind::Edit(p.to_owned());
        // A new file in new nested directories, and through a link to an ordinary directory, is still writable.
        for path in ["new/nested/dir/file.txt", "elsewhere/new.txt"] {
            assert!(
                private(edit(path), None, None, dir.path()).await.is_none(),
                "{path}"
            );
        }
        #[cfg(target_os = "linux")]
        {
            std::os::unix::fs::symlink("/proc/self", dir.path().join("link")).unwrap();
            assert!(
                private(edit("link/mem"), None, None, dir.path())
                    .await
                    .is_some()
            );
        }
    }

    /// R-4 (b): a single-file Edit is also judged as the edit tools open it (`resolve_model_path` expands `~` to the
    /// home), so a `~` folder in the cwd cannot make a climb to `/proc/self/mem` look like a workspace path.
    #[tokio::test]
    async fn edit_tilde_dotdot_judged_as_the_editor_opens_it() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path().join("a/b/c/d/e/f");
        std::fs::create_dir_all(cwd.join("~")).unwrap();
        let edit = AccessKind::Edit("~/../../../../../proc/self/mem".to_owned());
        assert!(private(edit, None, None, &cwd).await.is_some());
    }

    /// R-27(2) fixture: links in `cwd` that reach a process's private state only at an inner hop, with the path a
    /// tool names through each: `/proc/self/fd/N` of a live and of an unlinked file, a child's `cwd` and `root`, and
    /// `/proc/self` then `fd/N` (each followed to its end, these name an ordinary file); plus a link to a child's
    /// `environ` (private at its end, a control). `allowed` names links to readable places. Dropping it ends the child.
    #[cfg(target_os = "linux")]
    pub(crate) struct ProcLinks {
        pub(crate) denied: Vec<String>,
        pub(crate) allowed: Vec<String>,
        _files: [std::fs::File; 2],
        child: std::process::Child,
    }

    #[cfg(target_os = "linux")]
    impl Drop for ProcLinks {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    #[cfg(target_os = "linux")]
    #[allow(
        clippy::disallowed_methods,
        reason = "test fixture: a `sleep` child gives a /proc/<pid> to link to; Drop kills and waits for it"
    )]
    pub(crate) fn proc_links(cwd: &Path) -> ProcLinks {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::symlink;
        let home = cwd.join("child-home");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::write(home.join("x.txt"), "k").unwrap();
        std::fs::write(cwd.join("live.key"), "k").unwrap();
        std::fs::write(cwd.join("gone.key"), "k").unwrap();
        let files = [
            std::fs::File::open(cwd.join("live.key")).unwrap(),
            std::fs::File::open(cwd.join("gone.key")).unwrap(),
        ];
        std::fs::remove_file(cwd.join("gone.key")).unwrap();
        let child = std::process::Command::new("sleep")
            .arg("120")
            .current_dir(&home)
            .spawn()
            .unwrap();
        let pid = child.id();
        let (live, gone) = (files[0].as_raw_fd(), files[1].as_raw_fd());
        for (link, target) in [
            ("live", format!("/proc/self/fd/{live}")),
            ("gone", format!("/proc/self/fd/{gone}")),
            ("child-cwd", format!("/proc/{pid}/cwd")),
            ("child-root", format!("/proc/{pid}/root")),
            ("child-env", format!("/proc/{pid}/environ")),
            ("self", "/proc/self".to_owned()),
            ("mtab", "/etc/mtab".to_owned()),
            ("status", "/proc/self/status".to_owned()),
        ] {
            symlink(target, cwd.join(link)).unwrap();
        }
        ProcLinks {
            denied: [
                "live".to_owned(),
                "gone".to_owned(),
                "child-cwd/x.txt".to_owned(),
                "child-root/etc/hostname".to_owned(),
                "child-env".to_owned(),
                format!("self/fd/{live}"),
            ]
            .into(),
            allowed: ["mtab", "status", "self/status", "live.key"]
                .map(str::to_owned)
                .into(),
            _files: files,
            child,
        }
    }

    /// R-27(2) (Astra High): a link is judged at every hop, not only at its end, for a listed read in both
    /// resolutions, a bare read, a grep root and an edit; links to readable places still pass.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn links_through_a_process_descriptor_are_denied_at_every_hop() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();
        let links = proc_links(&cwd);
        for (paths, denied) in [(&links.denied, true), (&links.allowed, false)] {
            for path in paths {
                let mut verdicts = Vec::new();
                for resolution in [ReadResolution::ModelPath, ReadResolution::Literal] {
                    let targets = ReadTargets {
                        paths: vec![path.clone()],
                        resolution,
                    };
                    verdicts.push(private(read(path), Some(&targets), None, &cwd).await);
                }
                verdicts.push(private(read(path), None, None, &cwd).await);
                let grep = AccessKind::Grep {
                    path: Some(path.clone()),
                    glob: None,
                };
                verdicts.push(private(grep, None, None, &cwd).await);
                verdicts.push(private(AccessKind::Edit(path.clone()), None, None, &cwd).await);
                for (i, verdict) in verdicts.iter().enumerate() {
                    assert_eq!(verdict.is_some(), denied, "{path} access #{i}: {verdict:?}");
                }
            }
        }
    }

    /// R-27(2): the Fuigo reader's look-alike-name fallback opens the on-disk name it finds, links not followed; a
    /// link found that way is judged at every hop too.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_look_alike_name_link_is_judged_at_every_hop() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dunce::canonicalize(dir.path()).unwrap();
        let _links = proc_links(&cwd);
        let fd = std::fs::read_link(cwd.join("live")).unwrap();
        std::os::unix::fs::symlink(fd, cwd.join("my\u{202F}key")).unwrap();
        let targets = ReadTargets {
            paths: vec!["my key".to_owned()],
            resolution: ReadResolution::ModelPath,
        };
        assert!(
            private(read("my key"), Some(&targets), None, &cwd)
                .await
                .is_some()
        );
    }

    #[test]
    fn preflight_reports_gate_state_coherently() {
        let policy = policy();
        let cwd = Path::new("/work");
        let bash = |cmd: &str| AccessKind::Bash(cmd.to_owned());

        // Fail-closed Ask in auto: classified; Block denies within budget; trigger follows classifier outcome.
        let deferred = GatePreflight::evaluate(Some(&policy), &bash("echo \"$(date)\""), cwd, true);
        assert!(deferred.policy_forced_prompt());
        assert!(deferred.admits_auto_classifier());
        assert!(deferred.defers_gate_ask());
        assert_eq!(
            deferred.prompt_trigger(Some(reasons::AUTO_CLASSIFIER_DENY)),
            Some(reasons::AUTO_CLASSIFIER_DENY)
        );

        // Same request outside auto mode: nothing admits the classifier and the gate label is the trigger
        let ask_mode =
            GatePreflight::evaluate(Some(&policy), &bash("echo \"$(date)\""), cwd, false);
        assert!(ask_mode.policy_forced_prompt());
        assert!(!ask_mode.admits_auto_classifier());
        assert!(!ask_mode.defers_gate_ask());
        assert_eq!(
            ask_mode.prompt_trigger(None),
            Some(reasons::BASH_COMMAND_GATE_ASK)
        );

        // Rule-match Ask in auto mode stays binding with its gate label; a rule match never defers, even alongside a fail-closed floor
        let rule_match = GatePreflight::evaluate(
            Some(&policy),
            &bash("echo hi && git push origin main"),
            cwd,
            true,
        );
        assert!(!rule_match.admits_auto_classifier());
        assert!(!rule_match.defers_gate_ask());
        assert_eq!(
            rule_match.prompt_trigger(None),
            Some(reasons::BASH_COMMAND_GATE_ASK)
        );

        // No policy at all: inert preflight.
        let inert = GatePreflight::evaluate(None, &bash("echo hi"), cwd, true);
        assert!(inert.policy_decision().is_none());
        assert!(inert.admits_auto_classifier());
        assert!(!inert.defers_gate_ask());
        assert_eq!(inert.prompt_trigger(None), None);
    }

    #[test]
    #[cfg(unix)]
    fn native_unresolvable_symlink_forces_shell_prompt() {
        use std::os::unix::fs::symlink;

        let ws = tempfile::tempdir().unwrap();
        symlink(ws.path().join("b"), ws.path().join("a")).unwrap();
        symlink(ws.path().join("a"), ws.path().join("b")).unwrap();

        let restricted = CompiledPolicy::new(PermissionConfig::new(vec![PermissionRule {
            action: RuleAction::Deny,
            tool: ToolFilter::Edit,
            pattern: Some("**/unrelated/**".into()),
            pattern_mode: PatternMode::Glob,
        }]));
        let access = AccessKind::Edit("a".into());
        let preflight = GatePreflight::evaluate(Some(&restricted), &access, ws.path(), false);
        assert!(
            matches!(preflight.policy_decision(), Some(Decision::Ask)),
            "expected Ask for unresolvable native symlink"
        );
        assert!(
            preflight.shell_forced_prompt(),
            "expected shell_forced_prompt for YOLO"
        );
        assert_eq!(preflight.prompt_trigger(None), Some(reasons::POLICY_ASK));

        // WHY: Grep-only rules are outside has_file_restrictions but still fail closed.
        let grep_only = CompiledPolicy::new(PermissionConfig::new(vec![PermissionRule {
            action: RuleAction::Deny,
            tool: ToolFilter::Grep,
            pattern: Some("**/unrelated/**".into()),
            pattern_mode: PatternMode::Glob,
        }]));
        let grep_access = AccessKind::Grep {
            path: Some("a".into()),
            glob: None,
        };
        let grep_preflight =
            GatePreflight::evaluate(Some(&grep_only), &grep_access, ws.path(), false);
        assert!(matches!(
            grep_preflight.policy_decision(),
            Some(Decision::Ask)
        ));
        assert!(grep_preflight.shell_forced_prompt());

        let open = CompiledPolicy::new(PermissionConfig::new(vec![]));
        let open_preflight = GatePreflight::evaluate(Some(&open), &access, ws.path(), false);
        assert!(open_preflight.policy_decision().is_none());
        assert!(!open_preflight.shell_forced_prompt());
    }
}
