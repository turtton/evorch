//! Integration-test view of `shared-test-support/`.
//!
//! The library's unit tests include the same module. It lives outside `tests/`
//! because a library unit that reads files under another target's directory is
//! checked by mtime and rebuilt in every new worktree.

#![allow(unused_imports)]

use ::runtime;
#[path = "../../shared-test-support/mod.rs"]
mod shared;

pub use shared::*;
#[allow(dead_code)]
#[path = "../../shared-test-support/restart_fixture.rs"]
mod restart_fixture;
pub use restart_fixture::{fixture_restart_metadata, inherited_fixture_proof};

/// A recorded request as the cache tests read it. The ordinary Codex form nests every function in
/// one `functions` namespace; what these tests prove is which definitions, descriptions and
/// schemas are sent, so the namespace's members are read as the `tools` list. The container
/// itself is still asserted here, and again by the wire tests and the mock's cache contract.
#[allow(dead_code)]
pub fn flat_tools_body(mut body: serde_json::Value) -> serde_json::Value {
    let Some(tools) = body
        .get_mut("tools")
        .and_then(serde_json::Value::as_array_mut)
    else {
        return body;
    };
    if tools
        .first()
        .is_some_and(|tool| tool["type"] == "namespace")
    {
        assert_eq!(tools.len(), 1, "one namespace holds every function");
        assert_eq!(tools[0]["name"], "functions");
        assert_eq!(tools[0]["description"], "");
        let members = tools[0]["tools"].take();
        assert!(
            members.as_array().is_some(),
            "a namespace holds a tool array"
        );
        body["tools"] = members;
    }
    body
}
