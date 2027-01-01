//! Acceptance tests of cloud control: its pure decisions (S4 to S6 of U3b-3b), its actor
//! (S7 to S33), its destroys (the T scenarios of U3b-3c), its leases and auto sleep (the
//! T scenarios of U3b-4a-i), its use records and the destroy of unused environments (T30 to
//! T48).

mod absent;
mod auto_sleep;
mod classify;
mod deadlines;
mod destroy;
mod dispose;
mod ends;
mod expiry;
mod gate;
mod holds;
mod lease;
mod observe;
mod open;
mod ownership;
mod persist;
mod probe;
mod queue;
mod starts;
mod stop;
pub(super) mod support;
