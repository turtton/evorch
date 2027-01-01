//! Shared restart client seams; no implicit replay or resume.
//!
//! Everything here is surface independent (CLI and desktop use it) and holds
//! no clock, no task and no connection of its own:
//!
//! * [`confirmation`] – the proof every irreversible command needs.
//! * [`intent`] – the error a recovery intent returns.
//! * [`recovery`] – Q1/Q2 discard, release and resume, bound to what was shown.
//! * [`resume`] – after a restart the old cursor is discarded, a snapshot is
//!   read, and only then is a new subscription followed.
//! * [`session`] – typed wire calls. A command is sent once and never again.
//! * [`view`] – the wording of results, conflicts and audit trouble.
pub mod confirmation;
pub mod intent;
pub mod recovery;
pub mod resume;
pub mod session;
pub mod view;
