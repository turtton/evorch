//! The entry signal mask and the restart model of the in-process predecessors the cold
//! scenarios build. The harness-to-product exec stand-in that lived here was removed with the
//! product planned restart (todo 43).
#[path = "../restart_model.rs"]
pub mod restart_model;
#[path = "../signal_entry.rs"]
pub mod signal_entry;
