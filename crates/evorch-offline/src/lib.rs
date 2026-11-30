//! The local tools of `evorch` (ADR 0045 §20, 19b-C): offline maintenance, `inspect`,
//! `eval clean` and the benchmark. They are the part of the command line that needs the
//! database, the runtime or the sandbox in this process, so they live in a package of their
//! own that the `evorch` CLI does not link: the CLI starts the `evorch-offline` executable
//! beside it (see `evorch`'s `cli::offline`).
//!
//! The library exists for the integration tests of these tools; nothing else may depend on it
//! (`scripts/check-workbench-boundaries.sh`).

pub mod benchmark;
pub mod cli;
pub mod eval_clean;
pub mod headless;
pub mod inspect;
pub mod maintenance;
