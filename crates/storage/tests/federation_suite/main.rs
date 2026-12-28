//! Storage contracts for federation: the cluster journal, the local link and state references.
//!
//! One integration-test binary for the former per-file targets below; each
//! test is now named `<old_file>::<test>`.

#[path = "../support/federation_cluster.rs"]
mod federation_cluster;
#[path = "../support/federation_local.rs"]
mod federation_local;

mod federation;
mod federation_link;
mod federation_state_refs;
