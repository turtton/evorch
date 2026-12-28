//! The state of the Preview and Compare roles without a window: what is asked and when, what an
//! answer of an earlier ask does, and how two previews are set against each other.
use super::*;
use serde_json::json;
use workbench_protocol::{
    namespaces::diagnostics::{BoundedText, ReadOutcome},
    wire::Revision,
};

const REF: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn preview(
    model: &str,
    sections: &[(&str, &str)],
    tools: &[(&str, &str)],
    reference: &str,
) -> ContextPreview {
    serde_json::from_value(json!({
        "role": "worker", "selected_model": model,
        "sections": sections.iter().enumerate().map(|(index, (kind, digest))| json!({
            "index": index, "kind": kind, "source": "", "tokens": 10 * (index + 1),
            "in_system_message": true, "digest": digest})).collect::<Vec<_>>(),
        "sections_omitted": 0,
        "tools": tools.iter().map(|(name, digest)| json!({
            "name": name, "tokens": 5, "digest": digest})).collect::<Vec<_>>(),
        "tools_omitted": 0, "excluded_tools": [], "exclusions": [],
        "snapshot_ref": reference,
    }))
    .unwrap()
}

fn operation(id: &workbench_protocol::ids::OperationId, state: OperationState) -> OperationView {
    OperationView {
        operation_id: id.clone(),
        state,
        revision: Revision(1),
        result: None,
    }
}

fn scope(project: &str, thread: Option<&str>) -> Scope {
    Scope {
        project: Some(ProjectId::new(project).unwrap()),
        thread: thread.map(|thread| ThreadId::new(thread).unwrap()),
    }
}

fn preview_asks(asks: &[Ask]) -> Vec<(usize, u64, GetContextPreview)> {
    asks.iter()
        .filter_map(|ask| match (&ask.kind, &ask.query) {
            (
                AskKind::Preview { side, generation },
                Query::Diagnostics(DiagnosticsQuery::GetContextPreview(get)),
            ) => Some((*side, *generation, get.clone())),
            _ => None,
        })
        .collect()
}

fn ready_preview(
    get: &GetContextPreview,
    data: ContextPreview,
) -> Result<QueryReply, FeatureError> {
    Ok(QueryReply::Diagnostics(DiagnosticsReply::ContextPreview(
        Box::new(ReadOutcome {
            operation: operation(&get.operation_id, OperationState::Ready),
            data: Some(data),
        }),
    )))
}

// Given: two previews that give the model the same model, sections, tools and window
// Then: nothing differs, whatever the snapshot references say
#[test]
fn the_same_base_context_has_no_difference() {
    let sections = [
        ("Role baseline", "1111111111111111"),
        ("Rules", "2222222222222222"),
    ];
    let tools = [("read_file", "aaaaaaaaaaaaaaaa")];
    let a = preview("openai/gpt", &sections, &tools, REF);
    let b = preview("openai/gpt", &sections, &tools, &"f".repeat(64));
    let comparison = compare(&a, &b);
    assert!(comparison.is_same(), "{comparison:?}");
    assert!(
        comparison
            .sections
            .iter()
            .chain(&comparison.tools)
            .all(|row| row.change == Change::Same)
    );
}

// Given: two previews with another model, a section whose text differs, one on each side only,
//        and tools that differ in definition and in presence
// Then: each difference is told apart, with the size on each side, and the same ones are not
#[test]
fn a_difference_names_what_differs_and_on_which_side() {
    let a = preview(
        "openai/gpt",
        &[
            ("Role baseline", "1111111111111111"),
            ("Rules", "2222222222222222"),
            ("Skills", "3333333333333333"),
        ],
        &[
            ("read_file", "aaaaaaaaaaaaaaaa"),
            ("edit", "bbbbbbbbbbbbbbbb"),
            ("grep", "cccccccccccccccc"),
        ],
        REF,
    );
    let b = preview(
        "anthropic/opus",
        &[
            ("Role baseline", "9999999999999999"),
            ("Rules", "2222222222222222"),
            ("Notes", "4444444444444444"),
        ],
        &[
            ("read_file", "aaaaaaaaaaaaaaaa"),
            ("edit", "dddddddddddddddd"),
            ("write", "eeeeeeeeeeeeeeee"),
        ],
        &"f".repeat(64),
    );
    let comparison = compare(&a, &b);
    assert!(!comparison.is_same());
    assert_eq!(
        comparison.facts,
        vec![Fact {
            label: "Model",
            a: "openai/gpt".into(),
            b: "anthropic/opus".into()
        }]
    );
    let row = |name: &str, change, a, b| Row {
        name: name.into(),
        change,
        a,
        b,
    };
    assert_eq!(
        comparison.sections,
        vec![
            row("Role baseline", Change::Differs, Some(10), Some(10)),
            row("Rules", Change::Same, Some(20), Some(20)),
            row("Skills", Change::OnlyA, Some(30), None),
            row("Notes", Change::OnlyB, None, Some(30)),
        ]
    );
    let tools: Vec<_> = comparison
        .tools
        .iter()
        .map(|row| (row.name.as_str(), row.change))
        .collect();
    assert_eq!(
        tools,
        vec![
            ("edit", Change::Differs),
            ("grep", Change::OnlyA),
            ("read_file", Change::Same),
            ("write", Change::OnlyB),
        ]
    );
}

// Given: two sections of one kind on one side and one on the other
// Then: they are matched in order, and the extra one is only on its side
#[test]
fn sections_of_one_kind_are_matched_in_order() {
    let a = preview(
        "m",
        &[("Rules", "1111111111111111"), ("Rules", "2222222222222222")],
        &[],
        REF,
    );
    let b = preview("m", &[("Rules", "1111111111111111")], &[], REF);
    let changes: Vec<_> = compare(&a, &b)
        .sections
        .iter()
        .map(|row| row.change)
        .collect();
    assert_eq!(changes, vec![Change::Same, Change::OnlyA]);
}

// Given: a fresh state
// When: the Preview (one side) is kept, and again
// Then: the settings, the project's skills and only the first side are asked, once; Compare
//       asks the second side and not the first again
#[test]
fn a_drawn_preview_asks_each_read_once_and_only_for_the_sides_that_are_drawn() {
    let mut state = PreviewState::default();
    let here = scope("proj-1", Some("thr-1"));
    let asks = state.keep(Mode::Preview, &here);
    let previews = preview_asks(&asks);
    assert_eq!(asks.len(), 3, "settings, skills and one preview");
    assert_eq!(previews.len(), 1);
    let (side, _, get) = &previews[0];
    assert_eq!(*side, 0);
    assert_eq!(get.spec.role, "orchestrator");
    assert_eq!(get.spec.project, here.project);
    assert_eq!(get.spec.thread, here.thread);
    assert!(state.keep(Mode::Preview, &here).is_empty());

    let asks = state.keep(Mode::Compare, &here);
    let [(side, _, get)] = &preview_asks(&asks)[..] else {
        panic!("only the second side is asked");
    };
    assert_eq!(*side, 1);
    assert_eq!(get.spec.role, "worker");
    assert_eq!(asks.len(), 1);
}

// Given: a preview in flight for thr-1
// When: the selection moves to thr-2 and the answer for thr-1 then arrives
// Then: the answer is not shown, and the preview is asked again for thr-2
#[test]
fn an_answer_of_another_thread_is_not_shown() {
    let mut state = PreviewState::default();
    let first = preview_asks(&state.keep(Mode::Preview, &scope("proj-1", Some("thr-1"))));
    let (_, generation, get) = first[0].clone();
    let again = preview_asks(&state.keep(Mode::Preview, &scope("proj-1", Some("thr-2"))));
    assert_eq!(again.len(), 1);
    assert_eq!(
        again[0].2.spec.thread.as_ref().map(ThreadId::as_str),
        Some("thr-2")
    );
    state.answer(
        &AskKind::Preview {
            side: 0,
            generation,
        },
        ready_preview(
            &get,
            preview("m", &[("Rules", "1111111111111111")], &[], REF),
        ),
    );
    assert!(state.sides[0].preview.is_none());
    let (_, generation, get) = again[0].clone();
    state.answer(
        &AskKind::Preview {
            side: 0,
            generation,
        },
        ready_preview(
            &get,
            preview("m", &[("Rules", "1111111111111111")], &[], REF),
        ),
    );
    assert!(state.sides[0].preview.is_some());
}

// Given: the shape without its project, and the thread's directories turned off
// Then: no thread goes to the core
#[test]
fn a_thread_goes_to_the_core_only_with_its_project_and_when_wanted() {
    let shape = Shape::new("worker");
    let with_thread = scope("proj-1", Some("thr-1"));
    assert!(shape.spec(&with_thread, true).thread.is_some());
    assert!(shape.spec(&with_thread, false).thread.is_none());
    let orphan = Scope {
        project: None,
        thread: Some(ThreadId::new("thr-1").unwrap()),
    };
    let spec = shape.spec(&orphan, true);
    assert!(spec.thread.is_none() && spec.project.is_none());
    spec.validate().unwrap();
}

/// A state whose first side is read and has one section opened; returns what the section asked.
fn with_open_section() -> (PreviewState, Ask) {
    let mut state = PreviewState::default();
    let here = scope("proj-1", None);
    let asks = state.keep(Mode::Preview, &here);
    let (_, generation, get) = preview_asks(&asks)[0].clone();
    state.answer(
        &AskKind::Preview {
            side: 0,
            generation,
        },
        ready_preview(
            &get,
            preview("m", &[("Rules", "1111111111111111")], &[], REF),
        ),
    );
    state.sides[0].sections.toggle(0);
    let mut asks = state.keep(Mode::Preview, &here);
    assert_eq!(asks.len(), 1);
    (state, asks.remove(0))
}

fn section_reply(
    ask: &Ask,
    state: OperationState,
    reference: &str,
    index: u32,
) -> Result<QueryReply, FeatureError> {
    let Query::Diagnostics(DiagnosticsQuery::GetContextSection(get)) = &ask.query else {
        panic!("a section read was expected");
    };
    Ok(QueryReply::Diagnostics(DiagnosticsReply::ContextSection(
        Box::new(ReadOutcome {
            operation: operation(&get.operation_id, state),
            data: (state == OperationState::Ready).then(|| ContextSectionBody {
                snapshot_ref: reference.into(),
                index,
                text: BoundedText {
                    text: "text".into(),
                    total_bytes: 4,
                    truncated: false,
                },
            }),
        }),
    )))
}

// Given: a section asked for with the preview's reference
// Then: the question carries the reference, the shape and the index; the text of that
//       section is kept; a text of another reference or index is refused, and a
//       Conflict says the preview changed
#[test]
fn a_section_is_kept_only_when_it_is_the_one_asked_for() {
    let (mut state, ask) = with_open_section();
    let Query::Diagnostics(DiagnosticsQuery::GetContextSection(get)) = &ask.query else {
        panic!("a section read was expected");
    };
    assert_eq!((get.snapshot_ref.as_str(), get.index), (REF, 0));
    assert_eq!(get.spec.role, "orchestrator");

    state.answer(
        &ask.kind,
        section_reply(&ask, OperationState::Ready, &"e".repeat(64), 0),
    );
    assert!(state.sides[0].sections.slots[&0].body.is_none());
    assert!(matches!(
        state.sides[0].sections.slots[&0].failure,
        Some(Failure::Text(_))
    ));

    let (mut state, ask) = with_open_section();
    state.answer(
        &ask.kind,
        section_reply(&ask, OperationState::Ready, REF, 3),
    );
    assert!(state.sides[0].sections.slots[&0].body.is_none());

    let (mut state, ask) = with_open_section();
    state.answer(
        &ask.kind,
        section_reply(&ask, OperationState::Ready, REF, 0),
    );
    assert_eq!(
        state.sides[0].sections.slots[&0]
            .body
            .as_ref()
            .map(|body| body.text.text.as_str()),
        Some("text")
    );

    let (mut state, ask) = with_open_section();
    state.answer(
        &ask.kind,
        section_reply(
            &ask,
            OperationState::Failed {
                code: ErrorCode::Conflict,
            },
            REF,
            0,
        ),
    );
    assert!(matches!(
        state.sides[0].sections.slots[&0].failure,
        Some(Failure::Changed)
    ));
}

fn section_asks(asks: Vec<Ask>) -> Vec<Ask> {
    asks.into_iter()
        .filter(|ask| matches!(ask.kind, AskKind::Section { .. }))
        .collect()
}

/// Answers the one preview read among `asks` with `data`.
fn answer_preview(state: &mut PreviewState, asks: &[Ask], data: ContextPreview) {
    let asked = preview_asks(asks);
    assert_eq!(asked.len(), 1);
    let (side, generation, get) = asked[0].clone();
    state.answer(
        &AskKind::Preview { side, generation },
        ready_preview(&get, data),
    );
}

// Given: a section asked for, and settings that then change twice before the next drawing
// Then: the preview is read again once beside the one on screen; a section that is still there
//       stays open and is asked for under the new preview, and the text of the old one that
//       arrives afterwards is not applied
#[test]
fn a_preview_whose_inputs_changed_is_read_again_in_place_and_keeps_its_open_sections() {
    let here = scope("proj-1", None);
    let (mut state, old) = with_open_section();
    state.inputs_changed();
    state.inputs_changed();
    let asks = state.keep(Mode::Preview, &here);
    assert!(state.sides[0].preview.is_some());
    state.inputs_changed();
    assert!(
        preview_asks(&state.keep(Mode::Preview, &here)).is_empty(),
        "one read at a time"
    );
    let other = "f".repeat(64);
    let now = preview("m", &[("Rules", "2222222222222222")], &[], &other);
    answer_preview(&mut state, &asks, now.clone());

    let again = state.keep(Mode::Preview, &here);
    assert_eq!(
        preview_asks(&again).len(),
        1,
        "the change that came meanwhile"
    );
    answer_preview(&mut state, &again, now);
    let mut sections = section_asks(again);
    sections.extend(section_asks(state.keep(Mode::Preview, &here)));
    let section = sections.pop().expect("the section is asked for again");
    let Query::Diagnostics(DiagnosticsQuery::GetContextSection(get)) = &section.query else {
        panic!("a section read was expected");
    };
    assert_eq!(get.snapshot_ref, other);
    state.answer(
        &old.kind,
        section_reply(&old, OperationState::Ready, REF, 0),
    );
    assert!(state.sides[0].sections.slots[&0].body.is_none());
    state.answer(
        &section.kind,
        section_reply(&section, OperationState::Ready, &other, 0),
    );
    assert!(state.sides[0].sections.slots[&0].body.is_some());
}

// Given: a section the core answers as changed, and again after the preview was read once more
// Then: the preview is read again by itself the first time only; the second one waits for the
//       person
#[test]
fn a_changed_section_has_the_preview_read_again_once() {
    let here = scope("proj-1", None);
    let conflict = OperationState::Failed {
        code: ErrorCode::Conflict,
    };
    let (mut state, ask) = with_open_section();
    state.answer(&ask.kind, section_reply(&ask, conflict, REF, 0));
    let asks = state.keep(Mode::Preview, &here);
    let now = preview("m", &[("Rules", "2222222222222222")], &[], &"f".repeat(64));
    answer_preview(&mut state, &asks, now);

    let asks = section_asks(state.keep(Mode::Preview, &here));
    assert_eq!(asks.len(), 1);
    state.answer(&asks[0].kind, section_reply(&asks[0], conflict, REF, 0));
    assert!(preview_asks(&state.keep(Mode::Preview, &here)).is_empty());
    assert!(matches!(
        state.sides[0].sections.slots[&0].failure,
        Some(Failure::Changed)
    ));
}

// Given: more sections opened than are held
// Then: the oldest is closed
#[test]
fn only_the_latest_sections_are_held_open() {
    let mut sections = Sections::default();
    for index in 0..=u32::try_from(MAX_OPEN).unwrap() {
        sections.toggle(index);
    }
    assert_eq!(sections.slots.len(), MAX_OPEN);
    assert!(!sections.slots.contains_key(&0));
    sections.toggle(1);
    assert!(!sections.slots.contains_key(&1));
}

// Given: the settings answering with the roles' categories
// Then: a role's categories are those of its address in the settings, and none for a role the
//       settings do not list
#[test]
fn the_categories_come_from_the_settings_by_role_address() {
    let mut state = PreviewState::default();
    let asks = state.keep(Mode::Preview, &scope("proj-1", None));
    let settings = asks
        .iter()
        .find(|ask| matches!(ask.kind, AskKind::Settings { .. }))
        .expect("the settings are asked");
    assert!(state.choices.categories_of("worker").is_empty());
    let view: workbench_protocol::namespaces::settings::BindingSettingsView =
        serde_json::from_value(json!({
            "revision": "00".repeat(32), "profile": "default", "profiles": ["default"],
            "providers": [], "routes": [],
            "roles": [{"role": "roles.web_researcher", "binding": {},
                       "categories": [{"category": "deep", "binding": {}}]}],
        }))
        .unwrap();
    state.answer(
        &settings.kind,
        Ok(QueryReply::Settings(SettingsReply::BindingSettings(
            Box::new(view),
        ))),
    );
    assert_eq!(
        state.choices.categories_of("web_researcher"),
        ["deep".to_owned()]
    );
    assert!(state.choices.categories_of("worker").is_empty());
}

// Given: the Agent Roles list
// Then: the roles a preview offers are those that start with a base context
#[test]
fn the_roles_offered_leave_out_the_ones_without_a_base_context() {
    let keys: Vec<&str> = previewable().map(|role| role.key).collect();
    assert!(keys.contains(&"orchestrator") && keys.contains(&"worker"));
    assert!(!keys.contains(&"compactor") && !keys.contains(&"image_generator"));
}

fn windowed(tokens: u64, omitted: u32) -> ContextPreview {
    let mut preview = preview("m", &[("Rules", "aa")], &[("wait", "t1")], REF);
    preview.window = Some(ContextWindow {
        tokens,
        source: ContextWindowSource::Catalog,
    });
    preview.sections_omitted = omitted;
    preview
}

// Given: two previews whose windows differ by less than the rounding of their display
// Then: the windows are compared as values and shown exactly
#[test]
fn windows_are_compared_by_value_not_by_their_rounded_text() {
    let comparison = compare(&windowed(200_000, 0), &windowed(200_400, 0));
    assert!(!comparison.is_same());
    let fact = comparison.facts.iter().find(|fact| fact.label == "Window");
    let fact = fact.expect("the windows differ");
    assert!(
        fact.a.contains("200000") && fact.b.contains("200400"),
        "{fact:?}"
    );
    assert!(compare(&windowed(200_000, 0), &windowed(200_000, 0)).is_same());
}

// Given: previews that left sections out of their lists
// Then: no difference is only said of what was listed, and how much was not compared
#[test]
fn what_a_reply_left_out_was_not_compared() {
    assert_eq!(compare(&windowed(1, 0), &windowed(1, 0)).omitted, 0);
    let comparison = compare(&windowed(1, 3), &windowed(1, 2));
    assert!(comparison.is_same());
    assert_eq!(comparison.omitted, 5);
}

#[test]
fn a_share_that_rounds_to_nothing_is_not_shown_as_zero() {
    assert_eq!(percent_text(0, 1000), "0%");
    assert_eq!(percent_text(5, 1000), "<1%");
    assert_eq!(percent_text(250, 1000), "25%");
}
