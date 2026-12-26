//! The host's tool catalog as a session saw it (the real MCP listing and the request's wire),
//! each held against the host's own specs.
use super::mock::Recorded;
use super::{BIG, FAIL, READ, SHOT, mcp_lists};
use serde_json::{Value, json};

pub fn sorted(mut list: Vec<Value>) -> Vec<Value> {
    list.sort_by_key(|tool| tool["name"].as_str().unwrap().to_owned());
    list
}

/// The tools as the MCP server lists them to the CLI, from the host's own tool specs.
pub fn mcp_tools(tools: &[providers::ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|tool| {
            json!({
                "name": tool.name,
                "description": tool.description,
                "inputSchema": tool.input_schema,
            })
        })
        .collect()
}

/// The host tools as the request's own catalog carries them, in the order the request lists them.
pub fn wire_catalog_in_order(request: &Recorded) -> Vec<Value> {
    request.body["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|tool| {
            let name = tool["name"].as_str()?.strip_prefix("mcp__evorch__")?;
            Some(json!({
                "name": name,
                "description": tool["description"],
                "inputSchema": tool["input_schema"],
            }))
        })
        .collect()
}

/// [`wire_catalog_in_order`], sorted by name: the set of tools, not their order.
pub fn wire_catalog(request: &Recorded) -> Vec<Value> {
    sorted(wire_catalog_in_order(request))
}

pub fn tool_use_ids(request: &Recorded) -> Vec<String> {
    request.body["messages"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|message| message["content"].as_array().cloned().unwrap_or_default())
        .filter(|block| block["type"] == "tool_use")
        .map(|block| block["id"].as_str().unwrap().to_owned())
        .collect()
}

/// A session's request carries the host's tools as the host's specs give them: the same names
/// and each fixture tool's description and schema (the wire lists them sorted).
pub fn assert_wire_carries(request: &Recorded, listed: &[Value]) {
    let names = |list: &[Value]| -> Vec<String> {
        list.iter()
            .map(|tool| tool["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let fixture_tools = |list: Vec<Value>| -> Vec<Value> {
        list.into_iter()
            .filter(|tool| [READ, SHOT, BIG, FAIL].contains(&tool["name"].as_str().unwrap()))
            .collect()
    };
    let wire = wire_catalog(request);
    let expected = sorted(listed.to_vec());
    assert_eq!(names(&wire), names(&expected));
    assert_eq!(fixture_tools(wire), fixture_tools(expected));
}

/// What the real MCP server listed to a session's CLI is the host's catalog (the one the host
/// had before the switch, in its order), and so is what the request of that session carries on
/// the wire: each compared with the host's own specs, not with the other.
pub fn assert_session_catalog(
    copy: &std::path::Path,
    session: &str,
    listed: &[Value],
    request: &Recorded,
) {
    let lists = mcp_lists(&copy.join("stage").join(session));
    assert!(
        !lists.is_empty(),
        "the CLI of {session} was listed the tools"
    );
    for list in &lists {
        assert_eq!(list, &Value::Array(listed.to_vec()), "{session}");
    }
    assert_wire_carries(request, listed);
}
