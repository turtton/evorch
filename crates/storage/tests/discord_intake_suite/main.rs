//! Storage contracts for Discord candidates and notices and for the GitHub intake bindings and
//! notices, candidates, replies and comments.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

mod discord_candidates;
mod discord_notices;
mod github_binding_state;
mod github_candidates;
mod github_comments;
mod github_notices;
mod github_replies;
