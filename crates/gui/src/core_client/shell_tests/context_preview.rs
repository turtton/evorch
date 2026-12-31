//! The Context tab's Preview and Compare roles as the whole window opens them: from ⚙ → View →
//! Agent context, with the choices the settings and the project's skills give, and what the two
//! sides read of the core. Nothing here starts a run: every read is a query of the diagnostics
//! area, and a section's text is asked for only when its row is opened.
use super::*;
use serde_json::json;
use workbench_protocol::{
    ids::OperationId,
    namespaces::{
        diagnostics::{
            BoundedText, ContextPreview, ContextSectionBody, DiagnosticsQuery, DiagnosticsReply,
            GetContextPreview, GetContextSection, ReadOutcome,
        },
        settings::{
            BindingSettingsView, BindingValue, CategoryBinding, RoleBinding, SettingsQuery,
            SettingsReply, SettingsRevision,
        },
        workspace::SkillSummary,
    },
    operation::{OperationState, OperationView},
};

// The window sizes that give the Context pane about 1008, 720 and 433 points: the pane is the
// window less the sidebar and the conversation beside it.
const WIDE: egui::Vec2 = egui::vec2(2040.0, 900.0);
const MID: egui::Vec2 = egui::vec2(1464.0, 900.0);
const NARROW: egui::Vec2 = egui::vec2(900.0, 900.0);
const REF_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const REF_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn operation(id: &OperationId, state: OperationState) -> OperationView {
    OperationView {
        operation_id: id.clone(),
        state,
        revision: Revision(1),
        result: None,
    }
}

/// Every query the diagnostics feature sent since the last call, whichever area it is for.
fn asked(screen: &mut Screen) -> Vec<(u64, Query)> {
    screen.harness.run_steps(2);
    let mut asked = Vec::new();
    while let Ok(action) = screen.actions.try_recv() {
        if let Action::Feature(FeatureAction {
            feature: FeatureId::Diagnostics,
            tag,
            request: FeatureRequest::Query(query),
        }) = action
        {
            asked.push((tag, query));
        }
    }
    asked
}

fn previews(asked: &[(u64, Query)]) -> Vec<(u64, GetContextPreview)> {
    asked
        .iter()
        .filter_map(|(tag, query)| match query {
            Query::Diagnostics(DiagnosticsQuery::GetContextPreview(get)) => {
                Some((*tag, get.clone()))
            }
            _ => None,
        })
        .collect()
}

fn sections(asked: &[(u64, Query)]) -> Vec<(u64, GetContextSection)> {
    asked
        .iter()
        .filter_map(|(tag, query)| match query {
            Query::Diagnostics(DiagnosticsQuery::GetContextSection(get)) => {
                Some((*tag, get.clone()))
            }
            _ => None,
        })
        .collect()
}

fn settings_reads(asked: &[(u64, Query)]) -> Vec<u64> {
    asked
        .iter()
        .filter_map(|(tag, query)| {
            matches!(
                query,
                Query::Settings(SettingsQuery::GetBindingSettings { .. })
            )
            .then_some(*tag)
        })
        .collect()
}

fn skill_reads(asked: &[(u64, Query)]) -> Vec<u64> {
    asked
        .iter()
        .filter_map(|(tag, query)| {
            matches!(query, Query::Workspace(WorkspaceQuery::ListSkills(_))).then_some(*tag)
        })
        .collect()
}

fn answer(screen: &mut Screen, tag: u64, reply: QueryReply) {
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        tag,
        FeatureReply::Query(Ok(reply)),
    );
    screen.harness.run_steps(2);
}

fn answer_diagnostics(screen: &mut Screen, tag: u64, reply: DiagnosticsReply) {
    answer(screen, tag, QueryReply::Diagnostics(reply));
}

/// The core's answer to `tag` is lost, or refused, with `message`.
fn refuse(screen: &mut Screen, tag: u64, message: &str) {
    screen.shared.lock().unwrap().features.reply(
        FeatureId::Diagnostics,
        tag,
        FeatureReply::Query(Err(FeatureError::new(message))),
    );
    screen.harness.run_steps(2);
}

fn preview_reply(get: &GetContextPreview, data: Option<ContextPreview>) -> DiagnosticsReply {
    DiagnosticsReply::ContextPreview(Box::new(ReadOutcome {
        operation: operation(
            &get.operation_id,
            if data.is_some() {
                OperationState::Ready
            } else {
                OperationState::Failed {
                    code: workbench_protocol::errors::ErrorCode::InvalidRequest,
                }
            },
        ),
        data,
    }))
}

/// A preview of `role` with the given `(kind, digest, tokens)` sections and `(name, digest)`
/// tools; each section's source says where it came from.
fn preview(
    role: &str,
    snapshot_ref: &str,
    sections: &[(&str, &str, u64)],
    tools: &[(&str, &str)],
) -> ContextPreview {
    let sections: Vec<_> = sections
        .iter()
        .enumerate()
        .map(|(index, (kind, digest, tokens))| {
            json!({"index": index, "kind": kind, "source": format!("From {kind} file"),
                   "tokens": tokens, "in_system_message": true, "digest": digest})
        })
        .collect();
    let tools: Vec<_> = tools
        .iter()
        .map(|(name, digest)| json!({"name": name, "tokens": 120, "digest": digest}))
        .collect();
    serde_json::from_value(json!({
        "role": role, "selected_model": format!("openai/{role}-model"),
        "window": {"tokens": 200_000, "source": "catalog"},
        "sections": sections, "sections_omitted": 0,
        "tools": tools, "tools_omitted": 0,
        "excluded_tools": [{"item": "delegate", "reason": "a delegated run cannot delegate"}],
        "exclusions": [{"item": "Task prompt", "reason": "supplied by the delegation"}],
        "snapshot_ref": snapshot_ref,
    }))
    .unwrap()
}

fn orchestrator() -> ContextPreview {
    preview(
        "orchestrator",
        REF_A,
        &[
            ("Role baseline", "1111111111111111", 900),
            ("Rules", "2222222222222222", 300),
        ],
        &[
            ("read_file", "aaaaaaaaaaaaaaaa"),
            ("delegate", "bbbbbbbbbbbbbbbb"),
        ],
    )
}

fn worker() -> ContextPreview {
    preview(
        "worker",
        REF_B,
        &[
            ("Role baseline", "3333333333333333", 700),
            ("Rules", "2222222222222222", 300),
            ("Skills", "4444444444444444", 150),
        ],
        &[
            ("read_file", "aaaaaaaaaaaaaaaa"),
            ("write_file", "cccccccccccccccc"),
        ],
    )
}

fn binding_settings() -> QueryReply {
    let role = |role: &str, categories: &[&str]| RoleBinding {
        role: role.into(),
        binding: BindingValue::default(),
        categories: categories
            .iter()
            .map(|category| CategoryBinding {
                category: (*category).into(),
                binding: BindingValue::default(),
            })
            .collect(),
    };
    QueryReply::Settings(SettingsReply::BindingSettings(Box::new(
        BindingSettingsView {
            revision: SettingsRevision::from_bytes(&[1; 32]),
            profile: "default".into(),
            profiles: vec!["default".into()],
            providers: Vec::new(),
            routes: Vec::new(),
            roles: vec![
                role("worker", &["quick", "deep"]),
                role("orchestrator", &[]),
            ],
            problem: None,
            image_input: None,
        },
    )))
}

fn skills_reply() -> QueryReply {
    QueryReply::Workspace(WorkspaceReply::Skills(vec![
        SkillSummary {
            name: "git-best-practices".into(),
            description: "Commit and branch hygiene".into(),
        },
        SkillSummary {
            name: "review".into(),
            description: "Review a change".into(),
        },
    ]))
}

fn open_from_the_gear(screen: &mut Screen) -> Vec<(u64, Query)> {
    screen.settle();
    asked(screen);
    screen.harness.get_by_label("⚙").click();
    screen.harness.run_steps(2);
    // The conversation header has an Agent context button of its own; the menu entry comes first in the tree.
    screen
        .harness
        .get_all_by_label("Agent context")
        .next()
        .expect("the menu entry")
        .click();
    asked(screen)
}

/// The window with the Preview opened from ⚙ and its three reads answered.
fn opened(size: egui::Vec2) -> Screen {
    let mut screen = screen(size);
    let now = open_from_the_gear(&mut screen);
    let [(preview_tag, get)] = &previews(&now)[..] else {
        panic!("one preview read was expected: {now:?}");
    };
    answer_diagnostics(
        &mut screen,
        *preview_tag,
        preview_reply(get, Some(orchestrator())),
    );
    for tag in settings_reads(&now) {
        answer(&mut screen, tag, binding_settings());
    }
    for tag in skill_reads(&now) {
        answer(&mut screen, tag, skills_reply());
    }
    screen
}

// Given: the window on proj-1 / thr-1 with the Context tab not open
// When: ⚙ → View → Agent context is chosen
// Then: the Context tab opens beside the conversation in its Preview mode, and the core is asked
//       for the preview of the first role of the Agent Roles list, in the selected project and
//       thread, the categories of the settings and the project's skills; nothing is asked of a run
#[test]
fn the_gear_opens_the_context_tab_on_the_preview() {
    let mut screen = screen(WIDE);
    let now = open_from_the_gear(&mut screen);
    assert_eq!(
        screen.front_of_leaf(CoreTab::Context),
        CoreTab::Context,
        "the Context tab is in front"
    );
    let [(_, get)] = &previews(&now)[..] else {
        panic!("one preview read was expected: {now:?}");
    };
    assert_eq!(get.spec.role, "orchestrator");
    assert_eq!(
        get.spec.project.as_ref().map(|p| p.as_str()),
        Some("proj-1")
    );
    assert_eq!(get.spec.thread.as_ref().map(|t| t.as_str()), Some("thr-1"));
    assert!(get.spec.conversation && !get.spec.child);
    assert!(get.spec.load_skills.is_empty() && get.spec.category.is_none());
    assert_eq!(settings_reads(&now).len(), 1);
    assert_eq!(skill_reads(&now).len(), 1);
    assert!(
        now.iter().all(|(_, query)| !matches!(
            query,
            Query::Diagnostics(
                DiagnosticsQuery::GetRunContext(_)
                    | DiagnosticsQuery::GetRunUsage(_)
                    | DiagnosticsQuery::ListUsageRequests(_)
            )
        )),
        "the Preview reads no run: {now:?}"
    );
    assert_eq!(now.len(), 3, "{now:?}");
    for label in ["Run", "Preview", "Compare roles"] {
        screen
            .harness
            .get_by_role_and_label(egui::accesskit::Role::Button, label);
    }
    assert!(screen.harness.query_by_label("Refresh").is_none());
}

// Given: the Preview answered
// When: a section's row is opened, answered, and closed
// Then: the list shows the model, window and sizes without any text; the row asks for its text
//       with the preview's reference and the shape, shows it, and closing it drops it
fn a_sections_text_is_read_when_its_row_is_opened(size: egui::Vec2, suffix: &str) {
    let mut screen = opened(size);
    for label in [
        "openai/orchestrator-model",
        "200.0K tokens",
        "Sections (2)",
        "Role baseline · 900 · From Role baseline file",
        "Rules · 300 · From Rules file",
        "Tools (2)",
        "Left out (2)",
    ] {
        assert!(
            screen
                .harness
                .query_all_by_label_contains(label)
                .next()
                .is_some(),
            "{label}"
        );
    }
    assert!(
        asked(&mut screen).is_empty(),
        "nothing is read until a row is opened"
    );

    screen
        .harness
        .get_by_label("Rules · 300 · From Rules file")
        .click();
    let now = asked(&mut screen);
    let [(tag, get)] = &sections(&now)[..] else {
        panic!("one section read was expected: {now:?}");
    };
    assert_eq!(get.snapshot_ref, REF_A);
    assert_eq!(get.index, 1);
    assert_eq!(get.spec.role, "orchestrator");
    answer_diagnostics(
        &mut screen,
        *tag,
        DiagnosticsReply::ContextSection(Box::new(ReadOutcome {
            operation: operation(&get.operation_id, OperationState::Ready),
            data: Some(ContextSectionBody {
                snapshot_ref: get.snapshot_ref.clone(),
                index: 1,
                text: BoundedText {
                    text: "Always run the tests".into(),
                    total_bytes: 20,
                    truncated: false,
                },
            }),
        })),
    );
    screen.harness.get_by_label("Always run the tests");
    screen.harness.get_by_label("Section 1");
    screen.capture(suffix);

    screen
        .harness
        .get_by_label("Rules · 300 · From Rules file")
        .click();
    screen.harness.run_steps(2);
    assert!(
        screen
            .harness
            .query_by_label("Always run the tests")
            .is_none()
    );
    assert!(asked(&mut screen).is_empty());
}

#[test]
fn a_sections_text_is_read_when_its_row_is_opened_in_a_1008_pane() {
    a_sections_text_is_read_when_its_row_is_opened(WIDE, "preview-1008");
}

#[test]
fn a_sections_text_is_read_when_its_row_is_opened_in_a_720_pane() {
    a_sections_text_is_read_when_its_row_is_opened(MID, "preview-720");
}

// Given: a section opened and the core answering Conflict, as it does once a rules file changed
// Then: the preview is read again by itself, and the row, still open, shows the text of the new one
#[test]
fn a_section_of_a_changed_preview_is_read_from_the_new_one() {
    let mut screen = opened(WIDE);
    screen
        .harness
        .get_by_label("Rules · 300 · From Rules file")
        .click();
    let now = asked(&mut screen);
    let [(tag, get)] = &sections(&now)[..] else {
        panic!("{now:?}");
    };
    answer_diagnostics(
        &mut screen,
        *tag,
        DiagnosticsReply::ContextSection(Box::new(ReadOutcome {
            operation: operation(
                &get.operation_id,
                OperationState::Failed {
                    code: workbench_protocol::errors::ErrorCode::Conflict,
                },
            ),
            data: None,
        })),
    );
    let again = asked(&mut screen);
    let [(tag, get)] = &previews(&again)[..] else {
        panic!("one preview read was expected: {again:?}");
    };
    let mut now = orchestrator();
    now.snapshot_ref = REF_B.into();
    answer_diagnostics(&mut screen, *tag, preview_reply(get, Some(now)));
    let again = asked(&mut screen);
    assert!(previews(&again).is_empty(), "{again:?}");
    let [(tag, get)] = &sections(&again)[..] else {
        panic!("one section read was expected: {again:?}");
    };
    assert_eq!(get.snapshot_ref, REF_B);
    answer_diagnostics(
        &mut screen,
        *tag,
        DiagnosticsReply::ContextSection(Box::new(ReadOutcome {
            operation: operation(&get.operation_id, OperationState::Ready),
            data: Some(ContextSectionBody {
                snapshot_ref: get.snapshot_ref.clone(),
                index: 1,
                text: BoundedText {
                    text: "Always run the new tests".into(),
                    total_bytes: 24,
                    truncated: false,
                },
            }),
        })),
    );
    screen.harness.get_by_label("Always run the new tests");
}

// Given: a section open, its text read
// When: the preview is read again and differs, and then the section cannot be read again
// Then: the text left on screen is said to be from before the change, while it is read again and
//       beside the failure, which offers a Retry
#[test]
fn a_text_left_from_an_earlier_preview_says_so() {
    const BEFORE: &str = "The text below is from before the preview changed.";
    let mut screen = opened(WIDE);
    screen
        .harness
        .get_by_label("Rules · 300 · From Rules file")
        .click();
    let now = asked(&mut screen);
    let [(tag, get)] = &sections(&now)[..] else {
        panic!("{now:?}");
    };
    answer_diagnostics(
        &mut screen,
        *tag,
        DiagnosticsReply::ContextSection(Box::new(ReadOutcome {
            operation: operation(&get.operation_id, OperationState::Ready),
            data: Some(ContextSectionBody {
                snapshot_ref: get.snapshot_ref.clone(),
                index: 1,
                text: BoundedText {
                    text: "Always run the tests".into(),
                    total_bytes: 20,
                    truncated: false,
                },
            }),
        })),
    );
    assert!(screen.harness.query_by_label(BEFORE).is_none());

    screen.harness.input_mut().focused = false;
    screen.harness.run_steps(1);
    screen.harness.input_mut().focused = true;
    let again = asked(&mut screen);
    let [(tag, get)] = &previews(&again)[..] else {
        panic!("one preview read was expected: {again:?}");
    };
    let mut changed = orchestrator();
    changed.snapshot_ref = REF_B.into();
    answer_diagnostics(&mut screen, *tag, preview_reply(get, Some(changed)));
    let again = asked(&mut screen);
    let [(tag, _)] = &sections(&again)[..] else {
        panic!("one section read was expected: {again:?}");
    };
    screen.harness.get_by_label("Always run the tests");
    screen.harness.get_by_label(BEFORE);
    assert!(screen.harness.query_by_label("Retry").is_none());

    refuse(&mut screen, *tag, "connection lost");
    screen.harness.get_by_label("connection lost");
    screen.harness.get_by_label(BEFORE);
    screen.harness.get_by_label("Always run the tests");
    screen.harness.get_by_label("Retry").click();
    assert_eq!(sections(&asked(&mut screen)).len(), 1);
}

// Given: the Preview answered / When: the person leaves the window and comes back
// Then: the preview, the categories and the skills are read again once, beside what is shown
#[test]
fn coming_back_to_the_window_reads_the_preview_again_in_place() {
    let mut screen = opened(WIDE);
    assert!(asked(&mut screen).is_empty());
    screen.harness.input_mut().focused = false;
    screen.harness.run_steps(1);
    screen.harness.input_mut().focused = true;
    let now = asked(&mut screen);
    assert_eq!(previews(&now).len(), 1, "{now:?}");
    assert_eq!(settings_reads(&now).len(), 1);
    assert_eq!(skill_reads(&now).len(), 1);
    assert_eq!(now.len(), 3, "{now:?}");
    screen.harness.get_by_label("Rules · 300 · From Rules file");
    assert!(asked(&mut screen).is_empty());
}

// Given: the Preview
// When: a category and a skill are chosen
// Then: the preview is read again with them; the categories are those of the role's settings
#[test]
fn a_category_and_a_skill_change_the_shape_that_is_read() {
    let mut screen = opened(WIDE);
    // The first role has no category in the settings; worker has two.
    screen
        .harness
        .get_all_by_role(egui::accesskit::Role::ComboBox)
        .next()
        .expect("the role is a combo box")
        .click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Worker").click();
    let now = asked(&mut screen);
    let [(tag, get)] = &previews(&now)[..] else {
        panic!("{now:?}");
    };
    assert_eq!(get.spec.role, "worker");
    answer_diagnostics(&mut screen, *tag, preview_reply(get, Some(worker())));

    screen.harness.get_by_label("Skills (0)").click();
    screen.harness.run_steps(2);
    screen.harness.get_by_label("git-best-practices").click();
    let now = asked(&mut screen);
    let [(_, get)] = &previews(&now)[..] else {
        panic!("{now:?}");
    };
    assert_eq!(get.spec.load_skills, vec!["git-best-practices".to_owned()]);
    assert_eq!(get.spec.role, "worker");
}

// Given: the Preview
// When: Compare roles is chosen
// Then: the second side is read once, for another role of the same project and thread, and the
//       first is not read again; with both answered the difference lists what is not the same
fn compare_shows_what_differs(size: egui::Vec2, suffix: &str) {
    let mut screen = opened(size);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Compare roles")
        .click();
    let now = asked(&mut screen);
    let [(tag, get)] = &previews(&now)[..] else {
        panic!("only the second side is read: {now:?}");
    };
    assert_eq!(get.spec.role, "worker");
    assert_eq!(get.spec.thread.as_ref().map(|t| t.as_str()), Some("thr-1"));
    assert!(
        screen
            .harness
            .query_all_by_label_contains("The difference needs both previews")
            .next()
            .is_some()
    );
    answer_diagnostics(&mut screen, *tag, preview_reply(get, Some(worker())));

    for label in [
        "Difference",
        "Model",
        "openai/orchestrator-model",
        "openai/worker-model",
        "Sections: 2 differ",
        "1 identical, not listed.",
        "Tools: 2 differ",
        "Only in A",
        "Only in B",
        "Differs",
    ] {
        assert!(
            screen
                .harness
                .query_all_by_label_contains(label)
                .next()
                .is_some(),
            "{label}"
        );
    }
    assert!(
        asked(&mut screen).is_empty(),
        "the difference is made here, with no read of its own"
    );
    screen.capture(suffix);
}

#[test]
fn compare_roles_shows_what_differs_in_two_columns() {
    compare_shows_what_differs(WIDE, "compare-1008");
}

#[test]
fn compare_roles_shows_what_differs_in_a_720_pane() {
    compare_shows_what_differs(MID, "compare-720");
}

#[test]
fn compare_roles_shows_what_differs_stacked_when_narrow() {
    compare_shows_what_differs(NARROW, "compare-433");
}

// Given: Compare with both sides answered with the same preview
// Then: the difference is empty and says so
#[test]
fn the_same_shape_on_both_sides_has_no_difference() {
    let mut screen = opened(WIDE);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Compare roles")
        .click();
    let now = asked(&mut screen);
    let [(tag, get)] = &previews(&now)[..] else {
        panic!("{now:?}");
    };
    answer_diagnostics(&mut screen, *tag, preview_reply(get, Some(orchestrator())));
    screen.harness.get_by_label("No difference");
}

// Given: Compare in which the second side is refused by the core
// Then: the first side is shown, the second says why it has no preview, and the difference
//       names the side that could not be read
#[test]
fn one_side_that_cannot_be_read_does_not_hide_the_other() {
    let mut screen = opened(WIDE);
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Compare roles")
        .click();
    let now = asked(&mut screen);
    let [(tag, get)] = &previews(&now)[..] else {
        panic!("{now:?}");
    };
    answer_diagnostics(&mut screen, *tag, preview_reply(get, None));
    screen.harness.get_by_label("Sections (2)");
    assert!(
        screen
            .harness
            .query_all_by_label_contains("The core cannot compose this shape")
            .next()
            .is_some()
    );
    screen
        .harness
        .get_by_label("The difference needs both previews: B could not be read.");
    screen
        .harness
        .get_by_role_and_label(egui::accesskit::Role::Button, "Retry")
        .click();
    let again = asked(&mut screen);
    assert_eq!(previews(&again).len(), 1, "{again:?}");
}

// Given: the Preview open on thr-1
// When: the selection moves to another thread
// Then: the preview is read again for that thread, and the one read for thr-1 is not shown
#[test]
fn a_preview_follows_the_selected_thread() {
    let mut screen = opened(WIDE);
    screen.harness.get_by_label("Rules · 300 · From Rules file");
    screen
        .harness
        .get_by_label("Rebuild the search index")
        .click();
    screen.settle();
    let now = asked(&mut screen);
    let [(_, get)] = &previews(&now)[..] else {
        panic!("{now:?}");
    };
    assert_eq!(get.spec.thread.as_ref().map(|t| t.as_str()), Some("thr-6"));
    assert!(
        screen
            .harness
            .query_by_label("Rules · 300 · From Rules file")
            .is_none()
    );
}

// Given: the Preview shown and then the conversation header's Agent context
// Then: the tab shows a run's saved context again, not the Preview
#[test]
fn the_header_still_opens_the_run_not_the_preview() {
    let mut screen = opened(WIDE);
    crate::core_client::shell::focus(&mut screen.harness.state_mut().dock, CoreTab::Conversation);
    screen.harness.run_steps(2);
    screen.harness.get_by_label("Agent context").click();
    let now = asked(&mut screen);
    assert!(
        now.iter().any(|(_, query)| matches!(
            query,
            Query::Diagnostics(DiagnosticsQuery::GetRunContext(_))
        )),
        "{now:?}"
    );
    assert!(previews(&now).is_empty());
}
