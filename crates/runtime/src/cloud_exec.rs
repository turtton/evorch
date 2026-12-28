//! The core side of remote execution in cloud lanes (ADR 0056). No product path uses it yet.

mod journal;
mod view;

pub use journal::StoreJournal;
pub use view::journal_view;
