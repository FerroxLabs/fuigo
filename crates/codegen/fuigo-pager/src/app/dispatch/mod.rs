//! Synchronous state dispatch.
//! It takes an [`Action`](crate::app::actions::Action), mutates application state, and returns [`Effect`](crate::app::actions::Effect)s.
//!
//! **Invariants:**
//! - This module never touches the terminal, network, or filesystem.
//! - All mutations are synchronous and deterministic.
//! - Async work is described as [`Effect`](crate::app::actions::Effect) values, not executed.
//! - This makes dispatch fully testable without tokio or a terminal.
//!
//! Imports in this tree use at most one `super::` hop (absolute `crate::` paths otherwise); tests/ shares a fixture prelude via `use super::*;`.

mod auth;
mod billing;
mod cta;
mod ctx;
mod dashboard;
mod dashboard_telemetry;
pub(crate) mod external_editor;
mod import_claude;
mod interject;
mod jump;
mod modes;
pub(crate) mod notes;
mod peer;
mod permissions;
pub(super) mod prompt;
mod queue;
mod rewind;
mod router;
mod session;
mod settings;
mod status;
mod task_result;
mod transcript;
mod turn;
mod voice;

pub(crate) use auth::scrollback_has_recent_disk_full;
pub(in crate::app) use auth::scrollback_has_recent_error_banner;
pub(crate) use billing::{
    CREDIT_LIMIT_RETRY_OPTION_ID, UPSELL_URL_PAYG, UPSELL_URL_UPGRADE, is_credit_limit_error,
};
pub(crate) use dashboard::{
    answer_front_permission, cancel_session, enqueue_user_prompt, stop_session,
};
pub(crate) use modes::{
    downgrade_displayed_auto_if_gated, effective_auto, note_window_changed, put_back_in_prompt_box,
    put_back_unapplied_save, settle_queue_take_backs,
};
#[cfg(test)]
pub(crate) use notes::FEEDBACK_QUESTION_LABEL;
pub(crate) use notes::FEEDBACK_TRACE_UPLOAD_TIMEOUT_MS;
pub(crate) use notes::{recap_unavailable_toast, scrollback_has_user_messages};
pub(crate) use permissions::resolve_permission_queue_transition;
pub(crate) use prompt::dispatch_initial_prompt;
pub(crate) use prompt::runs_locally;
pub(in crate::app) use prompt::{
    present_export_copy_tip, show_small_screen_tip, show_ssh_wrap_tip,
};
pub(super) use queue::{
    apply_turn_start_shim, arm_send_now_and_paint, dispatch_confirmed_send_now,
    maybe_drain_queue_and_note_peek, note_peek_page_flip, shim_renders_own_user_block,
    stopped_server_queue,
};
pub(in crate::app) use rewind::{find_user_prompt_entry_for_shell_index, shell_prompt_index_at};
pub(crate) use router::{dispatch, flush_image_notices};
pub(crate) use session::lifecycle::{
    abandon_unused_home_session, create_session_from, keep_session_a_phone_used,
    maybe_create_home_session, reveal_home_session_for_peer_delivery,
};
pub(crate) use session::load::{apply_reported_permission_mode, fail_agent_after_failed_reconnect};
pub(crate) use settings::ui::refresh_open_settings_modals;
pub(crate) use status::{commit_minimal_manual_update_notice, commit_minimal_update_notice};
pub(crate) use turn::{
    StaleKind, StaleRequestKey, cancel_resend_due, reconcile_overdue_cancels,
    reconcile_overdue_turn_ends, reconcile_turn_ends, stale_request_keys, turn_end_reconcile_due,
};
pub(crate) use voice::submit_voice_turn;

// Test-only consumers (cfg(test) mods elsewhere in the crate); a plain re-export trips -D unused-imports in the lib build
#[cfg(test)]
pub(crate) use ctx::{SwitchCause, switch_to_agent};
#[cfg(test)]
pub(crate) use settings::ui::{ROLLBACK_NO_ARM_TOAST, build_pager_snapshot};
#[cfg(test)]
pub(crate) use turn::{CANCEL_RESEND_GRACE, TURN_END_RECONCILE_GRACE};

#[cfg(test)]
mod tests;
