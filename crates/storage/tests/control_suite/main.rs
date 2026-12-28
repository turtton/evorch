//! Storage contracts for admin audit, management compare-and-swap and recovery control.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

mod admin_audit;
mod management_cas;
mod recovery_06a;
mod recovery_06b;
