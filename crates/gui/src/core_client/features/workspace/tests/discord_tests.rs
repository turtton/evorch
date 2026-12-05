//! The Discord status of the Projects tab: what is asked, when an answer or a notice changes
//! the view, and what the project row, the intake thread row and the settings card draw.
use super::*;
use crate::core_client::features::FeatureRequest;
use egui_kittest::kittest::Queryable;
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordBindingView, DiscordConnectionState, DiscordReplyPause,
    DiscordReplyState, ProjectDiscordStatus,
};

fn binding(replies: DiscordReplyState, sync_incomplete: bool) -> DiscordBindingStatus {
    DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
        binding: "main".into(),
        channel_id: "222".into(),
        intake_thread: "intake".into(),
        connection: DiscordConnectionState::Connected {
            verified_at_ms: None,
        },
        replies,
        sync_incomplete,
    }))
}

fn answer(project: &str, revision: u64, binding_status: DiscordBindingStatus) -> FeatureReply {
    FeatureReply::Query(Ok(QueryReply::Settings(
        SettingsReply::ProjectDiscordStatus(ProjectDiscordStatus {
            project: ProjectId::new(project).unwrap(),
            revision,
            binding_status,
        }),
    )))
}

fn asked_discord(feature: &mut WorkspaceFeature) -> Vec<(u64, String)> {
    feature
        .take_outbox()
        .into_iter()
        .filter_map(|outgoing| match outgoing {
            Outgoing::Query(
                tag,
                Query::Settings(SettingsQuery::GetProjectDiscordStatus { project }),
            ) => Some((tag, project.to_string())),
            _ => None,
        })
        .collect()
}

fn shown_revision(feature: &WorkspaceFeature, project: &str) -> Option<u64> {
    match feature.discord_state(project)? {
        discord::DiscordState::Ready { revision, .. } => Some(*revision),
        discord::DiscordState::Unavailable => None,
    }
}

fn changed(feature: &mut WorkspaceFeature, project: &str, revision: u64) {
    feature.discord_changed(project, revision);
}

// Given: a project the view has nothing for
// When: the sidebar wants it on several passes
// Then: exactly one read is sent, and nothing more once the answer is in
#[test]
fn a_status_is_read_once_and_not_on_every_pass() {
    let mut feature = WorkspaceFeature::default();
    feature.want_discord("p");
    feature.want_discord("p");
    let asks = asked_discord(&mut feature);
    assert_eq!(asks.len(), 1, "{asks:?}");
    feature.want_discord("p");
    assert!(asked_discord(&mut feature).is_empty(), "still awaited");
    feature.on_reply(
        asks[0].0,
        answer("p", 4, DiscordBindingStatus::NotConfigured),
    );
    feature.want_discord("p");
    assert!(asked_discord(&mut feature).is_empty(), "already here");
    assert_eq!(shown_revision(&feature, "p"), Some(4));
}

// Given: a status shown at revision 5
// When: notices name 5, 3 and then 6
// Then: only the one above what is shown reads again, and not twice while that read is awaited
#[test]
fn a_notice_reads_again_only_when_it_is_newer_than_what_is_shown() {
    let mut feature = WorkspaceFeature::default();
    feature.want_discord("p");
    let first = asked_discord(&mut feature)[0].0;
    feature.on_reply(first, answer("p", 5, DiscordBindingStatus::NotConfigured));
    changed(&mut feature, "p", 5);
    changed(&mut feature, "p", 3);
    assert!(asked_discord(&mut feature).is_empty());
    changed(&mut feature, "p", 6);
    changed(&mut feature, "p", 7);
    let asks = asked_discord(&mut feature);
    assert_eq!(asks.len(), 1, "{asks:?}");
    feature.on_reply(
        asks[0].0,
        answer("p", 7, binding(DiscordReplyState::Approval, false)),
    );
    assert_eq!(shown_revision(&feature, "p"), Some(7));
    assert!(asked_discord(&mut feature).is_empty());
}

// Given: a read that was served before a change the core then named
// When: its answer arrives
// Then: it is shown and the project is read once more, so the newer state is not lost
#[test]
fn a_change_named_while_a_read_is_on_its_way_is_read_afterwards() {
    let mut feature = WorkspaceFeature::default();
    feature.want_discord("p");
    let first = asked_discord(&mut feature)[0].0;
    feature.on_reply(first, answer("p", 1, DiscordBindingStatus::NotConfigured));
    changed(&mut feature, "p", 2);
    let second = asked_discord(&mut feature)[0].0;
    changed(&mut feature, "p", 3);
    feature.on_reply(
        second,
        answer("p", 2, binding(DiscordReplyState::Approval, false)),
    );
    let third = asked_discord(&mut feature);
    assert_eq!(third.len(), 1, "the notice for 3 is read after the answer");
    feature.on_reply(
        third[0].0,
        answer(
            "p",
            3,
            binding(
                DiscordReplyState::Paused {
                    reason: DiscordReplyPause::Forbidden,
                },
                false,
            ),
        ),
    );
    assert_eq!(shown_revision(&feature, "p"), Some(3));
}

// Given: a GUI that showed revision 900 of one core
// When: it reconnects (the feature is reset) to a core that counts from 1, and a read that was
//       asked on the old connection answers late
// Then: nothing of the old view is kept, the late answer is dropped, and the new core's status
//       (revision 2) is shown even though 2 < 900
#[test]
fn a_new_core_with_a_smaller_revision_replaces_what_the_old_one_showed() {
    let mut feature = WorkspaceFeature::default();
    feature.want_discord("p");
    let old = asked_discord(&mut feature)[0].0;
    feature.on_reply(
        old,
        answer(
            "p",
            900,
            binding(
                DiscordReplyState::Paused {
                    reason: DiscordReplyPause::Unauthorized,
                },
                true,
            ),
        ),
    );
    changed(&mut feature, "p", 901);
    let in_flight = asked_discord(&mut feature)[0].0;
    assert_eq!(shown_revision(&feature, "p"), Some(900));

    feature.reset();
    assert!(
        feature.discord_state("p").is_none(),
        "the old view is dropped"
    );
    feature.on_reply(
        in_flight,
        answer("p", 901, binding(DiscordReplyState::Approval, false)),
    );
    assert!(
        feature.discord_state("p").is_none(),
        "an answer of the old connection is not applied"
    );
    changed(&mut feature, "p", 1);
    feature.want_discord("p");
    let fresh = asked_discord(&mut feature);
    assert_eq!(fresh.len(), 1, "the new connection reads again: {fresh:?}");
    feature.on_reply(
        fresh[0].0,
        answer("p", 2, binding(DiscordReplyState::Approval, false)),
    );
    assert_eq!(shown_revision(&feature, "p"), Some(2));
    let Some(discord::DiscordState::Ready { status, .. }) = feature.discord_state("p") else {
        panic!("the new status is shown");
    };
    assert_eq!(*status, binding(DiscordReplyState::Approval, false));
}

// Given: a read the core refused
// When: nothing else happens, then the core names a change, then the dialog opens again
// Then: the status shows as unavailable without being asked for each pass, and a notice or the
//       dialog asks once more
#[test]
fn a_failed_read_is_shown_and_asked_again_only_on_a_notice_or_a_new_opening() {
    let mut feature = WorkspaceFeature::default();
    feature.want_discord("p");
    let tag = asked_discord(&mut feature)[0].0;
    feature.on_reply(tag, FeatureReply::Query(Err(FeatureError::new("no"))));
    assert_eq!(
        feature.discord_state("p"),
        Some(&discord::DiscordState::Unavailable)
    );
    feature.want_discord("p");
    assert!(asked_discord(&mut feature).is_empty());

    changed(&mut feature, "p", 1);
    feature.want_discord("p");
    assert_eq!(asked_discord(&mut feature).len(), 1);

    let tag = feature.inflight.keys().next_back().copied().unwrap();
    feature.on_reply(tag, FeatureReply::Query(Err(FeatureError::new("no"))));
    feature.reread_unavailable_discord("p");
    feature.want_discord("p");
    assert_eq!(asked_discord(&mut feature).len(), 1);
}

fn two_projects() -> egui_kittest::Harness<'static, Screen> {
    let mut harness = screen(false);
    {
        let state = harness.state_mut();
        state
            .cache
            .projects
            .insert("q".into(), project("q", "dotnix"));
        for id in ["intake", "work"] {
            state
                .cache
                .threads
                .insert(id.into(), summary(id, ThreadState::Idle));
        }
        let mut other = summary("q-intake", ThreadState::Idle);
        other.project = ProjectId::new("q").unwrap();
        state.cache.threads.insert("q-intake".into(), other);
    }
    harness.run();
    harness
}

fn discord_reads(screen: &Screen) -> Vec<String> {
    screen
        .frame
        .actions
        .iter()
        .filter_map(|action| match &action.request {
            FeatureRequest::Query(Query::Settings(SettingsQuery::GetProjectDiscordStatus {
                project,
            })) => Some(project.to_string()),
            _ => None,
        })
        .collect()
}

fn read_tag(screen: &Screen, project: &str) -> u64 {
    screen
        .frame
        .actions
        .iter()
        .find_map(|action| match &action.request {
            FeatureRequest::Query(Query::Settings(SettingsQuery::GetProjectDiscordStatus {
                project: asked,
            })) if asked.as_str() == project => Some(action.tag),
            _ => None,
        })
        .expect("the project was read")
}

// Given: two projects, a normal thread and an intake thread in the first
// When: the sidebar is drawn for several frames, the core says the first has stopped replies
//       and an incomplete sync, and the person presses its Discord icon
// Then: each project is read once; the first shows the icon (named by the reason), the chip
//       stands on its intake row only, the second shows neither, and the icon opens the
//       settings of the first project
#[test]
fn the_icon_and_the_chip_belong_to_their_own_project_and_row() {
    let mut harness = two_projects();
    harness.run_steps(3);
    let mut reads = discord_reads(harness.state());
    reads.sort();
    assert_eq!(reads, ["p", "q"], "one read per project, not one per frame");
    let (p_tag, q_tag) = (
        read_tag(harness.state(), "p"),
        read_tag(harness.state(), "q"),
    );
    harness.state_mut().feature.on_reply(
        p_tag,
        answer(
            "p",
            2,
            binding(
                DiscordReplyState::Paused {
                    reason: DiscordReplyPause::Unauthorized,
                },
                true,
            ),
        ),
    );
    harness
        .state_mut()
        .feature
        .on_reply(q_tag, answer("q", 1, DiscordBindingStatus::NotConfigured));
    harness.run_steps(3);
    capture(&mut harness, "discord-sidebar");

    let icon_name =
        "Discord: Replies stopped · bot token rejected (401). Click to open Project settings.";
    harness.get_by_label(icon_name);
    assert_eq!(
        harness.query_all_by_label_contains("Discord: ").count(),
        1,
        "the project without a binding has no icon"
    );
    let chip = harness.get_by_label("Sync incomplete");
    assert_eq!(harness.query_all_by_label("Sync incomplete").count(), 1);
    let intake = harness.get_by_label("intake");
    let work = harness.get_by_label("work");
    let (chip, intake, work) = (chip.rect(), intake.rect(), work.rect());
    assert!(
        chip.center().y >= intake.top() && chip.center().y <= intake.bottom(),
        "the chip {chip:?} stands on the intake row {intake:?}"
    );
    assert!(
        chip.center().y < work.top() || chip.center().y > work.bottom(),
        "and not on the other thread {work:?}"
    );

    harness.get_by_label(icon_name).click();
    harness.run_steps(3);
    assert!(matches!(
        harness.state().feature.dialog,
        Some(Dialog::Settings(ref project)) if project.as_str() == "p"
    ));
}

// Given: the first project's sync is incomplete and the chip is shown
// When: the core says the sync is complete (a newer revision)
// Then: the chip is gone and the icon loses its warning
#[test]
fn the_chip_goes_when_the_core_says_the_sync_is_complete() {
    let mut harness = two_projects();
    harness.run_steps(2);
    let p_tag = read_tag(harness.state(), "p");
    harness.state_mut().feature.on_reply(
        p_tag,
        answer("p", 1, binding(DiscordReplyState::Approval, true)),
    );
    harness.run_steps(2);
    harness.get_by_label("Sync incomplete");
    changed(&mut harness.state_mut().feature, "p", 2);
    harness.run_steps(2);
    let again = harness
        .state_mut()
        .feature
        .inflight
        .iter()
        .find_map(|(tag, what)| matches!(what, Inflight::Discord(p, _) if p == "p").then_some(*tag))
        .expect("the notice read the project again");
    harness.state_mut().feature.on_reply(
        again,
        answer("p", 2, binding(DiscordReplyState::Approval, false)),
    );
    harness.run_steps(2);
    assert!(harness.query_by_label("Sync incomplete").is_none());
    harness.get_by_label("Discord: Connected. Click to open Project settings.");
}

// Given: the settings of a project that is open
// When: the core names a change to another project only
// Then: this project is not read again
#[test]
fn a_change_of_another_project_does_not_read_this_one() {
    let mut feature = WorkspaceFeature::default();
    feature.want_discord("p");
    feature.want_discord("q");
    for (tag, project) in asked_discord(&mut feature) {
        feature.on_reply(
            tag,
            answer(&project, 5, DiscordBindingStatus::NotConfigured),
        );
    }
    changed(&mut feature, "q", 6);
    let asks = asked_discord(&mut feature);
    assert_eq!(asks.len(), 1);
    assert_eq!(asks[0].1, "q");
}

// Given: the client's feature set with a status shown at revision 900
// When: the core's notice for the project arrives as a delivered event, and then a new session
//       starts from a core whose revisions begin again at 1
// Then: the event reaches the workspace feature and asks again; the new session drops the old
//       view and shows the new core's smaller revision
#[test]
fn the_event_reaches_the_workspace_and_a_new_session_starts_from_nothing() {
    let mut features = crate::core_client::features::Features::default();
    {
        let workspace = features.workspace_mut().unwrap();
        workspace.want_discord("p");
        let tag = asked_discord(workspace)[0].0;
        workspace.on_reply(tag, answer("p", 900, DiscordBindingStatus::NotConfigured));
    }
    features.event(&UiEvent::Settings(
        workbench_protocol::namespaces::settings::SettingsEvent::ProjectDiscordStatusChanged {
            project: ProjectId::new("p").unwrap(),
            revision: 901,
        },
    ));
    let workspace = features.workspace_mut().unwrap();
    assert_eq!(
        asked_discord(workspace).len(),
        1,
        "the notice is read again"
    );

    features.begin_session(&[], vec![]);
    let workspace = features.workspace_mut().unwrap();
    assert!(workspace.discord_state("p").is_none());
    workspace.want_discord("p");
    let fresh = asked_discord(workspace);
    workspace.on_reply(
        fresh[0].0,
        answer("p", 1, binding(DiscordReplyState::Approval, false)),
    );
    assert_eq!(shown_revision(workspace, "p"), Some(1));
}

/// Saves the frame to `EVORCH_CORE_CLIENT_CAPTURE`, with `-{suffix}` on the stem; nothing when
/// the variable is unset. The images are attached to the pull request, never committed.
pub(in crate::core_client::features::workspace) fn capture<S>(
    harness: &mut egui_kittest::Harness<'_, S>,
    suffix: &str,
) {
    let Ok(path) = std::env::var("EVORCH_CORE_CLIENT_CAPTURE") else {
        return;
    };
    let mut path = std::path::PathBuf::from(path);
    let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
    path.set_file_name(format!("{stem}-{suffix}.png"));
    harness.render().unwrap().save(path).unwrap();
}
