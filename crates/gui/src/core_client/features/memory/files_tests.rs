//! The instruction-review section drawn headless: nothing is read before it is opened, an
//! observation cannot be applied, and an apply names only the proposal and the digest shown.
use super::files::hunk_place;
use super::files::{APPLY, CLOSE, CONFIRM, READ_AGAIN, SECTION, START};
use super::*;
use crate::core_client::features::{
    FeatureAction, FeatureRequest,
    execution::tests::{answer, asked, command_of, screen},
};
use egui_kittest::kittest::Queryable;
use workbench_protocol::{
    commands::CommandReply,
    ids::FileProposalId,
    namespaces::improvement::files::{
        DiffHunk, DiffLine, DiffLineKind, FileDecision, FileKind, FileProposalDetail,
        FileProposalList, FileProposalSummary, FileScope, ProposalKind, ProposalState,
        ReviewJobState, ReviewJobStatus, ReviewStart, ReviewTargetList, ReviewTargetView,
        StartInstructionReview,
    },
    namespaces::improvement::{
        ImprovementCommand, ImprovementQuery, ImprovementReply, ImprovementResult,
    },
};

type TestScreen =
    egui_kittest::Harness<'static, crate::core_client::features::execution::tests::Screen>;

const DIGEST: &str = "dddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddddd";
const PREVIEW: &str = "eeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee";

fn proposal(id: &str, kind: ProposalKind, state: ProposalState) -> FileProposalSummary {
    FileProposalSummary {
        proposal: FileProposalId::new(id).unwrap(),
        kind,
        state,
        scope: FileScope::Project,
        file_kind: FileKind::AgentsMd,
        target: "AGENTS.md".into(),
        headline: "Two sentences say the same thing.".into(),
        digest: DIGEST.into(),
        created_ms: 1,
    }
}

fn detail(summary: FileProposalSummary, truncated: bool) -> FileProposalDetail {
    FileProposalDetail {
        summary,
        reason: "Two sentences say the same thing.".into(),
        review_rationale: "Checked both.".into(),
        location: "AGENTS.md".into(),
        hunks: vec![DiffHunk {
            start_line: Some(9),
            heading: Some("# Release".into()),
            lines: vec![
                DiffLine {
                    kind: DiffLineKind::Removed,
                    text: "Run the formatter.".into(),
                },
                DiffLine {
                    kind: DiffLineKind::Added,
                    text: "Run the formatter before committing.".into(),
                },
            ],
        }],
        preview_digest: Some(PREVIEW.into()),
        truncated,
        message: None,
    }
}

fn reply(reply: ImprovementReply) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Improvement(reply)))
}

fn tag_of(actions: &[FeatureAction], wanted: impl Fn(&ImprovementQuery) -> bool) -> u64 {
    actions
        .iter()
        .find(|action| {
            matches!(&action.request,
                FeatureRequest::Query(Query::Improvement(query)) if wanted(query))
        })
        .expect("the query was asked")
        .tag
}

/// The section opened, with `proposals` listed and one user skill offered.
fn opened(proposals: Vec<FileProposalSummary>) -> TestScreen {
    let mut screen = screen(Box::<MemoryFeature>::default(), None);
    let first = asked(&mut screen);
    assert!(
        first.iter().all(|action| matches!(
            &action.request,
            FeatureRequest::Query(Query::Memory(MemoryQuery::ListMemory(_)))
        )),
        "the section reads nothing before it is opened"
    );
    screen.get_by_label(SECTION).click();
    let actions = asked(&mut screen);
    let list = tag_of(&actions, |q| {
        matches!(q, ImprovementQuery::ListFileProposals(_))
    });
    let targets = tag_of(&actions, |q| {
        matches!(q, ImprovementQuery::ListReviewTargets(_))
    });
    answer(
        &mut screen,
        list,
        reply(ImprovementReply::FileProposals(FileProposalList {
            proposals,
        })),
    );
    answer(
        &mut screen,
        targets,
        reply(ImprovementReply::ReviewTargets(ReviewTargetList {
            enabled: true,
            targets: vec![ReviewTargetView {
                scope: FileScope::User,
                kind: FileKind::Skill,
                key: "skill:mine".into(),
                label: "skill mine".into(),
                location: "~/.agents/skills/mine/SKILL.md".into(),
            }],
        })),
    );
    if std::env::var_os("EVORCH_CORE_CLIENT_CAPTURE").is_some() {
        screen.set_size(egui::vec2(900.0, 700.0));
        crate::theme::install(&screen.ctx);
        screen.run_steps(4);
        crate::core_client::features::execution::tests::capture(&mut screen, "memory-instructions");
    }
    screen
}

fn open_detail(screen: &mut TestScreen, detail: FileProposalDetail) {
    screen.get_by_label("AGENTS.md").click();
    let actions = asked(screen);
    let tag = tag_of(&actions, |q| {
        matches!(q, ImprovementQuery::GetFileProposal(_))
    });
    answer(
        screen,
        tag,
        reply(ImprovementReply::FileProposal(Box::new(detail))),
    );
}

fn started(screen: &mut TestScreen) -> (StartInstructionReview, u64) {
    screen.get_by_label(START).click();
    let actions = asked(screen);
    match command_of(&actions[0]) {
        Command::Improvement(ImprovementCommand::StartInstructionReview(start)) => {
            (start.clone(), actions[0].tag)
        }
        other => panic!("a review start was expected, got {other:?}"),
    }
}

#[test]
fn a_user_file_is_reviewed_only_when_it_is_ticked() {
    let mut screen = opened(vec![]);
    let (untouched, tag) = started(&mut screen);
    assert!(untouched.user_files.is_empty());
    assert!(untouched.memory && untouched.project_instructions && untouched.project_skills);
    answer(
        &mut screen,
        tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::ReviewStart(ReviewStart::Started {
                job: "manual-review:op-1".into(),
            }),
        )))),
    );
    let job = job_asked(&mut screen);
    job_is(&mut screen, job, ReviewJobState::Running, 0);
    screen
        .get_by_label_contains("affects every project")
        .click();
    screen.run();
    let (chosen, _) = started(&mut screen);
    assert_eq!(chosen.user_files.len(), 1);
    assert_eq!(chosen.user_files[0].key, "skill:mine");
}

#[test]
fn an_observation_has_a_close_button_and_no_apply_button() {
    let mut screen = opened(vec![proposal(
        "fp-adv",
        ProposalKind::Advisory,
        ProposalState::Pending,
    )]);
    open_detail(
        &mut screen,
        detail(
            proposal("fp-adv", ProposalKind::Advisory, ProposalState::Pending),
            false,
        ),
    );
    assert!(screen.query_by_label(APPLY).is_none());
    screen.get_by_label_contains("Observation only");
    screen.get_by_label(CLOSE).click();
    let actions = asked(&mut screen);
    assert!(matches!(
        command_of(&actions[0]),
        Command::Improvement(ImprovementCommand::DismissFileProposal(_))
    ));
}

#[test]
fn an_apply_needs_a_second_click_and_names_only_the_proposal_and_the_digest_shown() {
    let mut screen = opened(vec![proposal(
        "fp-1",
        ProposalKind::FileEdit,
        ProposalState::Pending,
    )]);
    open_detail(
        &mut screen,
        detail(
            proposal("fp-1", ProposalKind::FileEdit, ProposalState::Pending),
            false,
        ),
    );
    screen.get_by_label("- Run the formatter.");
    screen.get_by_label("+ Run the formatter before committing.");
    screen.get_by_label(APPLY).click();
    screen.run();
    assert!(
        asked(&mut screen)
            .iter()
            .all(|action| matches!(action.request, FeatureRequest::Query(_))),
        "the first click writes nothing"
    );
    screen.get_by_label(CONFIRM).click();
    let actions = asked(&mut screen);
    let Command::Improvement(ImprovementCommand::ConfirmFileProposal(decide)) =
        command_of(&actions[0])
    else {
        panic!("a confirmation was expected");
    };
    assert_eq!(decide.proposal.as_str(), "fp-1");
    assert_eq!(decide.expected_digest, DIGEST);
    assert_eq!(decide.preview_digest.as_deref(), Some(PREVIEW));
    assert_eq!(decide.project.as_str(), "p");
    let tag = actions[0].tag;
    answer(
        &mut screen,
        tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::FileDecision(FileDecision {
                proposal: decide.proposal.clone(),
                state: ProposalState::Applied,
                changed: true,
                message: None,
            }),
        )))),
    );
    screen.get_by_label("The change was written to the file.");
}

#[test]
fn a_change_too_large_to_show_whole_cannot_be_applied() {
    let mut screen = opened(vec![proposal(
        "fp-1",
        ProposalKind::FileEdit,
        ProposalState::Pending,
    )]);
    open_detail(
        &mut screen,
        detail(
            proposal("fp-1", ProposalKind::FileEdit, ProposalState::Pending),
            true,
        ),
    );
    assert!(screen.query_by_label(APPLY).is_none());
    screen.get_by_label(super::files::TOO_LARGE);
}

#[test]
fn a_change_is_shown_with_its_line_and_the_heading_it_stands_under() {
    let mut hunk = detail(
        proposal("fp-1", ProposalKind::FileEdit, ProposalState::Pending),
        false,
    )
    .hunks
    .remove(0);
    assert_eq!(hunk_place(&hunk), "line 9, under # Release");
    hunk.heading = None;
    assert_eq!(hunk_place(&hunk), "line 9, before any heading");
    hunk.start_line = None;
    assert!(hunk_place(&hunk).starts_with("position unknown"));
}

fn job_asked(screen: &mut TestScreen) -> u64 {
    let actions = asked(screen);
    tag_of(
        &actions,
        |q| matches!(q, ImprovementQuery::GetReviewJob(get) if get.job == "manual-review:op-1"),
    )
}

fn job_is(screen: &mut TestScreen, tag: u64, state: ReviewJobState, proposals: u32) {
    answer(
        screen,
        tag,
        reply(ImprovementReply::ReviewJob(ReviewJobStatus {
            state,
            proposals,
        })),
    );
}

fn start_answered(screen: &mut TestScreen) {
    let (_, tag) = started(screen);
    answer(
        screen,
        tag,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::ReviewStart(ReviewStart::Started {
                job: "manual-review:op-1".into(),
            }),
        )))),
    );
}

#[test]
fn a_started_review_is_followed_until_it_ends_and_each_ending_reads_differently() {
    for (state, proposals, said, failed) in [
        (
            ReviewJobState::Finished,
            0,
            "no proposal for instruction files",
            false,
        ),
        (
            ReviewJobState::Finished,
            2,
            "2 proposals for instruction files",
            false,
        ),
        (
            ReviewJobState::Failed,
            0,
            "The review failed; it made no proposal",
            true,
        ),
        (
            ReviewJobState::Stopped,
            1,
            "was stopped; it made 1 proposal",
            true,
        ),
    ] {
        let mut screen = opened(vec![]);
        start_answered(&mut screen);
        // Running: asked again whenever the learning jobs change, and told as running.
        let first = job_asked(&mut screen);
        job_is(&mut screen, first, ReviewJobState::Running, 0);
        screen.get_by_label_contains("The review is running");
        screen.state_mut().feature.event(&UiEvent::Improvement(
            ImprovementEvent::FileProposalsChanged {},
        ));
        let again = job_asked(&mut screen);
        job_is(&mut screen, again, state, proposals);
        screen.get_by_label_contains(said);
        assert!(
            screen.query_by_label_contains("is running").is_none(),
            "{state:?} is not shown as running"
        );
        assert_eq!(failed, state != ReviewJobState::Finished);
        // Once it ended it is not asked about again.
        screen.state_mut().feature.event(&UiEvent::Improvement(
            ImprovementEvent::FileProposalsChanged {},
        ));
        assert!(
            !asked(&mut screen).iter().any(|action| matches!(
                &action.request,
                FeatureRequest::Query(Query::Improvement(ImprovementQuery::GetReviewJob(_)))
            )),
            "{state:?}"
        );
    }
}

#[test]
fn a_change_without_its_place_has_no_apply_and_can_be_read_again() {
    let mut screen = opened(vec![proposal(
        "fp-1",
        ProposalKind::FileEdit,
        ProposalState::Pending,
    )]);
    let mut shown = detail(
        proposal("fp-1", ProposalKind::FileEdit, ProposalState::Pending),
        false,
    );
    shown.preview_digest = None;
    shown.hunks[0].start_line = None;
    open_detail(&mut screen, shown);
    assert!(screen.query_by_label(APPLY).is_none());
    screen.get_by_label_contains("cannot be shown in its place");
    screen.get_by_label(READ_AGAIN).click();
    let actions = asked(&mut screen);
    let tag = tag_of(&actions, |q| {
        matches!(q, ImprovementQuery::GetFileProposal(_))
    });
    answer(
        &mut screen,
        tag,
        reply(ImprovementReply::FileProposal(Box::new(detail(
            proposal("fp-1", ProposalKind::FileEdit, ProposalState::Pending),
            false,
        )))),
    );
    screen.get_by_label(APPLY);
}

fn switch_to(screen: &mut TestScreen, project: &str) {
    screen.state_mut().selection.project = Some(ProjectId::new(project).unwrap());
    screen.run();
}

#[test]
fn a_review_started_in_one_project_is_followed_after_the_others_are_visited() {
    let mut screen = opened(vec![]);
    let (_, start) = started(&mut screen);
    // The person moves to project q before the start is answered.
    switch_to(&mut screen, "q");
    answer(
        &mut screen,
        start,
        FeatureReply::Command(Ok(CommandReply::with_result(CommandResult::Improvement(
            ImprovementResult::ReviewStart(ReviewStart::Started {
                job: "manual-review:op-1".into(),
            }),
        )))),
    );
    screen.run();
    assert!(
        screen
            .query_by_label_contains("The review is running")
            .is_none(),
        "q shows nothing of p's review"
    );
    let _ = asked(&mut screen);
    // An answer about p's job that arrives while q is shown does not touch q's line.
    switch_to(&mut screen, "p");
    screen.get_by_label(SECTION).click();
    let job = job_asked(&mut screen);
    switch_to(&mut screen, "q");
    job_is(&mut screen, job, ReviewJobState::Finished, 3);
    screen.run();
    assert!(
        screen
            .query_by_label_contains("3 proposals for instruction files")
            .is_none(),
        "a late answer for p is not shown under q"
    );
    // Back in p the job is asked for again and its end is shown.
    switch_to(&mut screen, "p");
    screen.get_by_label(SECTION).click();
    let again = job_asked(&mut screen);
    job_is(&mut screen, again, ReviewJobState::Finished, 3);
    screen.get_by_label_contains("3 proposals for instruction files");
}
