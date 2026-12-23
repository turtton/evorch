//! The evaluations that name the selected thread, read for the Subagents band: when they are
//! asked for and not, how a group is opened and a member matched, what the reading says it
//! looked at, and that late answers and the Evaluations screen's own state stay apart. Every
//! answer is delivered by hand, in the order the test wants; nothing waits on a clock.
use super::related::{EvalKey, GROUPS_READ};
use super::tests::{detail, group_answer, group_id, list_answer, member, report_answer, row, view};
use super::*;
use crate::core_client::cache::Cache;
use crate::core_client::features::data::DataInbox;
use crate::core_client::features::{
    FeatureAction, FeatureError, FeatureFrame, FeatureRequest, FeatureView, Selection,
};
use egui_kittest::kittest::Queryable;
use workbench_protocol::{
    ids::{OperationId, PageCursor, ProjectId, ThreadId},
    namespaces::{diagnostics::ReadOutcome, evaluation::EvaluationList},
    operation::OperationState,
    views::Page,
    wire::Revision,
};

/// The evaluation feature with a hand-made context: what it asks for is taken after each call.
struct Rig {
    feature: EvaluationFeature,
    frame: FeatureFrame,
    cache: Cache,
    selection: Selection,
    data: DataInbox,
}

impl Rig {
    fn new() -> Self {
        Self {
            feature: EvaluationFeature::default(),
            frame: FeatureFrame::default(),
            cache: Cache::default(),
            selection: Selection {
                project: Some(ProjectId::new("p").unwrap()),
                thread: None,
            },
            data: DataInbox::default(),
        }
    }

    fn act<R>(
        &mut self,
        act: impl FnOnce(&mut EvaluationFeature, &mut FeatureContext<'_>) -> R,
    ) -> (R, Vec<FeatureAction>) {
        let capabilities = [Capability::Queries];
        let view = FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &capabilities,
            cache: &self.cache,
            selection: &self.selection,
        };
        let mut ctx = FeatureContext {
            feature: FeatureId::Evaluation,
            view,
            frame: &mut self.frame,
            data: &mut self.data,
        };
        let result = act(&mut self.feature, &mut ctx);
        (result, std::mem::take(&mut self.frame.actions))
    }

    /// The thread is shown in the band.
    fn observe(&mut self, thread: &str) -> Vec<FeatureAction> {
        let thread = ThreadId::new(thread).unwrap();
        self.act(|feature, ctx| feature.related_observe(&thread, ctx))
            .1
    }

    fn refresh(&mut self) -> Vec<FeatureAction> {
        self.act(|feature, ctx| feature.related_refresh(ctx)).1
    }

    fn select(&mut self, key: Option<EvalKey>) -> Vec<FeatureAction> {
        self.act(|feature, ctx| feature.related_select(key, ctx)).1
    }

    /// A pass of the dock: the feature is maintained, whether or not its tab is drawn.
    fn pass(&mut self) -> Vec<FeatureAction> {
        self.act(|feature, ctx| {
            feature.maintain(
                ctx,
                Visibility {
                    available: true,
                    expanded: false,
                    minimized: false,
                },
            );
        })
        .1
    }

    fn reply(&mut self, tag: u64, reply: FeatureReply) {
        self.feature.reply(tag, reply);
    }
}

fn thread(id: &str) -> ThreadId {
    ThreadId::new(id).unwrap()
}

fn key(group: &str, member: &str) -> EvalKey {
    EvalKey {
        group: group_id(group),
        member: EvaluationMemberId::new(member).unwrap(),
    }
}

fn list_of(action: &FeatureAction) -> &ListEvaluations {
    match &action.request {
        FeatureRequest::Query(Query::Evaluation(EvaluationQuery::ListEvaluations(list))) => list,
        other => panic!("a list was expected, got {other:?}"),
    }
}

fn group_of(action: &FeatureAction) -> &GetEvaluation {
    match &action.request {
        FeatureRequest::Query(Query::Evaluation(EvaluationQuery::GetEvaluation(get))) => get,
        other => panic!("a group was expected, got {other:?}"),
    }
}

fn report_of(action: &FeatureAction) -> &GetEvaluationReport {
    match &action.request {
        FeatureRequest::Query(Query::Evaluation(EvaluationQuery::GetEvaluationReport(get))) => get,
        other => panic!("a report was expected, got {other:?}"),
    }
}

/// A list answer that says what the core left out.
fn list_with(
    id: &OperationId,
    items: Vec<EvaluationGroupSummary>,
    next_cursor: Option<PageCursor>,
    omitted: u32,
) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::List(Box::new(
        ReadOutcome {
            operation: view(id, OperationState::Ready),
            data: Some(EvaluationList {
                groups: Page {
                    items,
                    next_cursor,
                    snapshot_revision: Revision(1),
                },
                omitted,
                scan_truncated: false,
                problem: None,
            }),
        },
    )))))
}

/// The detail of `group` whose members are listed as (member, thread).
fn group_with(
    id: &OperationId,
    group: &str,
    members: &[(&str, &str)],
    omitted: u32,
) -> FeatureReply {
    let members = members
        .iter()
        .map(|(name, thread)| {
            let mut summary = member(group, name, ArtifactPresence::Present);
            summary.thread_id = (*thread).to_owned();
            summary
        })
        .collect();
    let mut detail = detail(EvaluationGroupPhase::Finished, members);
    detail.group = group_id(group);
    detail.members_omitted = omitted;
    group_answer(id, detail)
}

fn failure() -> FeatureReply {
    FeatureReply::Query(Err(FeatureError::new("the core could not read it")))
}

fn present(group: &str) -> EvaluationGroupSummary {
    row(group, ArtifactPresence::Present)
}

/// Shows t1 and answers its list with `groups`: returns the rig and the group read asked for.
fn listed(groups: &[&str]) -> (Rig, Vec<FeatureAction>) {
    let mut rig = Rig::new();
    let first = rig.observe("t1");
    let items = groups.iter().map(|group| present(group)).collect();
    rig.reply(
        first[0].tag,
        list_answer(&list_of(&first[0]).operation_id, items),
    );
    let next = rig.pass();
    (rig, next)
}

// Given: a band that shows t1
// When: it is shown again and again, the dock passes, then a refresh is asked for, then t2 is
//       shown
// Then: the first display asks for one list of the newest few groups, and nothing more is asked
//       until the refresh (one list) or the other thread's first display (one list)
#[test]
fn a_thread_is_read_when_first_shown_and_when_asked_again_only() {
    let mut rig = Rig::new();
    let first = rig.observe("t1");
    assert_eq!(first.len(), 1);
    let list = list_of(&first[0]);
    assert_eq!(list.page.limit as usize, GROUPS_READ);
    assert!(list.page.cursor.is_none());

    for _ in 0..3 {
        assert!(rig.observe("t1").is_empty());
        assert!(rig.pass().is_empty());
    }
    assert_eq!(rig.refresh().len(), 1);
    assert!(rig.pass().is_empty());

    let other = rig.observe("t2");
    assert_eq!(other.len(), 1);
    assert_eq!(rig.feature.related().subject(), Some(&thread("t2")));
}

// Given: t1's list names three groups to open and one whose record is missing
// When: the groups are answered one by one, the second with a member of the same name as the
//       first's, and the third fails
// Then: only one group is asked for at a time, a member matches when its thread id is exactly
//       t1 (t10, xt1 and an empty one do not), the same member name of another group is a
//       different match, and the failed group is counted and skipped
#[test]
fn groups_are_opened_in_turn_and_only_a_whole_thread_id_matches() {
    let mut rig = Rig::new();
    let first = rig.observe("t1");
    rig.reply(
        first[0].tag,
        list_answer(
            &list_of(&first[0]).operation_id,
            vec![
                present("g-a"),
                present("g-b"),
                row("g-gone", ArtifactPresence::Missing),
                present("g-c"),
            ],
        ),
    );
    let asked = rig.pass();
    assert_eq!(asked.len(), 1);
    assert_eq!(group_of(&asked[0]).group.as_str(), "g-a");
    assert!(rig.pass().is_empty(), "the next group waits for the answer");

    rig.reply(
        asked[0].tag,
        group_with(
            &group_of(&asked[0]).operation_id,
            "g-a",
            &[("m-1", "t1"), ("m-2", "t10"), ("m-3", "xt1"), ("m-4", "")],
            0,
        ),
    );
    let asked = rig.pass();
    assert_eq!(asked.len(), 1);
    assert_eq!(group_of(&asked[0]).group.as_str(), "g-b");
    rig.reply(
        asked[0].tag,
        group_with(
            &group_of(&asked[0]).operation_id,
            "g-b",
            &[("m-1", "t1")],
            0,
        ),
    );
    let asked = rig.pass();
    assert_eq!(group_of(&asked[0]).group.as_str(), "g-c");
    rig.reply(asked[0].tag, failure());
    assert!(rig.pass().is_empty(), "nothing is left to read");

    let related = rig.feature.related();
    let found: Vec<_> = related.found().iter().map(|f| f.key.clone()).collect();
    assert_eq!(found, [key("g-a", "m-1"), key("g-b", "m-1")]);
    assert!(!related.reading());
    let note = related.note();
    assert!(note.contains("Checked 2 groups."), "{note}");
    assert!(
        note.contains("1 group record(s) could not be read"),
        "{note}"
    );
    assert!(note.contains("1 group failed to load"), "{note}");
    assert!(note.contains("Others of this thread may exist"), "{note}");
    assert_eq!(related.summary(), "partial: 2 group(s) checked");
}

// Given: a reading that opened its one group and found no member of t1
// When: nothing was left out, and then the same with an older page, a hidden member and a
//       group the core omitted
// Then: only the first may say that none of the groups read is t1's; the others say what was
//       not confirmed and that others may exist, and never that none exists
#[test]
fn a_reading_never_says_nothing_exists_when_it_left_something_out() {
    let read = |next: Option<PageCursor>, omitted: u32, hidden: u32| {
        let mut rig = Rig::new();
        let first = rig.observe("t1");
        rig.reply(
            first[0].tag,
            list_with(
                &list_of(&first[0]).operation_id,
                vec![present("g-a")],
                next,
                omitted,
            ),
        );
        let asked = rig.pass();
        rig.reply(
            asked[0].tag,
            group_with(
                &group_of(&asked[0]).operation_id,
                "g-a",
                &[("m-1", "t2")],
                hidden,
            ),
        );
        rig.pass();
        (
            rig.feature.related().note(),
            rig.feature.related().summary(),
        )
    };
    let (note, summary) = read(None, 0, 0);
    assert_eq!(
        note,
        "Checked 1 group. None of their members is this thread."
    );
    assert_eq!(summary, "checked 1 group(s)");

    for (next, omitted, hidden, said) in [
        (
            Some(PageCursor::new("c1").unwrap()),
            0,
            0,
            "older groups were not checked",
        ),
        (None, 3, 0, "older groups were not checked"),
        (None, 0, 2, "2 member(s) were not listed"),
    ] {
        let (note, summary) = read(next, omitted, hidden);
        assert!(note.contains(said), "{note}");
        assert!(note.contains("Others of this thread may exist"), "{note}");
        assert!(!note.contains("None of"), "{note}");
        assert!(summary.starts_with("partial"), "{summary}");
    }
}

// Given: a band that shows t1
// When: the list cannot be read
// Then: nothing is found, the reading is not "checking" any more, and it says that none of the
//       thread's evaluations could be confirmed instead of that there are none
#[test]
fn a_list_that_cannot_be_read_is_said_not_hidden() {
    let mut rig = Rig::new();
    let first = rig.observe("t1");
    rig.reply(first[0].tag, failure());
    assert!(rig.pass().is_empty());
    let related = rig.feature.related();
    assert!(related.found().is_empty() && !related.reading());
    assert_eq!(related.summary(), "not checked");
    let note = related.note();
    assert!(note.contains("could not be listed") && note.contains("could be confirmed"));
    assert!(!note.contains("None of"));
}

// Given: a list that is Pending
// When: the core says the operation settled, and the pass runs
// Then: the same list request is asked again under the same operation id, once
#[test]
fn a_settled_operation_is_asked_again_by_the_same_request() {
    let mut rig = Rig::new();
    let first = rig.observe("t1");
    let id = list_of(&first[0]).operation_id.clone();
    rig.reply(
        first[0].tag,
        FeatureReply::Query(Ok(QueryReply::Evaluation(EvaluationReply::List(Box::new(
            ReadOutcome {
                operation: view(&id, OperationState::Pending),
                data: None,
            },
        ))))),
    );
    assert!(rig.pass().is_empty());
    assert!(rig.feature.related().reading());
    rig.feature.event(&UiEvent::Evaluation(
        EvaluationEvent::EvaluationOperationChanged {
            view: view(&id, OperationState::Ready),
        },
    ));
    let again = rig.pass();
    assert_eq!(again.len(), 1);
    assert_eq!(list_of(&again[0]).operation_id, id);
    assert!(rig.pass().is_empty());
}

// Given: a reading of t1 in flight, then a refresh, and then t2 shown instead
// When: the answers of the earlier readings arrive late
// Then: they are dropped: no group is asked for, and nothing of t1 is shown for t2
#[test]
fn a_late_answer_of_an_earlier_reading_is_dropped() {
    let mut rig = Rig::new();
    let first = rig.observe("t1");
    let refreshed = rig.refresh();
    rig.reply(
        first[0].tag,
        list_answer(&list_of(&first[0]).operation_id, vec![present("g-old")]),
    );
    assert!(
        rig.pass().is_empty(),
        "the answer of the first ask is stale"
    );

    rig.reply(
        refreshed[0].tag,
        list_answer(&list_of(&refreshed[0]).operation_id, vec![present("g-a")]),
    );
    let asked = rig.pass();
    assert_eq!(group_of(&asked[0]).group.as_str(), "g-a");
    let group_ask = asked;

    let other = rig.observe("t2");
    rig.reply(
        group_ask[0].tag,
        group_with(
            &group_of(&group_ask[0]).operation_id,
            "g-a",
            &[("m-1", "t1"), ("m-2", "t2")],
            0,
        ),
    );
    assert!(rig.pass().is_empty());
    assert!(rig.feature.related().found().is_empty());
    assert_eq!(rig.feature.related().subject(), Some(&thread("t2")));
    assert_eq!(other.len(), 1);
}

// Given: a thread read, and a member opened and then another
// When: the first report arrives late, then the second
// Then: a report is asked for only when a member is opened, the late one is not shown, the
//       second one is, and closing forgets it
#[test]
fn a_report_is_asked_for_when_a_member_is_opened_and_an_old_one_is_dropped() {
    let (mut rig, _) = listed(&[]);
    assert!(rig.pass().is_empty());

    let one = rig.select(Some(key("g-a", "m-1")));
    assert_eq!(one.len(), 1);
    assert_eq!(report_of(&one[0]).member.as_str(), "m-1");
    let two = rig.select(Some(key("g-a", "m-2")));
    assert_eq!(report_of(&two[0]).member.as_str(), "m-2");

    rig.reply(
        one[0].tag,
        report_answer(&report_of(&one[0]).operation_id, "the first report"),
    );
    assert!(rig.feature.related().report().is_none());
    rig.reply(
        two[0].tag,
        report_answer(&report_of(&two[0]).operation_id, "the second report"),
    );
    assert_eq!(
        rig.feature
            .related()
            .report()
            .and_then(|report| report.text.as_ref())
            .map(|text| text.text.as_str()),
        Some("the second report")
    );
    assert_eq!(rig.feature.related().selected(), Some(&key("g-a", "m-2")));

    assert!(rig.select(None).is_empty());
    assert!(rig.feature.related().report().is_none());
    assert!(rig.feature.related().selected().is_none());
}

// Given: a member opened in the band
// When: a new session begins and the thread is shown again, and a refresh is asked for
// Then: the list and the opened member's report are asked for again each time, and the
//       member stays opened; a thread switch drops it
#[test]
fn an_opened_member_is_read_again_with_its_thread_and_dropped_with_it() {
    let (mut rig, _) = listed(&[]);
    rig.select(Some(key("g-a", "m-1")));

    rig.feature.reset();
    assert!(rig.pass().is_empty());
    let again = rig.observe("t1");
    assert_eq!(again.len(), 2);
    list_of(&again[0]);
    assert_eq!(report_of(&again[1]).member.as_str(), "m-1");

    let refreshed = rig.refresh();
    assert_eq!(refreshed.len(), 2);

    rig.observe("t2");
    assert!(rig.feature.related().selected().is_none());
}

// Given: the Evaluations screen with its list answered and a group opened, and a band reading
//        of t1 begun on the same feature
// When: both answer, in either order
// Then: the screen still shows its own groups and members and asked for nothing more, the
//       band's matches are its own, and the screen's selection is not moved by the band
#[test]
fn the_band_and_the_screen_read_apart() {
    use crate::core_client::features::execution::tests::{answer, asked, query_of, screen};
    let mut screen = screen(Box::new(EvaluationFeature::manual()), Some("t1"));
    let first = asked(&mut screen);
    assert_eq!(first.len(), 1);
    let Query::Evaluation(EvaluationQuery::ListEvaluations(screen_list)) = query_of(&first[0])
    else {
        panic!("a list was expected");
    };
    let screen_list_id = screen_list.operation_id.clone();

    let band = {
        let capabilities = [Capability::Queries];
        let state = screen.state_mut();
        let view = FeatureView {
            reads_held: false,
            connected: true,
            capabilities: &capabilities,
            cache: &state.cache,
            selection: &state.selection,
        };
        let mut frame = FeatureFrame::default();
        let mut data = DataInbox::default();
        let mut ctx = FeatureContext {
            feature: FeatureId::Evaluation,
            view,
            frame: &mut frame,
            data: &mut data,
        };
        state
            .feature
            .as_evaluation_mut()
            .unwrap()
            .related_observe(&thread("t1"), &mut ctx);
        frame.actions
    };
    assert_eq!(band.len(), 1);
    let band_list = list_of(&band[0]).clone();
    assert_ne!(band_list.operation_id, screen_list_id);

    answer(
        &mut screen,
        band[0].tag,
        list_answer(&band_list.operation_id, vec![present("g-band")]),
    );
    assert!(screen.query_by_label("g-band").is_none());
    answer(
        &mut screen,
        first[0].tag,
        list_answer(&screen_list_id, vec![present("g-ok")]),
    );
    screen.get_by_label("g-ok");
    assert!(screen.query_by_label("g-band").is_none());
    let feature = screen.state().feature.as_evaluation().unwrap();
    assert!(feature.selected.is_none() && feature.member.is_none());
    assert!(feature.related().reading());
}

// Given: a list and then a group read, each of which the core's event said had settled before
//        the answer that carries its data arrived
// When: that first answer with data is taken, the pass runs, and the same answer comes again
// Then: it is applied once: the list is not asked again nor its groups queued twice, and the
//       group's answer is not counted as one that failed
#[test]
fn an_answer_after_its_event_is_applied_once() {
    let mut rig = Rig::new();
    let first = rig.observe("t1");
    let list_id = list_of(&first[0]).operation_id.clone();
    rig.feature.event(&UiEvent::Evaluation(
        EvaluationEvent::EvaluationOperationChanged {
            view: view(&list_id, OperationState::Ready),
        },
    ));
    rig.reply(first[0].tag, list_answer(&list_id, vec![present("g-a")]));
    rig.reply(first[0].tag, list_answer(&list_id, vec![present("g-a")]));
    let asked = rig.pass();
    assert_eq!(asked.len(), 1, "the group alone is asked for: {asked:?}");
    let group_id = group_of(&asked[0]).operation_id.clone();
    assert_eq!(group_of(&asked[0]).group.as_str(), "g-a");

    rig.feature.event(&UiEvent::Evaluation(
        EvaluationEvent::EvaluationOperationChanged {
            view: view(&group_id, OperationState::Ready),
        },
    ));
    let answer = || group_with(&group_id, "g-a", &[("m-1", "t1")], 0);
    rig.reply(asked[0].tag, answer());
    rig.reply(asked[0].tag, answer());
    assert!(rig.pass().is_empty(), "nothing is asked again");

    let related = rig.feature.related();
    assert_eq!(related.found().len(), 1);
    assert!(!related.reading());
    assert_eq!(related.summary(), "checked 1 group(s)");
    assert!(!related.note().contains("Not confirmed"));
}
