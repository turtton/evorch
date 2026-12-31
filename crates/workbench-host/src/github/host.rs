//! The GitHub intake host. Nothing composes one yet.

use std::path::Path;

/// The configuration of an intake run for `thread`, when the host in `dir` holds a current
/// GitHub intake there. No build holds one yet.
pub(crate) fn intake_config(_dir: &Path, _thread: &str) -> Option<runtime::RunConfig> {
    None
}
