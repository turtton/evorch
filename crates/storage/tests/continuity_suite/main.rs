//! Storage contracts for state that outlives a process: CLI continuity, conversation plan
//! links, question groups, renderer artifacts and scheduled reminders.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

mod cli_continuity;
mod conversation_plan_links;
mod question_groups;
mod renderer_artifact_index;
mod renderer_artifact_refs;
mod scheduled_reminders;
