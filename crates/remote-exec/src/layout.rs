//! The directory layout of an environment. Every path is relative to the environment's
//! root, which is where each exec starts: no exec sets a working directory.
//!
//! No path is trusted because the physical working directory matches. Each component that
//! matters is checked for being a symlink, by the scripts of [`crate::install`] and
//! [`crate::connect`] and again by the executor.

/// Everything this crate writes is below this directory.
pub const STATE_DIR: &str = ".evorch";
/// The project checkout, a real directory the environment's builder creates.
pub const CHECKOUT_DIR: &str = "project";
/// Reserved for the U3c-3 manifest seed (archive + staging tree); U2 never reads, writes, or
/// cleans it.
pub const SEED_DIR: &str = ".evorch/seed";
/// Sourced by the launcher before the executor starts, if present.
pub const ACTIVATION_FILE: &str = ".evorch/activation.sh";
pub const BIN_DIR: &str = ".evorch/bin";
pub const LEDGER_DIR: &str = ".evorch/ledger";
pub const TMP_DIR: &str = ".evorch/tmp";
pub const OUTPUT_DIR: &str = ".evorch/output";
pub const LOG_DIR: &str = ".evorch/log";
pub const ACTIVATION_LOG: &str = ".evorch/log/activation.log";
pub const EXECUTOR_LOG: &str = ".evorch/log/executor.log";

/// The executor inside a bundle directory.
pub const EXECUTOR_FILE: &str = "evorch-tool-executor";
/// The guard manifest inside a bundle directory.
pub const GUARD_MANIFEST_FILE: &str = "guard-bundle.json";
/// Written last: the bundle id, once every other file of the bundle is verified.
pub const READY_FILE: &str = "ready";

/// The directory of one content-addressed bundle.
#[must_use]
pub fn bundle_dir(bundle_id: &str) -> String {
    format!("{BIN_DIR}/{bundle_id}")
}

/// The result record of a call, as a path from the checkout.
#[must_use]
pub fn finish_record_from_checkout(call: &str) -> String {
    format!("../{LEDGER_DIR}/{call}.result")
}
