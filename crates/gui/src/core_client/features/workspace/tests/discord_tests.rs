//! The Discord status of the Projects tab: what is asked, when an answer or a notice changes
//! the view, and what the project row, the intake thread row and the settings card draw.
use super::*;
use crate::core_client::features::FeatureRequest;
use egui_kittest::kittest::Queryable;
use workbench_protocol::namespaces::settings::{
    DiscordBindingStatus, DiscordBindingView, DiscordConnectionState, DiscordReplyPause,
    DiscordReplyState, DiscordSourceView, DiscordWriteState, ProjectDiscordStatus,
};

pub(super) fn binding(replies: DiscordReplyState, sync_incomplete: bool) -> DiscordBindingStatus {
    DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
        binding: "main".into(),
        intake_thread: "intake".into(),
        sources: vec![DiscordSourceView {
            guild_id: "111".into(),
            channel_id: "222".into(),
            connection: DiscordConnectionState::Connected {
                verified_at_ms: None,
            },
            replies,
            deletes: DiscordWriteState::Ready,
            roles: DiscordWriteState::Ready,
            sync_incomplete,
        }],
    }))
}

pub(super) fn answer(
    project: &str,
    revision: u64,
    binding_status: DiscordBindingStatus,
) -> FeatureReply {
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

fn short_window(height: f32) -> egui_kittest::Harness<'static, Screen> {
    use workbench_protocol::namespaces::workspace::{
        AllowedDirectoryView, ProjectAccessView, TrustLevel,
    };
    let mut cache = Cache::default();
    cache.projects.insert("p".into(), project("p", "evorch"));
    for id in ["intake", "work"] {
        cache
            .threads
            .insert(id.into(), summary(id, ThreadState::Idle));
    }
    let mut harness = egui_kittest::Harness::builder()
        .with_size(egui::vec2(800.0, height))
        .build_ui_state(
            draw,
            Screen {
                feature: WorkspaceFeature::default(),
                cache,
                selection: showing(None),
                frame: crate::core_client::features::FeatureFrame::default(),
                data: crate::core_client::features::DataInbox::default(),
                invisible: false,
            },
        );
    harness.state_mut().feature.model.access.insert(
        "p".into(),
        ProjectAccessView {
            project: ProjectId::new("p").unwrap(),
            name: "evorch".into(),
            root: "/src/evorch".into(),
            trust: TrustLevel::Approved,
            allowed_directories: vec![AllowedDirectoryView {
                path: "/cache/targets".into(),
                trust: TrustLevel::Approved,
                live: true,
            }],
            revision: Revision(1),
        },
    );
    harness.run_steps(2);
    let tag = read_tag(harness.state(), "p");
    harness.state_mut().feature.on_reply(
        tag,
        answer("p", 1, binding(DiscordReplyState::Approval, true)),
    );
    harness.run_steps(2);
    harness
}

const SHORT: f32 = 300.0;

fn in_window(rect: egui::Rect) -> bool {
    rect.top() >= 0.0 && rect.bottom() <= SHORT
}

/// Presses Escape and runs until the modal is gone.
fn close_the_modal(harness: &mut egui_kittest::Harness<'static, Screen>) {
    harness.key_press(egui::Key::Escape);
    harness.run_steps(3);
    assert!(harness.state().feature.dialog.is_none());
}

/// A scroll by the wheel over the modal body.
fn wheel_down(harness: &mut egui_kittest::Harness<'static, Screen>, points: f32) {
    harness.hover_at(egui::pos2(400.0, SHORT / 2.0));
    harness.event(egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: egui::vec2(0.0, -points),
        phase: egui::TouchPhase::Move,
        modifiers: egui::Modifiers::NONE,
    });
    harness.run_steps(3);
}

// Given: one harness, one project whose sync is incomplete, and a window far shorter than the
//        settings
// When: the settings are opened from the Discord icon, closed by Escape and opened again from
//       the gear, and then scrolled by hand
// Then: from the icon the DISCORD heading and Open intake thread are inside the window (top and
//       bottom) and the button selects the intake thread; after closing, the gear shows the
//       first control inside the window, the Discord section below the fold, and no jump; the
//       wheel then scrolls the body so the card comes into the window
#[test]
fn the_discord_icon_scrolls_the_short_settings_modal_and_the_gear_starts_at_the_top() {
    let mut harness = short_window(SHORT);
    let icon = "Discord: Sync incomplete. Click to open Project settings.";
    harness.get_by_label(icon).click();
    harness.run_steps(6);
    capture(&mut harness, "discord-icon-short-window");
    assert!(in_window(harness.get_by_label("DISCORD").rect()));
    let button = harness.get_by_label("Open intake thread").rect();
    assert!(in_window(button), "the button is in the window: {button:?}");
    harness.get_by_label("Open intake thread").click();
    harness.run_steps(3);
    assert!(matches!(
        harness.state().frame.navigation.as_slice(),
        [Navigation::SelectThread { project, thread }]
            if project.as_str() == "p" && thread.as_str() == "intake"
    ));

    if harness.state().feature.dialog.is_some() {
        close_the_modal(&mut harness);
    }
    harness.get_by_label("Project settings").click();
    harness.run_steps(6);
    let first = harness.get_by_label("Hide from project list").rect();
    assert!(
        in_window(first),
        "the first control starts at the top: {first:?}"
    );
    let below = harness.get_by_label("Open intake thread").rect();
    assert!(
        below.top() > SHORT,
        "from the gear the Discord section is below the fold: {below:?}"
    );
    assert!(!harness.state().feature.forms.scroll_to_discord);

    wheel_down(&mut harness, 1000.0);
    let after = harness.get_by_label("Open intake thread").rect();
    assert!(
        after.top() < below.top(),
        "the wheel scrolled the body: {below:?} -> {after:?}"
    );
}

fn lost_history(sync: bool, connected: bool) -> DiscordBindingStatus {
    DiscordBindingStatus::Binding(Box::new(DiscordBindingView {
        binding: "main".into(),
        intake_thread: "intake".into(),
        sources: vec![DiscordSourceView {
            guild_id: "111".into(),
            channel_id: "222".into(),
            connection: if connected {
                DiscordConnectionState::Connected {
                    verified_at_ms: None,
                }
            } else {
                DiscordConnectionState::Unavailable {
                reason: workbench_protocol::namespaces::settings::DiscordProblem::HistoryPermissionMissing,
                next_attempt_at_ms: None,
            }
            },
            replies: DiscordReplyState::Approval,
            deletes: DiscordWriteState::Ready,
            roles: DiscordWriteState::Ready,
            sync_incomplete: sync,
        }],
    }))
}

/// Delivers `status` as the answer to a read that a notice of `revision` asked for.
fn answer_notice(
    harness: &mut egui_kittest::Harness<'static, Screen>,
    revision: u64,
    status: DiscordBindingStatus,
) {
    changed(&mut harness.state_mut().feature, "p", revision);
    harness.run_steps(2);
    let tag = harness
        .state_mut()
        .feature
        .inflight
        .iter()
        .find_map(|(tag, what)| matches!(what, Inflight::Discord(p, _) if p == "p").then_some(*tag))
        .expect("the notice read the project again");
    harness
        .state_mut()
        .feature
        .on_reply(tag, answer("p", revision, status));
    harness.run_steps(2);
}

fn shown_containing(harness: &egui_kittest::Harness<'static, Screen>, text: &str) -> usize {
    harness.query_all_by_label_contains(text).count()
}

// Given: a project whose history permission was lost (sync incomplete on a connection that
//        cannot read the history)
// When: the next revision is Connected with the sync still incomplete, and then Connected with
//       the sync complete; the chip's tooltip and the settings card are read each time
// Then: while the permission is missing the tooltip and the card (lines and steps) send the owner
//       to the permission and never say it clears or that sending a message fixes it; Connected
//       with the sync incomplete changes only the guidance (to check the thread and send a
//       message there to mark it); Connected with the sync complete removes the chip
#[test]
fn the_guidance_changes_with_the_next_revision_in_the_chip_and_in_the_card() {
    let mut harness = short_window(700.0);
    answer_notice(&mut harness, 2, lost_history(true, false));
    harness.get_by_label("Sync incomplete").hover();
    harness.run_steps(12);
    assert_eq!(shown_containing(&harness, "Read Message History first"), 1);
    assert_eq!(shown_containing(&harness, "send a message"), 0);

    answer_notice(&mut harness, 3, lost_history(true, true));
    harness.get_by_label("Sync incomplete").hover();
    harness.run_steps(12);
    assert_eq!(shown_containing(&harness, "send a message here"), 1);
    assert_eq!(shown_containing(&harness, "Read Message History"), 0);

    answer_notice(&mut harness, 4, lost_history(true, false));
    harness.get_by_label_contains("Discord: ").click();
    harness.run_steps(6);
    assert!(shown_containing(&harness, "Read Message History") >= 1);
    assert_eq!(shown_containing(&harness, "clears"), 0);
    assert_eq!(shown_containing(&harness, "goes away"), 0);
    assert_eq!(shown_containing(&harness, "send a message"), 0);
    harness.get_by_label("Open intake thread");

    answer_notice(&mut harness, 5, lost_history(true, true));
    harness.run_steps(3);
    assert_eq!(shown_containing(&harness, "send a message there"), 1);
    assert_eq!(shown_containing(&harness, "Read Message History"), 0);
    harness.get_by_label("Open intake thread");

    answer_notice(&mut harness, 6, lost_history(false, true));
    harness.run_steps(3);
    assert_eq!(shown_containing(&harness, "Sync incomplete"), 0);
    assert!(harness.query_by_label("Open intake thread").is_none());
}
