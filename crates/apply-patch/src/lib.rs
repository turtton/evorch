// Derived from OpenAI Codex (https://github.com/openai/codex):
// `codex-rs/apply-patch/src/lib.rs`
// at revision 7c568b331b9e0810ae7164f4bd680cec5f69f2fc
// (Apache-2.0, Copyright 2025 OpenAI).
// Modified by the evorch authors: argument and error types and application
// semantics were adapted to a synchronous plan/commit API; parts moved to
// error.rs and apply.rs.
// See UPSTREAM.md and the root NOTICE.

//! Codex-compatible `apply_patch`: parsing, target resolution, and a synchronous
//! plan/commit application engine.
//!
//! Ported from `openai/codex` `codex-rs/apply-patch`; see `UPSTREAM.md` for the
//! source revision and the intentional differences.

mod apply;
mod error;
mod file_update;
mod fs;
mod parser;
mod seek_sequence;
mod streaming_parser;
mod targets;
mod text_file;
pub mod tool_contract;

pub use apply::{
    Applied, AppliedChange, ApplyError, ChangeKind, CommitFailure, Plan, apply_patch, plan,
    plan_with,
};
pub use error::ApplyPatchError;
pub use error::ErrorClass;
pub use error::IoError;
pub use error::ParseError;
pub use error::TargetsError;
pub use fs::{FileContents, PatchFs, Probe, StdFs, TargetRole};
pub use parser::Hunk;
pub use parser::UpdateFileChunk;
pub use parser::parse_patch;
pub use streaming_parser::StreamingPatchParser;
pub use targets::PatchTarget;
pub use targets::TargetKind;
pub use targets::targets;
pub use targets::targets_raw;

/// Both the raw PATCH argument to `apply_patch` as well as the PATCH argument
/// parsed into hunks.
#[derive(Debug, PartialEq)]
pub struct ApplyPatchArgs {
    pub patch: String,
    pub hunks: Vec<Hunk>,
    pub environment_id: Option<String>,
}

/// Preview the exact resulting text of an update to a user-selected buffer.
/// This does no filesystem I/O. The caller chooses the destination separately.
pub fn preview_update(
    source: &str,
    name: &str,
    chunks: &[UpdateFileChunk],
) -> Result<String, ApplyPatchError> {
    file_update::derive_new_contents_from_chunks(source, name, chunks)
}
