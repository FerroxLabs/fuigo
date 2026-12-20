//! `/fork`: branch the current session into a peer top-level agent.
//!
//! The command parses optional flags (`--worktree`, `--no-worktree`, `--at N`) and an optional free-form directive.
//! It returns [`Action::Fork`](crate::app::actions::Action::Fork) carrying a [`ForkArgs`] payload.
//! The placeholder construction, modal routing, and effect emission live in `dispatch::dispatch_fork`.
//! The fork itself is dispatched in `dispatch_fork_resolved`, after the worktree question is resolved and the placeholder spawn succeeds.

use crate::app::actions::Action;
use crate::slash::command::{CommandExecCtx, CommandResult, SlashCommand, slash_meta};

/// [`parse_fork_args`] returns this, and [`Action::Fork`](crate::app::actions::Action::Fork) carries it to the dispatcher.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ForkArgs {
    /// `None`        -> open the worktree question modal (the user is
    ///                  asked every time; the choice is never persisted).
    /// `Some(true)`  -> force worktree, skipping the modal.
    /// `Some(false)` -> force no-worktree, skipping the modal.
    pub worktree_override: Option<bool>,
    /// Optional first prompt for the new session. Whitespace-trimmed.
    /// `None` when the user typed `/fork` (with or without flags) and no directive text; the new agent then opens with no first prompt.
    pub directive: Option<String>,
    /// `--at N`: keep turns 1..=N (1-based, the count `shell_prompt_index_at` derives, plus one). `None` forks the whole session.
    pub at_turn: Option<usize>,
}

/// Parse the raw argument string after `/fork`.
///
/// Recognised flags appear at the start; everything after the last flag is the directive.
/// An unknown flag is treated as the start of the directive, so `/fork --foo bar` becomes the directive `--foo bar`.
/// The args are user-typed text, and a directive that happens to begin with `--` must not be rejected.
///
/// Errors:
/// - `--worktree` and `--no-worktree` cannot both appear.
/// - `--at` needs a turn number of 1 or more, and may appear once. The upper bound is checked by the dispatcher.
pub fn parse_fork_args(args: &str) -> Result<ForkArgs, String> {
    let mut worktree_override: Option<bool> = None;
    let mut at_turn: Option<usize> = None;
    let mut rest = args.trim_start();

    while !rest.is_empty() {
        let (flag, after) = match rest.split_once(char::is_whitespace) {
            Some(parts) => parts,
            None => (rest, ""),
        };
        match flag {
            "--worktree" => {
                if worktree_override == Some(false) {
                    return Err("--worktree and --no-worktree are mutually exclusive".into());
                }
                if worktree_override == Some(true) {
                    return Err("--worktree specified twice".into());
                }
                worktree_override = Some(true);
                rest = after.trim_start();
            }
            "--no-worktree" => {
                if worktree_override == Some(true) {
                    return Err("--worktree and --no-worktree are mutually exclusive".into());
                }
                if worktree_override == Some(false) {
                    return Err("--no-worktree specified twice".into());
                }
                worktree_override = Some(false);
                rest = after.trim_start();
            }
            "--at" => {
                let bad = || "--at must be a turn number of 1 or more".to_string();
                let (n, after) = match after.trim_start().split_once(char::is_whitespace) {
                    Some(parts) => parts,
                    None => (after.trim_start(), ""),
                };
                if at_turn.is_some() {
                    return Err("--at specified twice".into());
                }
                at_turn = Some(
                    n.parse::<usize>()
                        .ok()
                        .filter(|&n| n >= 1)
                        .ok_or_else(bad)?,
                );
                rest = after.trim_start();
            }
            _ => break,
        }
    }

    let directive = if rest.is_empty() {
        None
    } else {
        Some(rest.to_string())
    };
    Ok(ForkArgs {
        worktree_override,
        directive,
        at_turn,
    })
}

pub struct ForkCommand;

impl SlashCommand for ForkCommand {
    slash_meta! {
        name: "fork",
        description: "Branch the current session into a peer agent",
        usage: "/fork [--worktree|--no-worktree] [--at N] [directive]",
        takes_args: true,
        args_required: false,
        session_scoped: true,
        arg_placeholder: "[directive]",
    }

    fn run(&self, _ctx: &mut CommandExecCtx, args: &str) -> CommandResult {
        match parse_fork_args(args) {
            Ok(parsed) => CommandResult::Action(Action::Fork(parsed)),
            Err(msg) => CommandResult::Error(msg),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acp::model_state::ModelState;

    // -- parse_fork_args ---------------------------------------------------

    #[test]
    fn parse_empty_returns_none_directive_and_no_override() {
        let parsed = parse_fork_args("").expect("empty args parse");
        assert_eq!(parsed.worktree_override, None);
        assert_eq!(parsed.directive, None);
    }

    #[test]
    fn parse_directive_only_returns_directive_with_no_override() {
        let parsed =
            parse_fork_args("explore the rate-limit hypothesis").expect("directive-only parse");
        assert_eq!(parsed.worktree_override, None);
        assert_eq!(
            parsed.directive.as_deref(),
            Some("explore the rate-limit hypothesis")
        );
    }

    #[test]
    fn parse_worktree_flag_alone_sets_override_true() {
        let parsed = parse_fork_args("--worktree").expect("--worktree alone parse");
        assert_eq!(parsed.worktree_override, Some(true));
        assert_eq!(parsed.directive, None);
    }

    #[test]
    fn parse_no_worktree_flag_alone_sets_override_false() {
        let parsed = parse_fork_args("--no-worktree").expect("--no-worktree alone parse");
        assert_eq!(parsed.worktree_override, Some(false));
        assert_eq!(parsed.directive, None);
    }

    #[test]
    fn parse_worktree_flag_with_directive_sets_both() {
        let parsed = parse_fork_args("--worktree investigate the bug")
            .expect("--worktree + directive parse");
        assert_eq!(parsed.worktree_override, Some(true));
        assert_eq!(parsed.directive.as_deref(), Some("investigate the bug"));
    }

    #[test]
    fn parse_no_worktree_flag_with_directive_sets_both() {
        let parsed =
            parse_fork_args("--no-worktree quick fix").expect("--no-worktree + directive parse");
        assert_eq!(parsed.worktree_override, Some(false));
        assert_eq!(parsed.directive.as_deref(), Some("quick fix"));
    }

    #[test]
    fn parse_worktree_then_no_worktree_is_mutual_exclusion_error() {
        let err = parse_fork_args("--worktree --no-worktree x")
            .expect_err("conflicting flags must error");
        assert!(
            err.contains("mutually exclusive"),
            "error should explain mutual exclusion: {err}"
        );
    }

    #[test]
    fn parse_no_worktree_then_worktree_is_mutual_exclusion_error() {
        let err = parse_fork_args("--no-worktree --worktree x")
            .expect_err("conflicting flags must error");
        assert!(
            err.contains("mutually exclusive"),
            "error should explain mutual exclusion: {err}"
        );
    }

    #[test]
    fn parse_worktree_repeated_returns_error() {
        let err = parse_fork_args("--worktree --worktree foo")
            .expect_err("duplicate --worktree must error");
        assert!(
            err.contains("twice"),
            "error should mention duplicate: {err}"
        );
    }

    #[test]
    fn parse_at_turn_with_directive() {
        let parsed = parse_fork_args("--at 3 explore").expect("--at parse");
        assert_eq!(parsed.at_turn, Some(3));
        assert_eq!(parsed.directive.as_deref(), Some("explore"));
    }

    #[test]
    fn parse_at_turn_combines_with_worktree_flags_in_any_order() {
        let a = parse_fork_args("--worktree --at 2").expect("worktree then at");
        assert_eq!((a.worktree_override, a.at_turn), (Some(true), Some(2)));
        let b = parse_fork_args("--at 2 --worktree").expect("at then worktree");
        assert_eq!((b.worktree_override, b.at_turn), (Some(true), Some(2)));
    }

    #[test]
    fn parse_at_twice_is_an_error() {
        let err = parse_fork_args("--at 2 --at 3").expect_err("duplicate --at must error");
        assert!(err.contains("twice"), "{err}");
    }

    #[test]
    fn parse_at_turn_rejects_bare_zero_text_and_negative() {
        for bad in ["--at", "--at 0", "--at x", "--at -1"] {
            let err = parse_fork_args(bad).expect_err(bad);
            assert!(err.contains("--at must be a turn number"), "{bad}: {err}");
        }
    }

    #[test]
    fn parse_leading_whitespace_is_trimmed_before_flag_lookup() {
        let parsed = parse_fork_args("   --worktree foo bar").expect("leading whitespace allowed");
        assert_eq!(parsed.worktree_override, Some(true));
        assert_eq!(parsed.directive.as_deref(), Some("foo bar"));
    }

    #[test]
    fn parse_unknown_token_is_treated_as_directive_start() {
        // Conservative behaviour: a bareword that isn't a recognised flag becomes the directive
        // `/fork --foo bar` is not rejected as a typo; the model receives `--foo bar` as its first prompt
        let parsed = parse_fork_args("--foo bar").expect("unknown flag parse");
        assert_eq!(parsed.worktree_override, None);
        assert_eq!(parsed.directive.as_deref(), Some("--foo bar"));
    }

    #[test]
    fn parse_extra_whitespace_between_flag_and_directive_is_trimmed() {
        let parsed =
            parse_fork_args("--worktree    investigate").expect("extra whitespace allowed");
        assert_eq!(parsed.worktree_override, Some(true));
        assert_eq!(parsed.directive.as_deref(), Some("investigate"));
    }

    // -- ForkCommand SlashCommand impl ------------------------------------

    fn make_ctx(models: &ModelState) -> CommandExecCtx<'_> {
        let bundle = Box::leak(Box::new(crate::app::bundle::BundleState::default()));
        CommandExecCtx {
            models,
            session_id: None,
            bundle_state: bundle,
            screen_mode: crate::app::ScreenMode::Inline,
            billing_surface_visible: true,
            usage_command_visible: true,
            pager_state: crate::settings::PagerLocalSnapshot {
                multiline_mode: false,
                yolo_mode: false,
                ..crate::settings::PagerLocalSnapshot::default()
            },
        }
    }

    #[test]
    fn run_no_args_returns_fork_action_with_default_args() {
        let models = ModelState::default();
        let mut ctx = make_ctx(&models);
        let cmd = ForkCommand;
        match cmd.run(&mut ctx, "") {
            CommandResult::Action(Action::Fork(args)) => {
                assert_eq!(args.worktree_override, None);
                assert_eq!(args.directive, None);
            }
            other => panic!("expected Action(Fork(..)), got {other:?}"),
        }
    }

    #[test]
    fn run_worktree_with_directive_returns_action_carrying_both() {
        let models = ModelState::default();
        let mut ctx = make_ctx(&models);
        let cmd = ForkCommand;
        match cmd.run(&mut ctx, "--worktree fix the test") {
            CommandResult::Action(Action::Fork(args)) => {
                assert_eq!(args.worktree_override, Some(true));
                assert_eq!(args.directive.as_deref(), Some("fix the test"));
            }
            other => panic!("expected Action(Fork(..)), got {other:?}"),
        }
    }

    #[test]
    fn run_conflicting_flags_returns_error_result() {
        let models = ModelState::default();
        let mut ctx = make_ctx(&models);
        let cmd = ForkCommand;
        match cmd.run(&mut ctx, "--worktree --no-worktree") {
            CommandResult::Error(msg) => {
                assert!(msg.contains("mutually exclusive"), "got: {msg}");
            }
            other => panic!("expected Error, got {other:?}"),
        }
    }

    #[test]
    fn run_at_flag_returns_action_carrying_turn() {
        let models = ModelState::default();
        let mut ctx = make_ctx(&models);
        let cmd = ForkCommand;
        match cmd.run(&mut ctx, "--at 5") {
            CommandResult::Action(Action::Fork(args)) => assert_eq!(args.at_turn, Some(5)),
            other => panic!("expected Action(Fork(..)), got {other:?}"),
        }
    }

    #[test]
    fn metadata_matches_design() {
        let cmd = ForkCommand;
        assert_eq!(cmd.name(), "fork");
        assert!(cmd.takes_args(), "/fork accepts args");
        assert!(!cmd.args_required(), "/fork allows no args");
        assert_eq!(cmd.arg_placeholder(), Some("[directive]"));
    }
}
