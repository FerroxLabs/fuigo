//! OSC 7501, the Program Status Protocol: tells the terminal whether Fuigo is working, waiting on the user or done.
//! Spec: <https://gist.github.com/mitchellh/7acae3abd8355c1c00287d67e96c913a>. Each report replaces the last one
//! completely, so `app` is in every report.

use crate::notifications::{progress, tmux};
use crate::terminal::TerminalContext;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramStatus {
    Working,
    /// A permission card is open.
    Blocked,
    Done,
    /// Not a state: removes the report, so none outlives the process.
    Clear,
}

/// The report for `status`, or `None` where the terminal is not known to accept it (the OSC 9;4 gate).
pub fn build_status_escape(status: ProgramStatus, ctx: &TerminalContext) -> Option<String> {
    if !progress::supports_progress_bar(ctx) {
        return None;
    }
    let sequence = match status {
        ProgramStatus::Working => "\x1b]7501;state=working:app=fuigo\x07",
        ProgramStatus::Blocked => "\x1b]7501;state=blocked:kind=permission:app=fuigo\x07",
        ProgramStatus::Done => "\x1b]7501;state=done:app=fuigo\x07",
        ProgramStatus::Clear => "\x1b]7501;state=clear\x07",
    };
    Some(if tmux::passthrough_available(ctx) {
        tmux::tmux_passthrough(sequence)
    } else {
        sequence.to_owned()
    })
}
