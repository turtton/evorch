//! The Orchestrator's `delegate` tool before the `module-fix` category, as the previous build sent
//! it, and what the successor must send instead.
//!
//! The previous definition is recorded (`fixtures/module-fix/predecessor-module-fix-delegate.json`,
//! one effective definition per model family). The successor's is derived from it by replacing
//! three Worker-branch strings with the constants below, which are written out here and not read
//! from the product, so a change of the product's wording fails these tests instead of following it.
#![allow(dead_code)]
pub mod plan_omit;
pub mod swap_model;

use providers::ToolSpec;
use serde_json::{Value, json};
use std::{path::Path, sync::Arc};

/// The model family whose effective `delegate` is meant: `mock-model` is `Generic`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effective {
    Generic,
    Claude,
    Gpt,
}

impl Effective {
    fn key(self) -> &'static str {
        match self {
            Self::Generic => "generic",
            Self::Claude => "claude",
            Self::Gpt => "gpt",
        }
    }
    /// Only GPT-family models get the subagent context note after the description.
    fn has_note(self) -> bool {
        self == Self::Gpt
    }
}

pub const OLD_WORKER_GUIDANCE: &str = "Implement, fix, run commands or commit; choose a category by how the work is explored (breadth, one focused line of inquiry, or routine work), as the category descriptions say; omit it to implement a settled non-routine fix or an approved plan.";
pub const NEW_WORKER_GUIDANCE: &str = "Implement, fix, run commands or commit; choose a category by how the work is explored (breadth, one focused line of inquiry, the path of a settled fix inside one module, or routine work), as the category descriptions say; omit it to implement a settled non-routine fix or an approved plan, unless the module-fix trial applies. module-fix is a limited trial and the only exception to that rule: choose it only when all hold: the current role profile is the approved trial profile, the task was registered while the trial's registration is open, it was assigned to the module-fix group, and the fix fits the module-fix description; otherwise choose as if module-fix were not offered, and assign nothing new to it once registration closes or the trial stops.";
pub const OLD_WORKER_ENUM: [&str; 6] =
    ["quick", "wide", "focused", "visual", "writing", "research"];
pub const NEW_WORKER_ENUM: [&str; 7] = [
    "quick",
    "wide",
    "focused",
    "module-fix",
    "visual",
    "writing",
    "research",
];
pub const MODULE_FIX_CRITERION: &str = "module-fix: a settled fix inside one responsibility: the expected behavior, what must not break and the owning module with its direct tests are known from a spec, failure example or approved plan, while the entry points in that module, other paths with the same cause and where the regression test belongs are left to find. Use quick when the change site and checks are already fixed, focused while a cause is unsettled, wide when affected surfaces cross ownership boundaries. Not for newly deciding a public API, persisted format, permission boundary or concurrency semantics.";
/// What the host appends to the `delegate` description of a GPT-family model.
pub const NOTE: &str = " Subagents receive no shared memory or context from the caller: the task prompt you pass is their entire world. Include the goal, context, constraints, and expected output.";
/// What the host appends to the role text of a conversation root outside a lane.
pub const HOST_LANE_NOTE: &str = "A lane keeps running when this lead stops or finishes.";
/// What the host appends to the Orchestrator's role text for the root of a lane.
pub const LANE_ROOT_NOTE: &str = "This is an independent lane root. Coordinate its Planner/Worker/Reviewer roles with delegate; lane_open is unavailable here and to your children, including after detach. For managed attached/summary lanes, keep the lead informed with lane_report at meaningful milestones and when ready or failed; ready is an unverified claim, not acceptance. Phase 1b preview sends questions to the user for all policies, with no automatic lead wake. Detached lanes do not owe a lead reports.";

/// The text after which the criterion of `module-fix` is inserted in the Worker's category list.
const AFTER: &str = " visual: ";

/// The effective `delegate` of the build before `module-fix`.
pub fn recorded(e: Effective) -> ToolSpec {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("fixtures/module-fix/predecessor-module-fix-delegate.json");
    let mut all: serde_json::Map<String, Value> =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    serde_json::from_value(all.remove(e.key()).expect("a recorded family")).unwrap()
}

fn worker_branch(schema: &mut Value) -> &mut Value {
    schema["properties"]["target"]["anyOf"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .find(|branch| branch["properties"]["role"]["const"] == "worker")
        .expect("the Worker branch")
}

/// The Worker category description the previous build sent.
fn old_category_description() -> String {
    let mut spec = recorded(Effective::Generic);
    worker_branch(&mut spec.input_schema)["properties"]["category"]["description"]
        .as_str()
        .unwrap()
        .to_owned()
}

fn new_category_description(old: &str) -> String {
    assert_eq!(old.matches(AFTER).count(), 1, "{old}");
    old.replacen(AFTER, &format!(" {MODULE_FIX_CRITERION}{AFTER}"), 1)
}

/// What the build that added `module-fix` sends: the recorded definition with the three Worker-branch
/// strings replaced.
pub fn module_fix_successor(e: Effective) -> ToolSpec {
    let mut spec = recorded(e);
    let branch = worker_branch(&mut spec.input_schema);
    assert_eq!(branch["description"], OLD_WORKER_GUIDANCE);
    assert_eq!(
        branch["properties"]["category"]["enum"],
        json!(OLD_WORKER_ENUM)
    );
    let old = branch["properties"]["category"]["description"]
        .as_str()
        .unwrap()
        .to_owned();
    branch["description"] = json!(NEW_WORKER_GUIDANCE);
    branch["properties"]["category"]["enum"] = json!(NEW_WORKER_ENUM);
    branch["properties"]["category"]["description"] = json!(new_category_description(&old));
    spec
}

/// What the current build sends: the `module-fix` build's `delegate` with its plan wording replaced
/// (`plan_omit`).
pub fn expected_successor(e: Effective) -> ToolSpec {
    let mut spec = module_fix_successor(e);
    plan_omit::rewrite(&mut spec);
    spec
}

/// `successor` with the previous build's `delegate` in its place, as that build sent it.
pub fn old_effective(successor: &[ToolSpec], e: Effective) -> Vec<ToolSpec> {
    let old = recorded(e);
    successor
        .iter()
        .map(|tool| {
            if tool.name == "delegate" {
                old.clone()
            } else {
                tool.clone()
            }
        })
        .collect()
}

fn delegate_of(tools: &[ToolSpec]) -> &ToolSpec {
    tools
        .iter()
        .find(|tool| tool.name == "delegate")
        .expect("delegate")
}

/// `old` is the previous build's catalog and `new` the successor's: the recorded and the expected
/// `delegate`, nothing else in the catalog, and the GPT note exactly where the family has it.
pub fn assert_delegate_transition(old: &[ToolSpec], new: &[ToolSpec], e: Effective) {
    assert_eq!(
        delegate_of(old),
        &recorded(e),
        "the previous delegate is the recorded one"
    );
    assert_eq!(
        delegate_of(new),
        &expected_successor(e),
        "the successor's delegate"
    );
    let mut recorded_schema = recorded(e).input_schema;
    let branch = worker_branch(&mut recorded_schema);
    assert_eq!(branch["description"], OLD_WORKER_GUIDANCE);
    assert_eq!(
        branch["properties"]["category"]["enum"],
        json!(OLD_WORKER_ENUM)
    );
    for tool in [delegate_of(old), delegate_of(new)] {
        let notes = tool.description.matches(NOTE).count();
        assert_eq!(notes, usize::from(e.has_note()), "the note of {e:?}");
        assert!(!e.has_note() || tool.description.ends_with(NOTE));
    }
    let names = |tools: &[ToolSpec]| tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
    assert_eq!(names(old), names(new), "the same tools in the same order");
    for (before, after) in old.iter().zip(new) {
        if before.name != "delegate" {
            assert_eq!(before, after, "{} must not change", before.name);
        }
    }
    assert_ne!(delegate_of(old), delegate_of(new));
    let mut old_description = delegate_of(old).clone();
    plan_omit::rewrite(&mut old_description);
    assert_eq!(old_description.description, delegate_of(new).description);
}

fn rewrite(value: &mut Value, old_category: &str) {
    if *value == json!(OLD_WORKER_ENUM) {
        *value = json!(NEW_WORKER_ENUM);
        return;
    }
    match value {
        Value::String(text) if text == OLD_WORKER_GUIDANCE => {
            *text = NEW_WORKER_GUIDANCE.to_owned()
        }
        Value::String(text) if text == old_category => {
            *text = new_category_description(old_category)
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|item| rewrite(item, old_category)),
        Value::Object(fields) => fields
            .values_mut()
            .for_each(|item| rewrite(item, old_category)),
        _ => {}
    }
}

/// For the tests of earlier boundaries, which expect the tools of a recorded request plus the
/// changes after it: the Worker branch of `delegate` is the one this change words.
pub fn take_rewritten(expected: &mut [ToolSpec]) {
    let old = old_category_description();
    for tool in expected.iter_mut().filter(|tool| tool.name == "delegate") {
        rewrite(&mut tool.input_schema, &old);
    }
    plan_omit::take_rewritten(expected);
}

/// The same for tools as sent on the wire, in the chat (`function.parameters`) and the flat form.
pub fn take_rewritten_wire(expected: &mut Value) {
    let Some(tools) = expected.as_array_mut() else {
        return;
    };
    let old = old_category_description();
    for tool in tools {
        let function = if tool["function"].is_object() {
            &mut tool["function"]
        } else {
            tool
        };
        if function["name"] == "delegate" {
            rewrite(&mut function["parameters"], &old);
        }
    }
    plan_omit::take_rewritten_wire(expected);
}

/// The catalog the product builds from its presets; `user_presets_dir` replaces them with a copy.
pub fn production_prompts(user_presets_dir: Option<&Path>) -> Arc<runtime::SystemPromptCatalog> {
    Arc::new(
        runtime::prompt::build_catalog(&runtime::prompt::CatalogBuildInput {
            config: &config::Config::default(),
            user_presets_dir,
            available_agents: &[],
            available_skills: &[],
        })
        .unwrap(),
    )
}

/// The compaction guidance the host appends to a System that has compaction configured. It is
/// written out from the settings the test gave the runtime, not read back from any request.
pub fn expected_compaction(threshold: f64, cooldown_turns: u32, e: Effective) -> String {
    let percent = threshold * 100.0;
    let cache = if e == Effective::Claude {
        "Preserve Claude prompt-cache prefix stability; do not break the stable prompt prefix unnecessarily."
    } else {
        "Preserve provider cache reuse; do not break the stable prompt prefix unnecessarily."
    };
    format!(
        "Compaction becomes eligible when context usage reaches {percent}% of the context window.\n{cache}\ncall the `compact` tool at meaningful task boundaries when compaction is eligible.\navoid consecutive compaction; cooldown {cooldown_turns} turn(s) applies."
    )
}

/// The System of a conversation root of `role` on `model`: the catalog's sections, then the
/// host's lane sentence on the Orchestrator's role text, then the compaction guidance when the
/// runtime has compaction configured as `(threshold, cooldown_turns)`.
pub fn expected_system(
    catalog: &runtime::SystemPromptCatalog,
    role: runtime::Role,
    model: &str,
    compaction: Option<(f64, u32)>,
    e: Effective,
) -> String {
    expected_system_noted(catalog, role, model, compaction, e, HOST_LANE_NOTE)
}

/// [`expected_system`] with the sentence the host puts on the Orchestrator's role text: a lane
/// root's is [`LANE_ROOT_NOTE`].
pub fn expected_system_noted(
    catalog: &runtime::SystemPromptCatalog,
    role: runtime::Role,
    model: &str,
    compaction: Option<(f64, u32)>,
    e: Effective,
    orchestrator_note: &str,
) -> String {
    let mut text = catalog
        .system_prompt_sections_for(role, None, model)
        .unwrap()
        .into_iter()
        .map(|mut section| {
            if role == runtime::Role::Orchestrator
                && section.kind == runtime::prompt::PromptPartKind::RoleBaseline
            {
                section.text.push_str("\n\n");
                section.text.push_str(orchestrator_note);
            }
            section.text
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    if let Some((threshold, cooldown_turns)) = compaction {
        text.push_str("\n\n");
        text.push_str(&expected_compaction(threshold, cooldown_turns, e));
    }
    text
}

/// How many times `run` started `tool_name` with `call_id`, in the events a subscriber drained
/// without losing any.
pub fn dispatch_count(
    events: &[event_bus::Event],
    run: &str,
    tool_name: &str,
    call_id: &str,
) -> usize {
    events
        .iter()
        .filter(|event| {
            matches!(&event.kind,
                event_bus::EventKind::Tool(event_bus::ToolEvent::ToolStarted {
                    tool_name: name, call_id: id, run_id: Some(started), ..
                }) if name == tool_name && id == call_id && started == run)
        })
        .count()
}
