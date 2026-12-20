//! The stage 2 measurement harness (ADR 0048, stage 2): the fixed inputs, the budget that is
//! reserved before every send, the judgement of the two-session cache check, the stop rules and
//! the private sheet each send is written to before and after.
//!
//! Nothing in the product starts it. A measurement is started by a person who names the
//! dedicated profile, the account it must be and the question that allowed this run; without
//! all of them nothing is launched ([`plan::Start`]). It talks to the service only through the
//! product client of the SDK backend, so what it measures is what a run would do.

pub mod budget;
#[cfg(unix)]
pub mod driver;
pub mod fixture;
pub mod judge;
#[cfg(unix)]
pub mod plan;
#[cfg(all(test, unix))]
mod rehearsal;
#[cfg(unix)]
pub mod sheet;
#[cfg(unix)]
pub mod startfile;
pub mod stop;
#[cfg(unix)]
pub mod workdir;
