//! The pager's side of phone remote control (W-REMOTE 3.4, lane REM/R3). The phone is not an ACP client: it reaches
//! only the verbs of [`endpoint`], which call the same cores as the dashboard.

pub(crate) mod endpoint;
pub(crate) mod mirror;
pub(crate) mod pairing_view;
pub(crate) mod push;
pub(crate) mod remote;

#[cfg(test)]
#[path = "tests/xpeer.rs"]
mod xpeer_tests;
