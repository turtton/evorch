//! Services composed into the core: federation, pull requests and artifacts.
#[path = "../support/federation_fake.rs"]
mod fake;

#[path = "../support/federation_lead.rs"]
mod lead;

mod federation_e2e;
mod federation_local;
mod pull_requests_core;
mod renderer_artifacts;
