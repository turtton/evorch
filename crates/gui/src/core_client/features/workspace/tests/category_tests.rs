//! The edits of the project layout: what is sent, what is shown meanwhile, and how an edit is
//! followed to the reading that confirms it.
use super::*;
use crate::core_client::features::workspace::categories::{
    model::{DragItem, Drop, Layout, Place, Section},
    state::{Action, Phase, Problem},
};
use workbench_protocol::{
    errors::ErrorCode,
    namespaces::workspace::{ProjectCategoryView, ProjectLayoutView, SetProjectLayout},
    views::ProjectSummary,
};

fn project_id(id: &str) -> workbench_protocol::ids::ProjectId {
    workbench_protocol::ids::ProjectId::new(id).unwrap()
}

fn summary(id: &str) -> ProjectSummary {
    ProjectSummary {
        id: project_id(id),
        display_name: id.to_uppercase(),
        thread_count: 0,
        revision: Revision(1),
    }
}

fn view(
    uncategorized: &[&str],
    categories: &[(&str, &[&str])],
    revision: u64,
) -> ProjectLayoutView {
    ProjectLayoutView {
        uncategorized: uncategorized.iter().map(|p| project_id(p)).collect(),
        categories: categories
            .iter()
            .map(|(id, projects)| ProjectCategoryView {
                id: (*id).into(),
                name: format!("Cat {id}"),
                projects: projects.iter().map(|p| project_id(p)).collect(),
            })
            .collect(),
        revision: Revision(revision),
        unreadable: None,
    }
}

fn layout_reply(view: ProjectLayoutView) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::ProjectLayout(
        Box::new(view),
    ))))
}

fn projects_reply(ids: &[&str]) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Projects(Page {
        items: ids.iter().map(|id| summary(id)).collect(),
        next_cursor: None,
        snapshot_revision: Revision(1),
    }))))
}

/// The tags of the list reads a refresh asked for.
fn refresh(feature: &mut WorkspaceFeature) -> (u64, u64) {
    feature.refresh_if_stale();
    let outbox = feature.take_outbox();
    let (mut families, mut projects) = (0, 0);
    for out in &outbox {
        match out {
            Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListFamilies(_))) => {
                families = *tag;
            }
            Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::ListProjects(_))) => {
                projects = *tag;
            }
            other => panic!("{other:?}"),
        }
    }
    (families, projects)
}

/// The one read of the layout waiting in the outbox.
fn layout_read(feature: &mut WorkspaceFeature) -> u64 {
    match feature.take_outbox().as_slice() {
        [Outgoing::Query(tag, Query::Workspace(WorkspaceQuery::GetProjectLayout {}))] => *tag,
        other => panic!("{other:?}"),
    }
}

/// A feature that has listed `listed` and read `layout`.
fn read(listed: &[&str], layout: ProjectLayoutView) -> WorkspaceFeature {
    let mut feature = WorkspaceFeature {
        stale: true,
        ..WorkspaceFeature::default()
    };
    let (_, projects) = refresh(&mut feature);
    feature.reply(projects, projects_reply(listed));
    let tag = layout_read(&mut feature);
    feature.reply(tag, layout_reply(layout));
    feature
}

fn drop_project(feature: &mut WorkspaceFeature, project: &str, place: Place) {
    feature.layout.actions.push(Action::Drop(
        DragItem::Project(project_id(project)),
        Drop::Project(place),
    ));
    feature.apply_layout_actions(false);
}

fn sent(feature: &mut WorkspaceFeature) -> (u64, SetProjectLayout) {
    match only_command(feature.take_outbox()) {
        (tag, WorkspaceCommand::SetProjectLayout(command)) => (tag, command),
        other => panic!("{other:?}"),
    }
}

fn applied() -> FeatureReply {
    command_reply(WorkspaceResult::Applied(Applied {
        revision: Revision(2),
        changed: true,
        project: None,
    }))
}

fn rows(layout: &Layout) -> (Vec<&str>, Vec<(&str, Vec<&str>)>) {
    (
        layout.uncategorized.iter().map(|p| p.as_str()).collect(),
        layout
            .categories
            .iter()
            .map(|c| {
                (
                    c.id.as_str(),
                    c.projects.iter().map(|p| p.as_str()).collect(),
                )
            })
            .collect(),
    )
}

fn to_end_of_category(id: &str) -> Place {
    Place::End(Section::Category(id.into()))
}

// Given: the project list lacks P3, and the layout read after it has P3 in category C
// When: P1 is moved
// Then: the layout sent still holds P3 in C, and quotes the revision of the layout it was made
//       from, not of anything the list showed
#[test]
fn an_edit_is_made_from_the_layout_read_and_keeps_what_the_list_does_not_show() {
    let mut feature = read(&["p1", "p2"], view(&["p1", "p2"], &[("c", &["p3"])], 7));
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    let (_, command) = sent(&mut feature);
    assert_eq!(command.expected_revision, Revision(7));
    assert_eq!(command.uncategorized, [project_id("p2")]);
    assert_eq!(command.categories.len(), 1);
    assert_eq!(command.categories[0].id.as_deref(), Some("c"));
    assert_eq!(
        command.categories[0].projects,
        [project_id("p3"), project_id("p1")]
    );
}

// Given: a layout read and the list showing only some of it
// Then: the sidebar's layout is cut down to the list, and the list's own projects come last
#[test]
fn the_display_is_the_layout_cut_down_to_the_list() {
    let feature = read(&["p1", "p2"], view(&["p2"], &[("c", &["p3", "p1"])], 1));
    let listing = [summary("p1"), summary("p2")];
    let listing: Vec<_> = listing.iter().collect();
    let shown = feature.layout.display(&listing);
    assert_eq!(rows(&shown), (vec!["p2"], vec![("c", vec!["p1"])]));
}

// Given: a sent edit
// When: the core says it applied it and the next read comes back
// Then: the draft is shown from the answer to the read, editing is off until then, and the
//       read after it ends the wait
#[test]
fn an_applied_edit_is_drawn_until_the_read_after_it_returns() {
    let mut feature = read(&["p1", "p2"], view(&["p1", "p2"], &[("c", &[])], 1));
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    let (tag, _) = sent(&mut feature);
    assert!(matches!(
        feature.layout.phase,
        Phase::Sending { shown: true, .. }
    ));
    assert!(!feature.layout.editable());
    let shown = feature.layout.shown().cloned().unwrap();
    assert_eq!(rows(&shown).1, [("c", vec!["p1"])]);

    feature.reply(tag, applied());
    assert!(matches!(
        feature.layout.phase,
        Phase::Confirming { draft: Some(_), .. }
    ));
    assert!(!feature.layout.editable());
    let read_tag = layout_read(&mut feature);
    feature.reply(read_tag, layout_reply(view(&["p2"], &[("c", &["p1"])], 2)));
    assert_eq!(feature.layout.phase, Phase::Idle);
    assert!(feature.layout.editable());
}

// Given: an applied edit whose confirming read fails
// Then: the draft stays shown, nothing can be edited, Retry reads again and a good answer ends it
#[test]
fn a_failed_confirming_read_keeps_the_draft_and_retry_reads_again() {
    let mut feature = read(&["p1"], view(&["p1"], &[("c", &[])], 1));
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    let (tag, _) = sent(&mut feature);
    feature.reply(tag, applied());
    let read_tag = layout_read(&mut feature);
    feature.reply(
        read_tag,
        FeatureReply::Query(Err(FeatureError::new("storage failed"))),
    );
    assert!(matches!(
        feature.layout.phase,
        Phase::Confirming { draft: Some(_), .. }
    ));
    assert!(!feature.layout.editable());
    assert!(feature.layout.can_retry());
    let notice = feature.layout.notice_text().unwrap();
    assert!(
        notice.starts_with("Could not read the project order"),
        "{notice}"
    );
    let shown = feature.layout.shown().cloned().unwrap();
    assert_eq!(rows(&shown).1, [("c", vec!["p1"])]);

    feature.layout.actions.push(Action::Retry);
    feature.apply_layout_actions(true);
    let retry = layout_read(&mut feature);
    feature.reply(retry, layout_reply(view(&[], &[("c", &["p1"])], 2)));
    assert_eq!(feature.layout.phase, Phase::Idle);
    assert!(feature.layout.editable());
    assert!(feature.layout.notice_text().is_none());
}

// Given: an edit whose outcome is not known
// Then: it is not sent again, the layout that was read is shown (not the draft), the person is
//       told, and the layout is read to see what became of it
#[test]
fn an_edit_of_unknown_outcome_is_not_sent_again() {
    let mut feature = read(&["p1"], view(&["p1"], &[("c", &[])], 1));
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    let (tag, _) = sent(&mut feature);
    feature.reply(
        tag,
        FeatureReply::Command(Err(FeatureError::outcome_unknown("connection lost"))),
    );
    let read_tag = layout_read(&mut feature);
    assert!(
        feature
            .layout
            .notice_text()
            .unwrap()
            .contains("not known whether it was applied")
    );
    let shown = feature.layout.shown().cloned().unwrap();
    assert_eq!(rows(&shown), (vec!["p1"], vec![("c", vec![])]));
    assert!(!feature.layout.editable());
    feature.reply(read_tag, layout_reply(view(&["p1"], &[("c", &[])], 1)));
    assert!(feature.layout.editable());
    assert!(feature.take_outbox().is_empty(), "nothing is sent again");
}

// Given: another client changed the layout, so the edit is refused as a conflict
// Then: the person is told, the layout is read, and editing works again on what was read
#[test]
fn a_conflict_is_shown_and_the_layout_read_again() {
    let mut feature = read(&["p1"], view(&["p1"], &[("c", &[])], 1));
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    let (tag, _) = sent(&mut feature);
    feature.reply(
        tag,
        command_reply(WorkspaceResult::Rejected(WorkspaceRejection::Conflict {
            expected: Revision(1),
            actual: Revision(3),
        })),
    );
    assert!(
        feature
            .layout
            .notice_text()
            .unwrap()
            .contains("changed elsewhere")
    );
    let read_tag = layout_read(&mut feature);
    feature.reply(read_tag, layout_reply(view(&["p1"], &[("c", &[])], 3)));
    assert!(feature.layout.editable());
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    assert_eq!(sent(&mut feature).1.expected_revision, Revision(3));
}

// Given: two reads of the layout asked one after the other
// When: the answer of the older one arrives last
// Then: it is ignored
#[test]
fn an_answer_to_an_older_read_is_ignored() {
    let mut feature = read(&["p1"], view(&["p1"], &[], 5));
    feature.request_layout();
    feature.request_layout();
    let outbox = feature.take_outbox();
    let tags: Vec<u64> = outbox
        .iter()
        .map(|out| match out {
            Outgoing::Query(tag, _) => *tag,
            other => panic!("{other:?}"),
        })
        .collect();
    feature.reply(tags[1], layout_reply(view(&["p1"], &[], 6)));
    feature.reply(tags[0], layout_reply(view(&[], &[("old", &["p1"])], 5)));
    let shown = feature.layout.shown().cloned().unwrap();
    assert_eq!(rows(&shown), (vec!["p1"], vec![]));
    assert_eq!(feature.layout.base.as_ref().unwrap().revision, Revision(6));
}

// Given: an edit on its way when the connection is replaced
// Then: the draft is no longer drawn and nothing can be edited; the answer to the command still
//       ends in a read of the new connection's layout
#[test]
fn a_reset_during_sending_stops_drawing_the_draft() {
    let mut feature = read(&["p1"], view(&["p1"], &[("c", &[])], 1));
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    let (tag, _) = sent(&mut feature);
    feature.reset();
    assert!(
        feature.layout.shown().is_none(),
        "named order, not the draft"
    );
    assert!(!feature.layout.editable());
    feature.reply(tag, applied());
    let read_tag = layout_read(&mut feature);
    feature.reply(read_tag, layout_reply(view(&[], &[("c", &["p1"])], 2)));
    assert_eq!(feature.layout.phase, Phase::Idle);
}

// Given: a confirmed edit that waits for its read when the connection is replaced
// Then: the draft stays drawn, and the next read that is asked after the replacement ends the wait
#[test]
fn a_reset_while_confirming_waits_for_the_next_read() {
    let mut feature = read(&["p1"], view(&["p1"], &[("c", &[])], 1));
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    let (tag, _) = sent(&mut feature);
    feature.reply(tag, applied());
    let old_read = layout_read(&mut feature);
    feature.reset();
    assert!(
        feature.layout.shown().is_some(),
        "what the core saved is still drawn"
    );
    feature.reply(old_read, layout_reply(view(&["p1"], &[("c", &[])], 1)));
    assert!(
        matches!(feature.layout.phase, Phase::Confirming { .. }),
        "an older read does not end it"
    );
    let (_, projects) = refresh(&mut feature);
    feature.reply(projects, projects_reply(&["p1"]));
    let read_tag = layout_read(&mut feature);
    feature.reply(read_tag, layout_reply(view(&[], &[("c", &["p1"])], 2)));
    assert_eq!(feature.layout.phase, Phase::Idle);
}

// Given: a confirmed edit, then a reset, and the list of projects fails after its retries
// Then: the layout is read all the same, and the wait ends with it; a failure of a list of an
//       older generation does not ask for a read
#[test]
fn a_failed_list_after_a_reset_still_reads_the_layout() {
    let mut feature = read(&["p1"], view(&["p1"], &[("c", &[])], 1));
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    let (tag, _) = sent(&mut feature);
    feature.reply(tag, applied());
    let old_read = layout_read(&mut feature);
    feature.reset();
    feature.reply(old_read, layout_reply(view(&["p1"], &[("c", &[])], 1)));
    let (_, old_projects) = refresh(&mut feature);
    feature.reset();
    feature.reply(
        old_projects,
        FeatureReply::Query(Err(FeatureError::new("late"))),
    );
    assert!(
        feature.take_outbox().is_empty(),
        "a list of the replaced cut asks for nothing"
    );
    let (_, projects) = refresh(&mut feature);
    feature.reply(
        projects,
        FeatureReply::Query(Err(FeatureError::new("storage failed"))),
    );
    let read_tag = layout_read(&mut feature);
    assert!(feature.model.projects.is_none(), "the old list stays");
    feature.reply(read_tag, layout_read_ok(2));
    assert_eq!(feature.layout.phase, Phase::Idle);
}

fn layout_read_ok(revision: u64) -> FeatureReply {
    layout_reply(view(&[], &[("c", &["p1"])], revision))
}

// Given: a layout the core refuses to give because it is too large
// Then: nothing can be edited, the core's words are shown, and the projects are listed by name
#[test]
fn a_layout_over_the_limit_lists_by_name_and_cannot_be_edited() {
    let mut feature = WorkspaceFeature {
        stale: true,
        ..WorkspaceFeature::default()
    };
    let (_, projects) = refresh(&mut feature);
    feature.reply(projects, projects_reply(&["b", "a"]));
    let tag = layout_read(&mut feature);
    feature.reply(
        tag,
        FeatureReply::Query(Err(
            FeatureError::new("2049 projects; at most 2048").with_code(ErrorCode::LimitExceeded)
        )),
    );
    assert!(!feature.layout.editable());
    assert!(!feature.layout.can_retry());
    assert!(matches!(feature.layout.problem, Some(Problem::Limit(_))));
    assert_eq!(
        feature.layout.notice_text().as_deref(),
        Some("2049 projects; at most 2048")
    );
    let listing = [summary("b"), summary("a")];
    let listing: Vec<_> = listing.iter().collect();
    let shown = feature.layout.display(&listing);
    assert_eq!(rows(&shown), (vec!["a", "b"], vec![]));
    drop_project(&mut feature, "a", to_end_of_category("c"));
    assert!(feature.take_outbox().is_empty());
}

// Given: a saved order the core could not read
// Then: its reason is shown, and a new category can still be saved
#[test]
fn an_unreadable_saved_order_is_told_and_can_be_replaced() {
    let mut unreadable = view(&["a", "b"], &[], 4);
    unreadable.unreadable = Some("a category id repeats".into());
    let mut feature = read(&["a", "b"], unreadable);
    let notice = feature.layout.notice_text().unwrap();
    assert!(notice.contains("a category id repeats") && notice.contains("listed by name"));
    assert!(feature.layout.editable());
    feature.layout.actions.push(Action::NewCategory {
        name: "Work".into(),
        first: Some(project_id("a")),
    });
    feature.apply_layout_actions(false);
    let (_, command) = sent(&mut feature);
    assert_eq!(command.categories[0].id, None);
    assert_eq!(command.categories[0].name, "Work");
    assert_eq!(command.categories[0].projects, [project_id("a")]);
    assert_eq!(command.uncategorized, [project_id("b")]);
    assert_eq!(command.expected_revision, Revision(4));
}

// Given: a layout that was never read (or is being replaced)
// Then: a move changes nothing and sends nothing
#[test]
fn nothing_is_sent_while_the_layout_is_not_read() {
    let mut feature = WorkspaceFeature::default();
    drop_project(&mut feature, "p1", to_end_of_category("c"));
    assert!(feature.take_outbox().is_empty());
}

// Given: a read the core refuses as Busy
// Then: it is asked again as the same read, and an answer to it counts
#[test]
fn a_busy_layout_read_is_asked_again_as_the_same_read() {
    let mut feature = WorkspaceFeature {
        stale: true,
        ..WorkspaceFeature::default()
    };
    let (_, projects) = refresh(&mut feature);
    feature.reply(projects, projects_reply(&["p1"]));
    let tag = layout_read(&mut feature);
    feature.reply(tag, FeatureReply::Query(Err(super::busy())));
    let again = layout_read(&mut feature);
    assert_ne!(again, tag);
    assert!(feature.layout.notice_text().is_none());
    feature.reply(again, layout_reply(view(&["p1"], &[], 1)));
    assert!(feature.layout.editable());
}

// Given: the sidebar's folded categories
// Then: the ones the core does not have are not kept for the session file
#[test]
fn folded_categories_the_core_does_not_have_are_not_kept() {
    let mut feature = read(&["p1"], view(&["p1"], &[("c", &[])], 1));
    feature.restore_collapsed_categories(["c".to_owned(), "gone".to_owned()]);
    assert_eq!(feature.collapsed_categories(), ["c"]);
}
