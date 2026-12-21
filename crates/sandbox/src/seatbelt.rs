//! The Seatbelt (`sandbox-exec`) tool sandbox backend for macOS (ADR 0052).
//!
//! So far only the pure profile compiler exists. It builds on every Unix, so its
//! precedence, quoting and size rules are tested on Linux as well; no launch path
//! uses it yet.

mod profile;

pub use profile::{SeatbeltProfile, system_arg_max};
