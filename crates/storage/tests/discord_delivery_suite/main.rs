//! Storage contracts for Discord threads, roles, replies and deletes.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

mod discord_deletes;
mod discord_replies;
mod discord_reply_input;
mod discord_role_origins;
mod discord_roles;
mod discord_threads;
