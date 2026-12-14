//! The words a user reads when a run is refused before it starts because the provider it would
//! use is not set up. They live here, in one place, because the refusal is shown in several
//! (a thread's error row, the Settings assistant's refusal, a lane's report and a lane's start
//! block) and the wording is user-facing text that is approved separately from the behavior:
//! replacing it is an edit of this file only. The wording is the approved M4 of the Claude Agent
//! SDK sign-in mocks (PR-A set).

/// Why `profile` is not set up for the Claude Agent SDK backend. This is the reason a profile's
/// client reports, the Settings assistant's refusal and the reason a lane's start is held with.
#[must_use]
pub fn sdk_not_set_up(profile: &str) -> String {
    format!("{profile} is not set up for the Claude Agent SDK backend (see docs/providers.md).")
}

/// What a thread's error row says when a run is refused with `reason` (see [`sdk_not_set_up`]).
#[must_use]
pub fn run_refusal(reason: &str) -> String {
    format!("{reason} Nothing was sent.")
}

/// The summary of the report a lane's chat gets when its saved run was refused for a missing
/// set-up (reason code `setup_required`). The lane is not retried: a human resumes it.
pub const LANE_SETUP_REQUIRED_SUMMARY: &str = "This lane's provider is not set up for the Claude Agent SDK backend (see docs/providers.md). Set it up, then resume from the lane chat.";

/// The prefix of the reason that blocks the start of a lane that has not started yet.
pub const LANE_START_BLOCKED_PREFIX: &str = "setup_required";
