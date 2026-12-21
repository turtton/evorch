//! The words a user reads when a run is refused before it starts because the provider it would
//! use cannot serve it until the user acts. They live here, in one place, because the refusal is
//! shown in several (a thread's error row, the Settings assistant's refusal, a lane's report and
//! a lane's start block) and the wording is user-facing text that is approved separately from the
//! behavior: replacing it is an edit of this file only. The wording is the approved M4 of the
//! Claude Agent SDK sign-in mocks (PR-C set).

/// Why `profile` cannot serve a run: its Claude sign-in has not been made. This is the reason a
/// profile's client reports, the Settings assistant's refusal and the reason a lane's start is
/// held with.
#[must_use]
pub fn sign_in_required(profile: &str) -> String {
    format!(
        "{profile} needs a Claude sign-in: Settings › Model Settings › Providers › {profile} › Sign in."
    )
}

/// Why `profile` cannot serve a run when its saved sign-in cannot be used (its record of the
/// account is gone or unreadable): signing in again would not repair it, a new provider does.
#[must_use]
pub fn sign_in_unusable(profile: &str) -> String {
    format!(
        "{profile}'s saved Claude sign-in cannot be used: Settings › Model Settings › Providers › Add a new provider to sign in."
    )
}

/// The Windows package cannot yet give Claude Code its required restricted network.
#[cfg(windows)]
pub const WINDOWS_SDK_UNAVAILABLE: &str = "This Windows Core cannot isolate Claude subscription sign-in and restrict its network access. Claude API uses a separate key and billing.";

/// Why `profile` cannot serve a run in a build that carries no Claude Code for the Agent SDK
/// backend, or on a system it does not run on.
#[must_use]
pub fn sign_in_unavailable(profile: &str) -> String {
    #[cfg(windows)]
    return format!("{profile} cannot sign in to Claude here. {WINDOWS_SDK_UNAVAILABLE}");
    #[cfg(not(windows))]
    format!(
        "{profile} cannot sign in to Claude here: it needs the Nix build of evorch on Linux x86_64."
    )
}

/// Why `profile` cannot serve a run: the Agent SDK backend has no way to start for it (the
/// reason of a client built without the material a managed profile needs).
#[must_use]
pub fn sdk_not_set_up(profile: &str) -> String {
    sign_in_unavailable(profile)
}

/// What a thread's error row says when a run is refused with `reason`.
#[must_use]
pub fn run_refusal(reason: &str) -> String {
    reason.to_owned()
}

/// The summary of the report a lane's chat gets when its saved run was refused for a missing
/// set-up (reason code `setup_required`). The lane is not retried: a human resumes it.
#[cfg(windows)]
pub const LANE_SETUP_REQUIRED_SUMMARY: &str = "Windows Core cannot run this lane's Claude subscription with restricted network access. The lane needs a Core that supports Claude subscriptions.";

#[cfg(not(windows))]
pub const LANE_SETUP_REQUIRED_SUMMARY: &str =
    "This lane's provider needs a Claude sign-in. Sign in, then resume from the lane chat.";

/// The prefix of the reason that blocks the start of a lane that has not started yet.
pub const LANE_START_BLOCKED_PREFIX: &str = "setup_required";
