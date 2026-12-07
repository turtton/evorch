//! The sidebar's outbox while the cut on screen is being replaced: a read stays with its tag
//! and leaves after the install, a command is passed on to be refused, and a page of a list
//! that was queued for the cut that is replaced is dropped with its tag.
use super::*;
use crate::core_client::features::{
    DataInbox, FeatureAction, FeatureFrame, FeatureRequest, FeatureView,
};

fn flush_with(feature: &mut WorkspaceFeature, reads_held: bool) -> Vec<FeatureAction> {
    let cache = Cache::default();
    let selection = Selection::default();
    let mut frame = FeatureFrame::default();
    let mut data = DataInbox::default();
    let mut ctx = FeatureContext {
        feature: FeatureId::Workspace,
        view: FeatureView {
            reads_held,
            connected: true,
            capabilities: &[],
            cache: &cache,
            selection: &selection,
        },
        frame: &mut frame,
        data: &mut data,
    };
    feature.flush(&mut ctx);
    frame.actions
}

fn page_reply(items: Vec<FamilyView>, next: Option<&str>) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Families(Page {
        items,
        next_cursor: next.map(|cursor| workbench_protocol::ids::PageCursor::new(cursor).unwrap()),
        snapshot_revision: Revision(1),
    }))))
}

fn list_cursor(action: &FeatureAction) -> Option<Option<String>> {
    match &action.request {
        FeatureRequest::Query(Query::Workspace(WorkspaceQuery::ListFamilies(page))) => Some(
            page.cursor
                .as_ref()
                .map(|cursor| cursor.as_str().to_owned()),
        ),
        _ => None,
    }
}

fn is_projects(action: &FeatureAction) -> bool {
    matches!(
        action.request,
        FeatureRequest::Query(Query::Workspace(WorkspaceQuery::ListProjects(_)))
    )
}

// Given: a read in the outbox, and a cut that is being replaced
// When: the sidebar is flushed, then flushed again once the cut is installed
// Then: nothing leaves the first time and the read keeps its tag; it leaves once, with that
//       tag, the second time, and its reply leaves nothing waiting
#[test]
fn a_read_waits_for_the_install_with_its_tag_and_leaves_once() {
    let mut feature = WorkspaceFeature::default();
    feature.want_access("p1");
    let waiting = feature.inflight.keys().copied().collect::<Vec<_>>();
    assert_eq!(waiting.len(), 1);

    assert!(flush_with(&mut feature, true).is_empty());
    assert!(flush_with(&mut feature, true).is_empty());
    assert_eq!(
        feature.inflight.keys().copied().collect::<Vec<_>>(),
        waiting
    );
    assert!(feature.notice().is_none(), "a held read is not a failure");

    let sent = flush_with(&mut feature, false);
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].tag, waiting[0]);
    assert!(flush_with(&mut feature, false).is_empty());

    feature.reply(sent[0].tag, access_reply(1));
    assert!(feature.inflight.is_empty() && feature.outbox.is_empty());
}

// Given: a command made on the cut that is being replaced, not yet sent
// When: the sidebar is flushed while the cut is replaced, and after the install
// Then: the command is passed on at once (the queue refuses it and says it was not sent), it is
//       not kept to leave after the install, and the reads beside it are held
#[test]
fn an_unsent_command_is_passed_on_to_be_refused_and_not_kept() {
    let mut feature = WorkspaceFeature::default();
    feature
        .model
        .details
        .insert("t1".into(), detail("t1", 1, "t1"));
    feature.ask("t1", Intent::Rename("renamed".into()));
    feature.want_access("p1");

    let during = flush_with(&mut feature, true);
    assert!(
        matches!(
            during.as_slice(),
            [FeatureAction {
                request: FeatureRequest::Command(_),
                ..
            }]
        ),
        "{during:?}"
    );
    feature.reply(
        during[0].tag,
        FeatureReply::Command(Err(FeatureError::new("Not sent."))),
    );
    feature.reset();

    let after = flush_with(&mut feature, false);
    assert!(
        after
            .iter()
            .all(|action| matches!(action.request, FeatureRequest::Query(_))),
        "the refused command was sent again after the install"
    );
}

// Given: the first page of the family list read on the old cut, whose reply asks for the next
//        page with an old cursor, and a replacement that starts before that page is sent
// When: the sidebar is flushed during the replacement, the new cut is installed, and the lists are
//       read again and answered
// Then: the old page is not sent, neither during nor after; the tag that stood for it is gone;
//       the new first page alone builds the list, and every answer leaves nothing waiting
#[test]
fn an_old_cursors_page_is_dropped_and_the_new_list_is_built_from_its_first_page() {
    let mut feature = WorkspaceFeature {
        stale: true,
        ..Default::default()
    };
    feature.refresh_if_stale();
    let first = flush_with(&mut feature, false);
    let families_tag = first
        .iter()
        .find(|action| list_cursor(action).is_some())
        .expect("the first page was asked")
        .tag;
    let projects_tag = first
        .iter()
        .find(|action| is_projects(action))
        .expect("the projects were asked")
        .tag;

    feature.reply(
        families_tag,
        page_reply(vec![family("old-1", 0, 0)], Some("old-cursor")),
    );
    assert!(
        feature.outbox.iter().any(|out| matches!(
            out,
            Outgoing::Query(_, Query::Workspace(WorkspaceQuery::ListFamilies(page)))
                if page.cursor.is_some()
        )),
        "the old page waits in the outbox"
    );
    assert!(
        flush_with(&mut feature, true).is_empty(),
        "held during the replacement"
    );

    feature.reset();
    assert!(feature.family_pages.is_empty());
    assert!(
        !feature.outbox.iter().any(|out| matches!(
            out,
            Outgoing::Query(_, Query::Workspace(WorkspaceQuery::ListFamilies(_)))
        )),
        "no page of the old list stays in the outbox"
    );
    assert_eq!(
        feature.inflight.keys().copied().collect::<Vec<_>>(),
        [projects_tag],
        "only the projects read of the old cut is still in flight"
    );

    feature.refresh_if_stale();
    let after = flush_with(&mut feature, false);
    let cursors: Vec<_> = after.iter().filter_map(list_cursor).collect();
    assert_eq!(cursors, [None], "the new list starts from its first page");
    let new_tag = after
        .iter()
        .find(|action| list_cursor(action).is_some())
        .unwrap()
        .tag;
    let projects_again = after.iter().find(|action| is_projects(action)).unwrap().tag;

    feature.reply(new_tag, page_reply(vec![family("new-1", 0, 0)], None));
    feature.reply(
        projects_again,
        FeatureReply::Query(Ok(QueryReply::Workspace(WorkspaceReply::Projects(Page {
            items: Vec::new(),
            next_cursor: None,
            snapshot_revision: Revision(1),
        })))),
    );
    feature.reply(
        projects_tag,
        FeatureReply::Query(Err(FeatureError::new("the old cut"))),
    );
    assert_eq!(
        feature.model.families.keys().cloned().collect::<Vec<_>>(),
        ["new-1"],
        "nothing of the old pages is in the list"
    );
    // What the replies queued (the details and accesses of what is known) is sent and answered
    // as well; the sidebar is settled once nothing is waiting.
    loop {
        let sent = flush_with(&mut feature, false);
        if sent.is_empty() {
            break;
        }
        for action in sent {
            feature.reply(
                action.tag,
                FeatureReply::Query(Err(FeatureError::new("not needed"))),
            );
        }
    }
    assert!(feature.settled(), "{:?}", feature.inflight);
}

fn display_pass(
    feature: &mut WorkspaceFeature,
    project: &str,
    reads_held: bool,
) -> Vec<FeatureAction> {
    let cache = Cache::default();
    let selection = Selection {
        project: Some(ProjectId::new(project).unwrap()),
        thread: None,
    };
    let mut frame = FeatureFrame::default();
    let mut data = DataInbox::default();
    let mut ctx = FeatureContext {
        feature: FeatureId::Workspace,
        view: FeatureView {
            reads_held,
            connected: true,
            capabilities: &[],
            cache: &cache,
            selection: &selection,
        },
        frame: &mut frame,
        data: &mut data,
    };
    if !ctx.reads_held() {
        feature.read_for_display(&ctx);
    }
    feature.flush(&mut ctx);
    frame.actions
}

fn names(actions: &[FeatureAction]) -> Vec<String> {
    actions
        .iter()
        .map(|action| format!("{:?}", action.request))
        .collect()
}

// Given: a cut being replaced, and a selection that changes twice during it (A, then B)
// When: the sidebar passes during the replacement, the new cut is installed with B selected and
//       the core answers
// Then: nothing is numbered, queued or sent during the replacement; after the install only B's
//       reads leave, each once, none names A, and nothing is left waiting
#[test]
fn a_selection_changed_during_the_replacement_is_read_once_for_the_one_selected_after_it() {
    let mut feature = WorkspaceFeature::default();
    for project in ["pa", "pb"] {
        assert!(display_pass(&mut feature, project, true).is_empty());
    }
    assert!(feature.outbox.is_empty(), "a read was queued while held");
    assert!(feature.inflight.is_empty(), "a tag was numbered while held");

    feature.reset();
    let after = display_pass(&mut feature, "pb", false);
    let asked = names(&after);
    assert!(
        asked.iter().any(|a| a.contains("ModelChoices")),
        "{asked:?}"
    );
    assert!(asked.iter().any(|a| a.contains("ListSkills")), "{asked:?}");
    assert!(
        asked.iter().all(|a| !a.contains("pa\"")),
        "a read of the first selection was sent: {asked:?}"
    );
    for kind in ["ModelChoices", "ListSkills", "GetProjectAccess"] {
        assert!(
            asked.iter().filter(|a| a.contains(kind)).count() <= 1,
            "{kind} was asked twice: {asked:?}"
        );
    }
    for action in &after {
        feature.reply(
            action.tag,
            FeatureReply::Query(Err(FeatureError::new("not needed"))),
        );
    }
    // What an answer asks for again is for the selected project, and every tag still waiting
    // stands for a request that was sent.
    let again = display_pass(&mut feature, "pb", false);
    assert!(names(&again).iter().all(|a| !a.contains("pa\"")));
    let sent: Vec<u64> = again.iter().map(|action| action.tag).collect();
    assert!(
        feature.inflight.keys().all(|tag| sent.contains(tag)),
        "a tag waits for a request that was not sent: {:?}",
        feature.inflight
    );
}

// Given: reads of selection A that were queued and not sent when the replacement started
// When: the cut is installed with B selected
// Then: A's reads are gone with their tags (nothing in the outbox or in flight names A), and B's
//       reads are the only ones that leave
#[test]
fn reads_queued_for_the_old_selection_are_dropped_with_their_tags_at_the_install() {
    let mut feature = WorkspaceFeature::default();
    display_pass(&mut feature, "pa", true);
    let selection = Selection {
        project: Some(ProjectId::new("pa").unwrap()),
        thread: None,
    };
    feature.want_selection(&selection, &Cache::default());
    assert!(!feature.outbox.is_empty());

    feature.reset();
    assert!(feature.outbox.is_empty(), "{:?}", feature.outbox.len());
    assert!(feature.inflight.is_empty(), "{:?}", feature.inflight);

    let after = display_pass(&mut feature, "pb", false);
    let asked = names(&after);
    assert!(!asked.is_empty());
    assert!(asked.iter().all(|a| !a.contains("pa\"")), "{asked:?}");
}
